//! Build Event Protocol file outputs of `build`, `test` and `run`
//! (docs/BEP.md): `--build_event_json_file`, `--build_event_binary_file`
//! and `--build_event_text_file`, written by the transports of
//! buildeventstream/transports (one event per line in JsonFormat, length-
//! delimited protos, `event { ... }` text blocks).
//!
//! The stream follows BuildEventStreamer.post (runtime/BuildEventStreamer
//! .java:284-389): every event names the events it announces (`children`);
//! an event nobody announced is linked into the stream by a Progress event
//! (`progress { opaque_count: N }` announcing the next progress event and
//! it); the event that posts the last announced id carries `last_message`.
//! Announced ids that never post when the build ends are closed by Aborted
//! events (clearAnnouncedEvents).
//!
//! Off by default: nothing here runs, and nothing is recorded, unless one of
//! the file options is given ([`active`] is one relaxed atomic load). The
//! hooks — [`action_done`] from the scheduler's workers, [`test_result`]
//! from the test runner — record what the final events need; the header
//! events stream when the command starts ([`install`]), the analysis events
//! when the request is planned ([`planned`]: from the planned request, so a
//! snapshot hit streams what its full analysis did), everything else when
//! the command ends ([`finish`]).

pub mod bes;
pub mod plan;
pub mod proto;

use crate::request::Produced;
use plan::BepPlan;
use proto::Msg;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

/// The Build Event Protocol options of build/test/run
/// (BuildEventStreamOptions, BuildEventProtocolOptions,
/// BuildEventServiceOptions.besBackend).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Options {
    pub json_file: Option<String>,
    pub binary_file: Option<String>,
    pub text_file: Option<String>,
    /// `--build_event_publish_all_actions`: every executed action posts an
    /// ActionExecuted event, not only the failed ones.
    pub publish_all_actions: bool,
    /// `--build_metadata=KEY=VALUE` (BuildMetadata event), in order.
    pub build_metadata: Vec<(String, String)>,
    /// The Build Event Service upload (`--bes_backend` and its options,
    /// crate::bep::bes).
    pub bes: bes::BesOptions,
}

/// The string-valued options this module parses (name, old name).
const STRING_OPTIONS: &[&str] = &[
    "build_event_json_file",
    "build_event_binary_file",
    "build_event_text_file",
    "build_event_json_file_upload_mode",
    "build_event_binary_file_upload_mode",
    "build_event_text_file_upload_mode",
    "build_event_max_named_set_of_file_entries",
    "build_metadata",
];

/// Boolean options accepted as no-ops: the path conversion of the file
/// transports only selects which artifact uploader turns local paths into
/// `file://` URIs (BuildEventServiceModule.java:830-910) — without a Build
/// Event Service both convert to `file://` URIs.
const BOOLEAN_OPTIONS: &[&str] = &[
    "build_event_json_file_path_conversion",
    "experimental_build_event_json_file_path_conversion",
    "build_event_binary_file_path_conversion",
    "experimental_build_event_binary_file_path_conversion",
    "build_event_text_file_path_conversion",
    "experimental_build_event_text_file_path_conversion",
];

impl Options {
    /// One option of build/test/run: `Some(Ok(used_next))` when it is one
    /// of the BEP options.
    pub fn parse(&mut self, arg: &str, next: Option<&str>) -> Option<Result<bool, String>> {
        if let Some(result) = self.bes.parse(arg, next) {
            return Some(result);
        }
        if let Some(value) =
            crate::configuration::boolean_option(arg, "build_event_publish_all_actions")
        {
            return Some(value.map(|value| {
                self.publish_all_actions = value;
                false
            }));
        }
        for name in BOOLEAN_OPTIONS {
            if let Some(value) = crate::configuration::boolean_option(arg, name) {
                return Some(value.map(|_| false));
            }
        }
        for name in STRING_OPTIONS {
            let flag = format!("--{name}");
            let (value, used) = if arg == flag {
                match next {
                    Some(value) => (value, true),
                    None => return Some(Err(format!("{flag} requires a value"))),
                }
            } else if let Some(value) = arg.strip_prefix(&format!("{flag}=")) {
                (value, false)
            } else {
                continue;
            };
            return Some(self.set(name, value).map(|()| used));
        }
        None
    }

    fn set(&mut self, name: &str, value: &str) -> Result<(), String> {
        let file = |value: &str| (!value.is_empty()).then(|| value.to_owned());
        match name {
            "build_event_json_file" => self.json_file = file(value),
            "build_event_binary_file" => self.binary_file = file(value),
            "build_event_text_file" => self.text_file = file(value),
            "build_event_json_file_upload_mode"
            | "build_event_binary_file_upload_mode"
            | "build_event_text_file_upload_mode" => {
                // BuildEventStreamOptions.UploadModeConverter.
                if !matches!(
                    value,
                    "wait_for_upload_complete" | "nowait_for_upload_complete" | "fully_async"
                ) {
                    return Err(format!(
                        "While parsing option --{name}={value}: Not a valid upload mode: '{value}' (should be wait_for_upload_complete, nowait_for_upload_complete or fully_async)"
                    ));
                }
            }
            "build_event_max_named_set_of_file_entries" => {
                value.parse::<i32>().map_err(|_| {
                    format!("While parsing option --{name}={value}: '{value}' is not an int")
                })?;
            }
            "build_metadata" => {
                // AssignmentConverter.
                let (key, assigned) = value.split_once('=').ok_or_else(|| {
                    format!(
                        "While parsing option --build_metadata={value}: Variable definitions must be in the form of a 'name=value' assignment"
                    )
                })?;
                self.build_metadata
                    .push((key.to_owned(), assigned.to_owned()));
            }
            _ => {}
        }
        Ok(())
    }

    /// Whether a file transport is requested.
    pub fn files(&self) -> bool {
        self.json_file.is_some() || self.binary_file.is_some() || self.text_file.is_some()
    }

    /// Whether a transport (a file or the Build Event Service) is requested.
    pub fn enabled(&self) -> bool {
        self.files() || self.bes.enabled()
    }

    /// The explicit errors of options this profile does not implement.
    pub fn validate(&self) -> Result<(), String> {
        self.bes.validate()
    }
}

/// One command option as the command line events show it.
#[derive(Clone, Debug, Default)]
pub struct OptionEntry {
    /// `--name=value` / `--noname` as given (after rc expansion).
    pub combined: String,
    pub name: String,
    pub value: String,
    /// `command line options`, or the rc file it came from.
    pub source: String,
    /// Given on the command line (OptionsParsed.explicit_cmd_line).
    pub explicit: bool,
}

/// What the command line events need, known when the command starts.
#[derive(Clone, Debug, Default)]
pub struct Header {
    pub command: String,
    pub working_directory: PathBuf,
    pub workspace_directory: PathBuf,
    /// Startup options (`--batch`-style, as given).
    pub startup: Vec<String>,
    /// The command's arguments as given (options and residue).
    pub arguments: Vec<String>,
    pub options: Vec<OptionEntry>,
    /// The residue: target patterns (and `run`'s arguments).
    pub residue: Vec<String>,
    /// The target patterns of the PatternExpanded event.
    pub patterns: Vec<String>,
    /// `<output base>/execroot/_main`.
    pub execution_root: PathBuf,
    /// `--profile` (listed in BuildToolLogs).
    pub profile: Option<PathBuf>,
}

/// A BuildEventId message.
mod id {
    use super::Msg;

    pub fn progress(count: i32) -> Msg {
        Msg::new().msg(2, "progress", Msg::new().i32(1, "opaque_count", count))
    }
    pub fn started() -> Msg {
        Msg::new().msg(3, "started", Msg::new())
    }
    pub fn unstructured_command_line() -> Msg {
        Msg::new().msg(11, "unstructured_command_line", Msg::new())
    }
    pub fn structured_command_line(label: &str) -> Msg {
        Msg::new().msg(
            18,
            "structured_command_line",
            Msg::new().str(1, "command_line_label", label),
        )
    }
    pub fn workspace_status() -> Msg {
        Msg::new().msg(14, "workspace_status", Msg::new())
    }
    pub fn options_parsed() -> Msg {
        Msg::new().msg(12, "options_parsed", Msg::new())
    }
    pub fn configuration(id: &str) -> Msg {
        Msg::new().msg(15, "configuration", configuration_id(id))
    }
    pub fn configuration_id(id: &str) -> Msg {
        Msg::new().str(1, "id", id)
    }
    pub fn target_configured(label: &str) -> Msg {
        Msg::new().msg(16, "target_configured", Msg::new().str(1, "label", label))
    }
    /// BuildEventId.UnconfiguredLabelId: a loading root cause (B117).
    pub fn unconfigured_label(label: &str) -> Msg {
        Msg::new().msg(19, "unconfigured_label", Msg::new().str(1, "label", label))
    }
    /// BuildEventId.ConfiguredLabelId: an analysis root cause (B117).
    pub fn configured_label(label: &str, configuration: Option<&str>) -> Msg {
        let mut payload = Msg::new().str(1, "label", label);
        if let Some(configuration) = configuration {
            payload = payload.msg(2, "configuration", configuration_id(configuration));
        }
        Msg::new().msg(21, "configured_label", payload)
    }
    pub fn pattern(patterns: &[String]) -> Msg {
        Msg::new().msg(
            4,
            "pattern",
            Msg::new().strs(1, "pattern", patterns.iter().cloned()),
        )
    }
    pub fn named_set(id: usize) -> Msg {
        Msg::new().msg(13, "named_set", Msg::new().str(1, "id", id.to_string()))
    }
    pub fn target_completed(label: &str, configuration: &str) -> Msg {
        Msg::new().msg(
            5,
            "target_completed",
            Msg::new().str(1, "label", label).msg(
                3,
                "configuration",
                configuration_id(configuration),
            ),
        )
    }
    pub fn action_completed(primary_output: &str, label: &str, configuration: &str) -> Msg {
        Msg::new().msg(
            6,
            "action_completed",
            Msg::new()
                .str(1, "primary_output", primary_output)
                .str(2, "label", label)
                .msg(3, "configuration", configuration_id(configuration)),
        )
    }
    pub fn test_result(
        label: &str,
        configuration: &str,
        run: i32,
        shard: i32,
        attempt: i32,
    ) -> Msg {
        Msg::new().msg(
            8,
            "test_result",
            Msg::new()
                .str(1, "label", label)
                .i32(2, "run", run)
                .i32(3, "shard", shard)
                .i32(4, "attempt", attempt)
                .msg(5, "configuration", configuration_id(configuration)),
        )
    }
    pub fn test_summary(label: &str, configuration: &str) -> Msg {
        Msg::new().msg(
            7,
            "test_summary",
            Msg::new().str(1, "label", label).msg(
                2,
                "configuration",
                configuration_id(configuration),
            ),
        )
    }
    pub fn build_finished() -> Msg {
        Msg::new().msg(9, "build_finished", Msg::new())
    }
    pub fn build_tool_logs() -> Msg {
        Msg::new().msg(20, "build_tool_logs", Msg::new())
    }
    pub fn build_metrics() -> Msg {
        Msg::new().msg(22, "build_metrics", Msg::new())
    }
    pub fn workspace() -> Msg {
        Msg::new().msg(23, "workspace", Msg::new())
    }
    pub fn build_metadata() -> Msg {
        Msg::new().msg(24, "build_metadata", Msg::new())
    }
    pub fn convenience_symlinks_identified() -> Msg {
        Msg::new().msg(25, "convenience_symlinks_identified", Msg::new())
    }
    pub fn exec_request() -> Msg {
        Msg::new().msg(28, "exec_request", Msg::new())
    }
}

/// One BuildEvent: id, children, payload (field number, name, message).
pub struct Event {
    id: Msg,
    children: Vec<Msg>,
    payload: (u32, &'static str, Msg),
}

impl Event {
    fn new(id: Msg, payload: (u32, &'static str, Msg)) -> Self {
        Self {
            id,
            children: Vec::new(),
            payload,
        }
    }

    fn children(mut self, children: Vec<Msg>) -> Self {
        self.children = children;
        self
    }

    fn message(&self, last: bool) -> Msg {
        Msg::new()
            .msg(1, "id", self.id.clone())
            .msgs(2, "children", self.children.iter().cloned())
            .bool(20, "last_message", last)
            .msg(self.payload.0, self.payload.1, self.payload.2.clone())
    }
}

/// One transport: a file, or the Build Event Service upload.
enum Transport {
    Json(std::io::BufWriter<std::fs::File>),
    Binary(std::io::BufWriter<std::fs::File>),
    Text(std::io::BufWriter<std::fs::File>),
    Bes(std::sync::Arc<bes::Uploader>),
}

impl Transport {
    fn write(&mut self, event: &Msg) -> std::io::Result<()> {
        match self {
            Transport::Json(out) => {
                out.write_all(event.to_json().as_bytes())?;
                out.write_all(b"\n")
            }
            Transport::Binary(out) => out.write_all(&proto::delimited(&event.encode())),
            // TextFormatFileTransport.serializeEvent (:52).
            Transport::Text(out) => {
                out.write_all(format!("event {{\n{}}}\n\n", event.to_text()).as_bytes())
            }
            // BuildEventServiceTransport.sendBuildEvent.
            Transport::Bes(uploader) => {
                uploader.enqueue(event.encode());
                Ok(())
            }
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Transport::Json(out) | Transport::Binary(out) | Transport::Text(out) => out.flush(),
            Transport::Bes(_) => Ok(()),
        }
    }
}

/// BuildEventStreamer's announcement bookkeeping over the transports.
struct Streamer {
    transports: Vec<(PathBuf, Transport)>,
    announced: HashSet<Vec<u8>>,
    posted: HashSet<Vec<u8>>,
    progress_count: i32,
    started: bool,
    /// The first write error (reported once when the command ends).
    error: Option<String>,
}

impl Streamer {
    fn send(&mut self, event: &Event, last: bool) {
        let message = event.message(last);
        for (path, transport) in &mut self.transports {
            if let Err(error) = transport.write(&message)
                && self.error.is_none()
            {
                self.error = Some(format!("{}: {error}", path.display()));
            }
        }
    }

    /// BuildEventStreamer.post: link an unannounced event through a
    /// progress event, announce the event's children, mark the last one.
    fn post(&mut self, event: Event) {
        let key = event.id.encode();
        if !self.started {
            self.started = true;
            self.announced.insert(key.clone());
        } else if !self.announced.contains(&key) {
            let progress = Event::new(
                id::progress(self.progress_count),
                (3, "progress", Msg::new()),
            )
            .children(vec![
                id::progress(self.progress_count + 1),
                event.id.clone(),
            ]);
            self.progress_count += 1;
            for child in &progress.children {
                self.announced.insert(child.encode());
            }
            self.posted.insert(progress.id.encode());
            self.send(&progress, false);
        }
        self.posted.insert(key);
        for child in &event.children {
            self.announced.insert(child.encode());
        }
        let last = self.announced.len() == self.posted.len();
        self.send(&event, last);
    }

    fn is_posted(&self, id: &Msg) -> bool {
        self.posted.contains(&id.encode())
    }

    fn flush(&mut self) {
        for (path, transport) in &mut self.transports {
            if let Err(error) = transport.flush()
                && self.error.is_none()
            {
                self.error = Some(format!("{}: {error}", path.display()));
            }
        }
    }
}

/// One finished action, as the scheduler reported it.
struct ActionRecord {
    id: String,
    mnemonic: String,
    /// The primary output's exec path.
    primary_output: String,
    success: bool,
    cache_hit: bool,
    /// A remote cache hit / a remotely executed spawn.
    remote_hit: bool,
    remote_executed: bool,
    exit_code: i32,
    error: Option<String>,
    argv: Vec<String>,
    start: SystemTime,
    end: SystemTime,
    /// When the action ended, on the monotonic clock (the execution
    /// events' order, [`post_execution`]: a clock step cannot reorder it).
    ended: Instant,
}

/// One test action result (TestResult event).
struct TestRecord {
    label: String,
    run: i32,
    shard: i32,
    attempt: i32,
    status: crate::test_command::TestStatus,
    cached: bool,
    cached_remotely: bool,
    start: SystemTime,
    duration: Duration,
    /// When the attempt ended, on the monotonic clock ([`post_execution`]).
    ended: Instant,
    log: Option<PathBuf>,
    xml: Option<PathBuf>,
    strategy: String,
}

/// One test summary (TestSummary event).
pub struct TestSummaryRecord {
    pub label: String,
    pub status: crate::test_command::TestStatus,
    pub total_run_count: i32,
    pub shard_count: i32,
    pub num_cached: i32,
    pub passed: Vec<PathBuf>,
    pub failed: Vec<PathBuf>,
}

/// What [`planned`] recorded of the request.
struct PlannedState {
    plan: BepPlan,
    /// The request's reported artifacts (label, produced).
    requested: Vec<Produced>,
    execute: bool,
    /// --keep_going: the requested targets whose analysis failed, and the
    /// failures' root causes (the plan's, also on a snapshot hit).
    analysis_failed: Vec<String>,
    root_causes: plan::RootCauses,
    actions_created: usize,
    created_by_mnemonic: BTreeMap<String, usize>,
}

/// `run`'s exec request (ExecRequestConstructed).
pub struct ExecRequest {
    pub working_directory: PathBuf,
    pub argv: Vec<std::ffi::OsString>,
    pub environment: Vec<(std::ffi::OsString, std::ffi::OsString)>,
}

struct State {
    streamer: Streamer,
    header: Header,
    publish_all_actions: bool,
    uuid: String,
    start: SystemTime,
    clock: Instant,
    planned: Option<PlannedState>,
    actions: Vec<ActionRecord>,
    /// Successful actions' output paths, by action id.
    outputs: HashMap<String, Vec<PathBuf>>,
    tests: Vec<TestRecord>,
    summaries: Vec<TestSummaryRecord>,
    exec_request: Option<ExecRequest>,
    /// The computed workspace status (key, value), sorted.
    status: Vec<(String, String)>,
    finished: bool,
    /// The Build Event Service upload, if any.
    bes: Option<std::sync::Arc<bes::Uploader>>,
    /// Whether a file transport was requested.
    files: bool,
    /// The build failed before it executed ([`failed_before_execution`]).
    early: Option<EarlyFailure>,
    /// A failed action kept these requested targets from completing, by
    /// label: the failed action ([`target_outcomes`], B108).
    target_failures: HashMap<String, String>,
    /// Requested targets a failure stopped before they completed.
    unbuilt_targets: HashSet<String>,
    /// `test`: each test target's runs and shards ([`test_plan`]).
    test_plan: HashMap<String, (u32, u32)>,
    /// The TestResult and TestSummary ids of the tests that built but did
    /// not run (B111): announced by their TargetComplete, aborted at the
    /// end.
    skipped_tests: Vec<Msg>,
    /// The loading root causes' UnconfiguredLabel ids announced by an
    /// analysis failure (B117, [`post_analysis_failures`]).
    loading_causes: Vec<Msg>,
}

static ACTIVE: AtomicBool = AtomicBool::new(false);
static STATE: Mutex<Option<State>> = Mutex::new(None);

/// Whether a build event file is being written (the hooks' guard).
#[inline]
pub fn active() -> bool {
    ACTIVE.load(Ordering::Relaxed)
}

fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    guard.as_mut().filter(|state| !state.finished).map(f)
}

/// The invocation id (BuildStarted.uuid), shared with the profile's
/// `build_id`: a random version 4 UUID, made once per process.
pub fn invocation_id() -> &'static str {
    static ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ID.get_or_init(random_uuid)
}

/// The build request id (CommandEnvironment.getBuildRequestId: the BES
/// StreamId.build_id and RequestMetadata.correlated_invocations_id), a
/// random version 4 UUID made once per process.
pub fn build_request_id() -> &'static str {
    static ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ID.get_or_init(random_uuid)
}

fn random_uuid() -> String {
    {
        let mut bytes = [0u8; 16];
        // snapshot-unrecorded: randomness for the invocation id.
        if let Ok(mut file) = std::fs::File::open("/dev/urandom") {
            use std::io::Read as _;
            let _ = file.read_exact(&mut bytes);
        }
        if bytes == [0; 16] {
            let nanos = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            bytes = (nanos ^ (u128::from(std::process::id()) << 64)).to_le_bytes();
        }
        bytes[6] = (bytes[6] & 0x0f) | 0x40;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        format!(
            "{}-{}-{}-{}-{}",
            &hex[0..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..32]
        )
    }
}

fn millis(time: SystemTime) -> i64 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or_default()
}

#[cfg(not(target_os = "linux"))]
fn host_name() -> String {
    crate::platform::host_name().unwrap_or_default()
}

#[cfg(target_os = "linux")]
fn host_name() -> String {
    // snapshot-unrecorded: the host name of BuildStarted.
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|name| name.trim().to_owned())
        .unwrap_or_default()
}

/// The user name (Java's `user.name`: the password entry of this process's
/// uid, else `$USER`).
fn user_name() -> String {
    let uid = rustix::process::getuid().as_raw().to_string();
    // snapshot-unrecorded: the user name of BuildStarted.
    std::fs::read_to_string("/etc/passwd")
        .ok()
        .and_then(|passwd| {
            passwd.lines().find_map(|line| {
                let mut fields = line.split(':');
                let name = fields.next()?;
                (fields.nth(1)? == uid).then(|| name.to_owned())
            })
        })
        .or_else(|| crate::client_env::var("USER"))
        .unwrap_or_default()
}

/// Open the requested files (and start the Build Event Service upload) and
/// stream the command's first events (BuildStarted and the command line
/// events). A file that cannot be created is an error of the command (exit
/// 2), a BES client that cannot be created too (exit 36).
pub fn install(options: &Options, header: Header) -> Result<(), (i32, String)> {
    if !options.enabled() {
        return Ok(());
    }
    let mut transports = Vec::new();
    let open = |path: &str| -> Result<(PathBuf, std::io::BufWriter<std::fs::File>), (i32, String)> {
        let path = header.working_directory.join(path);
        // snapshot-unrecorded: a build event file (a write).
        let file = std::fs::File::create(&path).map_err(|error| {
            (
                2,
                format!(
                    "Unable to write the build event file {}: {error}",
                    path.display()
                ),
            )
        })?;
        Ok((path, std::io::BufWriter::new(file)))
    };
    if let Some(path) = &options.text_file {
        let (path, out) = open(path)?;
        transports.push((path, Transport::Text(out)));
    }
    if let Some(path) = &options.binary_file {
        let (path, out) = open(path)?;
        transports.push((path, Transport::Binary(out)));
    }
    if let Some(path) = &options.json_file {
        let (path, out) = open(path)?;
        transports.push((path, Transport::Json(out)));
    }
    // createBesTransport (after the file transports); a client that cannot
    // be created is BES_INITIALIZATION_ERROR (exit 36).
    let bes = match options.bes.enabled() {
        true => {
            let uploader =
                bes::Uploader::start(&options.bes, &header.command).map_err(|error| (36, error))?;
            transports.push((
                PathBuf::from(&options.bes.backend),
                Transport::Bes(std::sync::Arc::clone(&uploader)),
            ));
            // constructAndMaybeReportInvocationIdUrl.
            if let Some(prefix) = options.bes.results_prefix() {
                crate::note!(
                    "INFO: Streaming build results to: {prefix}{}",
                    invocation_id()
                );
            }
            Some(uploader)
        }
        false => None,
    };
    let (clock, start) = crate::process_clock();
    let mut state = State {
        streamer: Streamer {
            transports,
            announced: HashSet::new(),
            posted: HashSet::new(),
            progress_count: 0,
            started: false,
            error: None,
        },
        header,
        publish_all_actions: options.publish_all_actions,
        uuid: invocation_id().to_owned(),
        start,
        clock,
        planned: None,
        actions: Vec::new(),
        outputs: HashMap::new(),
        tests: Vec::new(),
        summaries: Vec::new(),
        exec_request: None,
        status: Vec::new(),
        finished: false,
        bes,
        files: options.files(),
        early: None,
        target_failures: HashMap::new(),
        unbuilt_targets: HashSet::new(),
        test_plan: HashMap::new(),
        skipped_tests: Vec::new(),
        loading_causes: Vec::new(),
    };
    post_header(&mut state, &options.build_metadata);
    state.streamer.flush();
    *STATE.lock().unwrap_or_else(|e| e.into_inner()) = Some(state);
    ACTIVE.store(true, Ordering::Relaxed);
    Ok(())
}

/// BuildStarted, BuildMetadata, the unstructured and structured command
/// lines and OptionsParsed (BuildEventStreamer's first events,
/// BlazeCommandDispatcher / CommandLineEvent).
fn post_header(state: &mut State, metadata: &[(String, String)]) {
    let header = &state.header;
    let explicit_options: Vec<String> = header
        .options
        .iter()
        .filter(|option| option.explicit)
        .map(|option| option.combined.clone())
        .collect();
    // BuildStartingEvent's options description: the command options,
    // each `--name=value` with the value shell-quoted.
    let description = header
        .options
        .iter()
        .map(|option| match option.combined.split_once('=') {
            Some((name, value)) => format!("{name}={}", crate::args::shell_escape(value)),
            None => option.combined.clone(),
        })
        .collect::<Vec<_>>()
        .join(" ");
    let children = vec![
        id::progress(0),
        id::unstructured_command_line(),
        id::structured_command_line("original"),
        id::structured_command_line("canonical"),
        id::structured_command_line("tool"),
        id::build_metadata(),
        id::options_parsed(),
        id::workspace_status(),
        id::pattern(&header.patterns),
        id::build_finished(),
    ];
    let started = Msg::new()
        .str(1, "uuid", state.uuid.clone())
        .i64(2, "start_time_millis", millis(state.start))
        .timestamp_millis(9, "start_time", millis(state.start))
        .str(3, "build_tool_version", crate::COMPATIBILITY_VERSION)
        .str(4, "options_description", description)
        .str(5, "command", header.command.clone())
        .str(
            6,
            "working_directory",
            header.working_directory.display().to_string(),
        )
        .str(
            7,
            "workspace_directory",
            header.workspace_directory.display().to_string(),
        )
        .i64(8, "server_pid", i64::from(std::process::id()))
        .str(10, "host", host_name())
        .str(11, "user", user_name());
    let mut events = vec![
        Event::new(id::started(), (5, "started", started)).children(children),
        Event::new(
            id::build_metadata(),
            (
                26,
                "build_metadata",
                Msg::new().map(1, "metadata", metadata.iter().cloned()),
            ),
        ),
        Event::new(
            id::unstructured_command_line(),
            (
                12,
                "unstructured_command_line",
                Msg::new().strs(
                    1,
                    "args",
                    std::iter::once(header.command.clone()).chain(header.arguments.iter().cloned()),
                ),
            ),
        ),
        Event::new(
            id::options_parsed(),
            (
                13,
                "options_parsed",
                Msg::new()
                    .strs(1, "startup_options", header.startup.iter().cloned())
                    .strs(
                        2,
                        "explicit_startup_options",
                        header.startup.iter().cloned(),
                    )
                    .strs(
                        3,
                        "cmd_line",
                        header.options.iter().map(|option| option.combined.clone()),
                    )
                    .strs(4, "explicit_cmd_line", explicit_options)
                    .msg(5, "invocation_policy", Msg::new()),
            ),
        ),
        Event::new(
            id::structured_command_line("original"),
            (
                22,
                "structured_command_line",
                command_line(header, "original"),
            ),
        ),
        Event::new(
            id::structured_command_line("tool"),
            (22, "structured_command_line", Msg::new()),
        ),
    ];
    for event in events.drain(..) {
        state.streamer.post(event);
    }
}

/// A command_line.CommandLine (CommandLineEvent): the executable, startup
/// options, command, command options and residue sections.
fn command_line(header: &Header, label: &str) -> Msg {
    let chunks = |name: &str, chunks: Vec<String>| {
        Msg::new().str(1, "section_label", name).msg(
            2,
            "chunk_list",
            Msg::new().strs(1, "chunk", chunks),
        )
    };
    let startup = Msg::new().str(1, "section_label", "startup options").msg(
        3,
        "option_list",
        Msg::new().msgs(
            1,
            "option",
            header.startup.iter().map(|option| {
                let (name, value) = split_option(option);
                Msg::new()
                    .str(1, "combined_form", option.clone())
                    .str(2, "option_name", name)
                    .str(3, "option_value", value)
                    .str(6, "source", "command line")
            }),
        ),
    );
    let options = Msg::new().str(1, "section_label", "command options").msg(
        3,
        "option_list",
        Msg::new().msgs(
            1,
            "option",
            header.options.iter().map(|option| {
                Msg::new()
                    .str(1, "combined_form", option.combined.clone())
                    .str(2, "option_name", option.name.clone())
                    .str(3, "option_value", option.value.clone())
                    .str(6, "source", option.source.clone())
            }),
        ),
    );
    Msg::new().str(1, "command_line_label", label).msgs(
        2,
        "sections",
        [
            chunks("executable", vec!["bazel".to_owned()]),
            startup,
            chunks("command", vec![header.command.clone()]),
            options,
            chunks("residual", header.residue.clone()),
        ],
    )
}

/// `--name=value` → (name, value); `--noname` → (name, "0"); `--name` →
/// (name, "1") (the canonical forms of the structured command line).
pub fn split_option(option: &str) -> (String, String) {
    let text = option.trim_start_matches('-');
    match text.split_once('=') {
        Some((name, value)) => (name.to_owned(), value.to_owned()),
        None => match text.strip_prefix("no") {
            Some(name) if !name.is_empty() => (name.to_owned(), "0".to_owned()),
            _ => (text.to_owned(), "1".to_owned()),
        },
    }
}

/// The requested targets are planned: stream PatternExpanded, the
/// workspace and canonical command line events, the configurations and
/// each target's TargetConfigured (and, executing, the workspace status).
pub fn planned(request: &crate::request::PlannedRequest) {
    if !active() {
        return;
    }
    with_state(|state| {
        let mut created_by_mnemonic: BTreeMap<String, usize> = BTreeMap::new();
        for node in &request.nodes {
            *created_by_mnemonic
                .entry(crate::profile::mnemonic(&node.action).to_owned())
                .or_default() += 1;
        }
        let analysis_failed = request
            .keep_going
            .as_ref()
            .map(|plan| {
                plan.failed
                    .iter()
                    .map(|(label, _)| crate::test_runner::label_print(label))
                    .collect()
            })
            .unwrap_or_default();
        state.planned = Some(PlannedState {
            plan: request.bep.clone(),
            requested: request
                .requested
                .iter()
                .map(|(_, produced)| produced.clone())
                .collect(),
            execute: request.execute,
            analysis_failed,
            root_causes: request
                .keep_going
                .as_ref()
                .map(|plan| plan.root_causes.clone())
                .unwrap_or_default(),
            actions_created: request.nodes.len(),
            created_by_mnemonic,
        });
        post_planned(state);
        state.streamer.flush();
    });
}

/// How a build that failed before it executed failed ([`EarlyFailure`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EarlyKind {
    /// TargetParsingException: the Pattern id is aborted, LOADING_FAILURE
    /// with the message when the pattern phase `reported` its failure
    /// (PatternExpandingError), else without a reason (genuine `test`, whose
    /// unfinished determineTests reports none); a pattern that does not
    /// `parse` is a LABEL_SYNTAX_ERROR.
    Loading { reported: bool, parse: bool },
    /// ViewCreationFailedException: BuildFinished's exit code is
    /// PARSING_FAILURE, the requested targets' TargetConfigured ids are
    /// aborted ANALYSIS_FAILURE.
    Analysis,
    /// An action input is missing (an execution failure found before
    /// execution): the requested targets' TargetConfigured ids are aborted
    /// INCOMPLETE (genuine configures and completes them, failed).
    Inputs,
    /// RunCommand's validation rejected the target before the build: its
    /// TargetConfigured id is aborted without a reason.
    Unrunnable,
}

/// A build that failed before it executed (B106: its target pattern phase
/// or its analysis without `--keep_going`, missing inputs, `run`'s
/// validation; genuine 9.3.1 capture tests/fixtures/fatal_console).
#[derive(Clone, Debug)]
pub struct EarlyFailure {
    pub kind: EarlyKind,
    /// The loading failure's message (the Pattern id's Aborted description).
    pub pattern_description: Option<String>,
    /// The requested targets (Label.toString): an analysis failure's (the
    /// one whose analysis failed), missing inputs' or `run`'s rejected one.
    pub failed: Vec<String>,
    /// The other requested targets an analysis failure stopped before they
    /// were configured (B120: a missing dependency): announced by the
    /// pattern's expansion, their TargetConfigured aborted at the stream's
    /// end (`build`: INCOMPLETE; `test`: no reason).
    pub unconfigured: Vec<String>,
    /// Skymeld's execution phase ran beside the analysis (not `--nobuild`,
    /// not `cquery`): an incompatible requested target's TargetConfigured is
    /// aborted ANALYSIS_FAILURE after its configured event only then
    /// (genuine `build_incompatible`, `nobuild_incompatible`).
    pub execution: bool,
}

/// The root causes of this command's analysis failures (B117), in the
/// order they were found, each once (`by_label`, Label.toString), with the
/// missing-edge events that reported them (`by_edge`: the event text, one
/// per referencing rule), by which a failed requested target's error finds
/// its own causes ([`causes_of`]).
#[derive(Default)]
struct RootCauses {
    causes: Vec<RootCause>,
    by_label: HashMap<String, usize>,
    by_edge: HashMap<String, usize>,
    /// `--keep_going`: each failed requested target's own causes, by
    /// Label.toString ([`note_failed_target`]).
    of_target: HashMap<String, Vec<usize>>,
}

use plan::RootCause;

static ROOT_CAUSES: std::sync::LazyLock<Mutex<RootCauses>> =
    std::sync::LazyLock::new(Default::default);

/// Record a root cause of an analysis failure (crate::engine's phase 1, a
/// missing dependency edge, reported by the events `edge`, the last the
/// edge's own):
/// SkyframeErrorProcessor's AnalysisFailureEvent names a failed target's
/// own root causes as children of its aborted TargetConfigured (each
/// target its own: genuine repeats a shared cause under every target it
/// fails); an AnalysisFailedCause is posted at once (AnalysisRootCauseEvent:
/// its ConfiguredLabel aborted ANALYSIS_FAILURE), a LoadingFailedCause's
/// UnconfiguredLabel is only announced and the stream's end aborts it
/// (genuine 9.3.1: tests/fixtures/unresolved_repo_deps `bep_order`,
/// `children`).
pub fn note_root_cause(
    label: String,
    loading: bool,
    configuration: Option<String>,
    description: Option<String>,
    edge: &str,
) {
    let mut causes = ROOT_CAUSES.lock().unwrap_or_else(|e| e.into_inner());
    let RootCauses {
        causes,
        by_label,
        by_edge,
        ..
    } = &mut *causes;
    let index = cause_index(
        causes,
        by_label,
        RootCause {
            label,
            loading,
            configuration,
            description,
        },
    );
    // The edge's own event: its last (a missing package's edge follows the
    // package's NoSuchPackageException event, TargetUtils.formatMissingEdge).
    if let Some(event) = crate::failure_console::events(edge).last() {
        by_edge
            .entry(event.trim_end_matches('\n').to_owned())
            .or_insert(index);
    }
}

/// The index of `cause` among the recorded ones, recorded when new: one
/// per label (a ConfiguredLabel's per label and configuration).
fn cause_index(
    causes: &mut Vec<RootCause>,
    by_label: &mut HashMap<String, usize>,
    cause: RootCause,
) -> usize {
    let key = match &cause.configuration {
        Some(configuration) => format!("{} {configuration}", cause.label),
        None => cause.label.clone(),
    };
    *by_label.entry(key).or_insert_with(|| {
        causes.push(cause);
        causes.len() - 1
    })
}

/// B123: target `label`'s own analysis failed (phase 2: its rule
/// implementation, `message`) in `configuration`: genuine's
/// ConfiguredValueCreationException without root causes names the failing
/// target itself, an AnalysisFailedCause (its ConfiguredLabel aborted
/// ANALYSIS_FAILURE with the error as description; genuine 9.3.1:
/// tests/fixtures/unresolved_repo_deps `*impl_error*`).
pub fn note_rule_failure(label: &crate::label::Label, configuration: String, message: &str) {
    let mut causes = ROOT_CAUSES.lock().unwrap_or_else(|e| e.into_inner());
    let RootCauses {
        causes, by_label, ..
    } = &mut *causes;
    let description = crate::failure_console::unlocated(message.trim_end_matches('\n')).to_owned();
    cause_index(
        causes,
        by_label,
        RootCause {
            label: crate::rule_declarations::canonical_form(label),
            loading: false,
            configuration: Some(configuration),
            description: Some(description),
        },
    );
}

/// B123, `--keep_going`: requested `label`'s analysis failed in phase 2,
/// through the targets `failed` (label, configuration) whose own analysis
/// failed ([`note_rule_failure`]; crate::engine's keep-going bookkeeping
/// finds them): its root causes.
pub fn note_failed_target_rules(
    label: &crate::label::Label,
    failed: &[(crate::label::Label, String)],
) {
    let mut causes = ROOT_CAUSES.lock().unwrap_or_else(|e| e.into_inner());
    let found: Vec<usize> = failed
        .iter()
        .filter_map(|(failed, configuration)| {
            let key = format!(
                "{} {configuration}",
                crate::rule_declarations::canonical_form(failed)
            );
            causes.by_label.get(&key).copied()
        })
        .collect();
    causes
        .of_target
        .insert(crate::test_runner::label_print(label), found);
}

/// The recorded root causes of a `--keep_going` analysis whose requested
/// targets `failed` (crate::engine, at the end of planning), taken into its
/// plan in their canonical order ([`plan::RootCauses`]). Recorded whether or
/// not this command streams build events: a snapshot of the plan may serve
/// a command that does (S1, the BEP options are no part of its key).
pub fn take_keep_going_root_causes(failed: &[(crate::label::Label, bool)]) -> plan::RootCauses {
    let recorded = std::mem::take(&mut *ROOT_CAUSES.lock().unwrap_or_else(|e| e.into_inner()));
    let mut table = plan::RootCauses::default();
    let mut index_of: HashMap<usize, u32> = HashMap::new();
    for (label, _) in failed {
        let label = crate::test_runner::label_print(label);
        let Some(own) = recorded.of_target.get(&label) else {
            continue;
        };
        let indices = own
            .iter()
            .map(|&index| {
                *index_of.entry(index).or_insert_with(|| {
                    table.causes.push(recorded.causes[index].clone());
                    (table.causes.len() - 1) as u32
                })
            })
            .collect();
        table.of_target.push((label, indices));
    }
    table
}

/// `--keep_going`: requested `label`'s analysis failed with `error`
/// (crate::engine's keep-going bookkeeping). Its root causes are the
/// recorded ones whose missing-edge events are among the error's events
/// (crate::failure_console::events), each once, in the error's order —
/// linear in the error's events (genuine: the target's own
/// ConfiguredValueCreationException's root causes).
pub fn note_failed_target(label: &crate::label::Label, error: &str) {
    let mut causes = ROOT_CAUSES.lock().unwrap_or_else(|e| e.into_inner());
    if causes.by_edge.is_empty() {
        return;
    }
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    for event in crate::failure_console::events(error) {
        if let Some(&index) = causes.by_edge.get(event.trim_end_matches('\n'))
            && seen.insert(index)
        {
            found.push(index);
        }
    }
    causes
        .of_target
        .insert(crate::test_runner::label_print(label), found);
}

/// How the requested targets of a build that an action failure stopped
/// completed (B108, crate::request): `failed` (label, the failed action it
/// waited for: the target's TargetComplete fails with that action's
/// failure detail, as genuine's root cause, also when the action is a
/// dependency's — a `data` or runfiles dependency's), and `unbuilt` (not
/// completed: their TargetComplete is aborted).
pub fn target_outcomes(failed: Vec<(String, String)>, unbuilt: Vec<String>) {
    if !active() {
        return;
    }
    with_state(|state| {
        state.target_failures = failed.into_iter().collect();
        state.unbuilt_targets = unbuilt.into_iter().collect();
    });
}

/// `test`: the runs (`--runs_per_test`) and shards (`shard_count` under
/// `--test_sharding_strategy`, 1 unsharded) of each test target, by label
/// (crate::test_runner::label_print): the TestResult ids a test that built
/// but did not run announces (B111).
pub fn test_plan(tests: Vec<(String, u32, u32)>) {
    if !active() {
        return;
    }
    with_state(|state| {
        state.test_plan = tests
            .into_iter()
            .map(|(label, runs, shards)| (label, (runs.max(1), shards.max(1))))
            .collect();
    });
}

/// The build failed before it executed ([`EarlyFailure`]): but for a
/// loading failure the expanded Pattern (children: the requested targets'
/// TargetConfigured ids, aborted when the stream ends) and, in every case,
/// the events genuine posts before the failure (the workspace, the
/// canonical command line, the workspace status), so that only what failed
/// is aborted.
pub fn failed_before_execution(failure: EarlyFailure) {
    if !active() {
        return;
    }
    with_state(|state| {
        let header = &state.header;
        let mut events = Vec::new();
        if !matches!(failure.kind, EarlyKind::Loading { .. }) && state.planned.is_none() {
            events.push(
                Event::new(id::pattern(&header.patterns), (6, "expanded", Msg::new())).children(
                    failure
                        .failed
                        .iter()
                        .chain(&failure.unconfigured)
                        .map(|label| id::target_configured(label))
                        .collect(),
                ),
            );
        }
        if !state.streamer.is_posted(&id::workspace()) {
            events.push(Event::new(
                id::workspace(),
                (
                    25,
                    "workspace_info",
                    Msg::new().str(
                        1,
                        "local_exec_root",
                        header.execution_root.display().to_string(),
                    ),
                ),
            ));
        }
        if !state
            .streamer
            .is_posted(&id::structured_command_line("canonical"))
        {
            events.push(Event::new(
                id::structured_command_line("canonical"),
                (
                    22,
                    "structured_command_line",
                    command_line(header, "canonical"),
                ),
            ));
        }
        if !state.streamer.is_posted(&id::workspace_status()) {
            events.push(workspace_status_event(&state.status));
        }
        for event in events {
            state.streamer.post(event);
        }
        state.early = Some(failure);
        state.streamer.flush();
    });
}

/// The FailureDetail category of an early failure's message (the captured
/// classes: a missing target or `.bzl` file, a rule error, a cycle, an
/// incompatible target, a toolchain resolution failure).
fn early_failure_category(message: &str) -> Option<(u32, &'static str, (i32, &'static str))> {
    const PACKAGE_LOADING: (u32, &str) = (175, "package_loading");
    const ANALYSIS: (u32, &str) = (174, "analysis");
    let (field, code) = if let Some(category) = keep_going_category(message) {
        category
    } else if message.ends_with(" due to cycle") {
        (ANALYSIS, (4, "CYCLE"))
    } else if message.contains(" is incompatible and cannot be built, but was explicitly requested")
    {
        (ANALYSIS, (19, "INCOMPATIBLE_TARGET_REQUESTED"))
    } else if message.contains("No matching toolchains found for types") {
        ((177, "toolchain"), (6, "NO_MATCHING_TOOLCHAIN"))
    } else if message.contains("' (config: ") && message.ends_with(" failed")
        || message.contains("errors encountered resolving select() keys for ")
        || message.contains(" is not a valid select() condition for ")
        || message.contains("\" in ") && message.contains(" doesn't match this configuration")
        // A dependency's rule error as the cause (genuine `build_two_dep_fail`).
        || message
            .split_once("' failed; build aborted: ")
            .is_some_and(|(_, cause)| {
                cause.starts_with("in ")
                    && crate::failure_console::failing_target(cause).is_some()
            })
    {
        (ANALYSIS, (18, "CONFIGURED_VALUE_CREATION_FAILED"))
    } else if message.contains("no such target '") {
        (PACKAGE_LOADING, (12, "TARGET_MISSING"))
    } else if let Some((_, cause)) = message.split_once("' failed; build aborted: ")
        && cause.starts_with("The repository '")
        && cause.contains("' could not be resolved: ")
    {
        // A dependency in a repository that cannot be resolved (B113).
        (PACKAGE_LOADING, (4, "REPOSITORY_MISSING"))
    } else if let Some((_, cause)) = message.split_once("' failed; build aborted: ")
        && cause.starts_with("BUILD file not found in any of the following directories.")
    {
        // A dependency in a package that does not exist (B113).
        (PACKAGE_LOADING, (3, "BUILD_FILE_MISSING"))
    } else if message.starts_with("cannot load '")
        // A loaded `.bzl` file that does not compile (B107: BzlCompileFunction).
        || message.starts_with("compilation of module '") && message.ends_with("' failed")
    {
        (PACKAGE_LOADING, (10, "IMPORT_STARLARK_FILE_ERROR"))
    } else if message.starts_with("Error evaluating '") && message.ends_with("' contains errors") {
        // A wildcard over a package with errors (B107: a BUILD file that
        // does not compile).
        ((142, "target_patterns"), (4, "PACKAGE_NOT_FOUND"))
    } else if message.starts_with("missing input file '") {
        ((116, "execution"), (36, "SOURCE_INPUT_MISSING"))
    } else {
        return None;
    };
    Some((field.0, field.1, code))
}

/// A FailureDetail category: its field (number, name) and code (number,
/// name).
type Category = ((u32, &'static str), (i32, &'static str));

/// The FailureDetail category of BuildView.createAnalysisFailureDetail's
/// messages (a failed `--keep_going` build's).
fn keep_going_category(message: &str) -> Option<Category> {
    match message {
        "command succeeded, but there were errors parsing the target pattern" => Some((
            (142, "target_patterns"),
            (3, "TARGET_PATTERN_PARSE_FAILURE"),
        )),
        "command succeeded, but there were loading phase errors" => {
            Some(((174, "analysis"), (2, "GENERIC_LOADING_PHASE_FAILURE")))
        }
        "command succeeded, but not all targets were analyzed" => {
            Some(((174, "analysis"), (3, "NOT_ALL_TARGETS_ANALYZED")))
        }
        _ => None,
    }
}

/// Publish only known incompatible roots after fail-fast analysis, and the
/// requested targets genuine reports configured beside the one whose
/// analysis failed (`analysis_failed`, its TargetConfigured announced to be
/// aborted ANALYSIS_FAILURE; B106). No ordinary target completion, output
/// files or actions are fabricated for a failed plan.
pub fn failed_compatibility(plan: plan::BepPlan, analysis_failed: Vec<String>) {
    if !active() || plan.targets.is_empty() {
        return;
    }
    with_state(|state| {
        state.planned = Some(PlannedState {
            plan,
            requested: Vec::new(),
            execute: false,
            analysis_failed,
            root_causes: plan::RootCauses::default(),
            actions_created: 0,
            created_by_mnemonic: BTreeMap::new(),
        });
        post_planned(state);
        state.streamer.flush();
    });
}

fn post_planned(state: &mut State) {
    let Some(planned) = &state.planned else {
        return;
    };
    let header = &state.header;
    let mut labels: Vec<String> = planned
        .plan
        .targets
        .iter()
        .map(|target| target.label.clone())
        .collect();
    for label in &planned.analysis_failed {
        if !labels.contains(label) {
            labels.push(label.clone());
        }
    }
    let mut events = vec![
        Event::new(id::pattern(&header.patterns), (6, "expanded", Msg::new())).children(
            labels
                .iter()
                .map(|label| id::target_configured(label))
                .collect(),
        ),
        Event::new(
            id::workspace(),
            (
                25,
                "workspace_info",
                Msg::new().str(
                    1,
                    "local_exec_root",
                    header.execution_root.display().to_string(),
                ),
            ),
        ),
        Event::new(
            id::structured_command_line("canonical"),
            (
                22,
                "structured_command_line",
                command_line(header, "canonical"),
            ),
        ),
    ];
    let execute = planned.execute;
    let status = state.status.as_slice();
    let mut configurations_posted = vec![false; planned.plan.configurations.len()];
    let mut status_posted = false;
    let mut post_configuration =
        |index: usize, events: &mut Vec<Event>, status_posted: &mut bool| {
            if configurations_posted.get(index).copied() != Some(false) {
                return;
            }
            configurations_posted[index] = true;
            events.push(configuration_event(&planned.plan.configurations[index]));
            if execute && !*status_posted {
                *status_posted = true;
                events.push(workspace_status_event(status));
            }
        };
    if !planned.plan.configurations.is_empty() {
        post_configuration(0, &mut events, &mut status_posted);
    }
    for target in &planned.plan.targets {
        post_configuration(target.configuration, &mut events, &mut status_posted);
        let configuration = planned
            .plan
            .configurations
            .get(target.configuration)
            .map_or("none", |configuration| configuration.id.as_str());
        let mut configured = Msg::new().str(1, "target_kind", target.kind.clone());
        if let Some((size, _)) = &target.test {
            configured = configured.enumeration(2, "test_size", test_size(size));
        }
        configured = configured.strs(3, "tag", target.tags.iter().cloned());
        events.push(
            Event::new(
                id::target_configured(&target.label),
                (18, "configured", configured),
            )
            .children(vec![id::target_completed(&target.label, configuration)]),
        );
    }
    for event in events {
        state.streamer.post(event);
    }
}

fn test_size(size: &str) -> (i32, &'static str) {
    match size {
        "SMALL" => (1, "SMALL"),
        "MEDIUM" => (2, "MEDIUM"),
        "LARGE" => (3, "LARGE"),
        "ENORMOUS" => (4, "ENORMOUS"),
        _ => (0, "UNKNOWN"),
    }
}

fn configuration_event(configuration: &plan::BepConfiguration) -> Event {
    Event::new(
        id::configuration(&configuration.id),
        (
            17,
            "configuration",
            Msg::new()
                .str(1, "mnemonic", configuration.mnemonic.clone())
                .str(2, "platform_name", configuration.platform_name.clone())
                .str(3, "cpu", configuration.cpu.clone())
                .map(
                    4,
                    "make_variable",
                    configuration.make_variables.iter().cloned(),
                )
                .bool(5, "is_tool", configuration.is_tool),
        ),
    )
}

/// The WorkspaceStatus event: the stable and volatile keys Bazel's
/// workspace status action writes (BazelWorkspaceStatusModule; empty
/// without an execution phase).
fn workspace_status_event(status: &[(String, String)]) -> Event {
    let items = status.iter().map(|(key, value)| {
        Msg::new()
            .str(1, "key", key.clone())
            .str(2, "value", value.clone())
    });
    Event::new(
        id::workspace_status(),
        (16, "workspace_status", Msg::new().msgs(1, "item", items)),
    )
}

/// The scheduler finished action `id` (any worker thread): its outcome,
/// for ActionExecuted events, TargetComplete's files and the metrics.
pub fn action_done(
    action: &crate::action::Action,
    result: &Result<crate::action::ActionResult, String>,
    start: SystemTime,
    end: SystemTime,
) {
    if !active() {
        return;
    }
    // The workspace status is one action (two native nodes).
    if action.id == crate::request::VOLATILE_STATUS_ID {
        return;
    }
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(state) = guard.as_mut() else {
        return;
    };
    let success = result.is_ok();
    let cache_hit = result.as_ref().is_ok_and(|result| result.cache_hit);
    let keep = !success || (state.publish_all_actions && !cache_hit);
    if let Ok(result) = result {
        state
            .outputs
            .insert(action.id.clone(), result.outputs.clone());
    }
    let error = result.as_ref().err().cloned();
    state.actions.push(ActionRecord {
        id: action.id.clone(),
        mnemonic: crate::profile::mnemonic(action).to_owned(),
        primary_output: action
            .outputs
            .first()
            .map(|path| path.display().to_string())
            .unwrap_or_default(),
        success,
        cache_hit,
        remote_hit: result.as_ref().is_ok_and(|result| result.remote_hit),
        remote_executed: result.as_ref().is_ok_and(|result| result.remote_executed),
        exit_code: error.as_deref().map_or(0, exit_code_of),
        error,
        argv: if keep && action.write.is_none() && action.extra.transform.is_none() {
            crate::action::arguments(action)
        } else {
            Vec::new()
        },
        start,
        end,
        ended: Instant::now(),
    });
}

/// The exit code in a failed action's error: its `failed: (Exit N)` or
/// `failed: (SIGNAL NAME)` (crate::action_console, 128 + the signal), or a
/// native `failed (exit status: N)`.
fn exit_code_of(error: &str) -> i32 {
    if let Some((_, rest)) = error.split_once(" failed: (")
        && let Some((status, _)) = rest.split_once(')')
    {
        if let Some(code) = status.strip_prefix("Exit ") {
            return code.parse().unwrap_or(1);
        }
        if let Some(raw) = crate::action_console::raw_status_of(status) {
            return raw;
        }
    }
    error
        .split_once("exit status: ")
        .and_then(|(_, rest)| {
            rest.split(|c: char| !c.is_ascii_digit())
                .next()
                .and_then(|code| code.parse().ok())
        })
        .unwrap_or(1)
}

/// One test action's result (TestResult event; TestRunnerAction's
/// TestAttempt): run, shard and attempt are 1-based.
#[allow(clippy::too_many_arguments)]
pub fn test_result(
    label: &str,
    run: u32,
    shard: u32,
    result: &crate::test_command::RunResult,
    start: SystemTime,
    duration: Duration,
    log: Option<PathBuf>,
    xml: Option<PathBuf>,
    strategy: &str,
) {
    if !active() {
        return;
    }
    with_state(|state| {
        state.tests.push(TestRecord {
            label: label.to_owned(),
            run: run as i32 + 1,
            shard: shard as i32 + 1,
            attempt: result.test_times.len().max(1) as i32,
            status: result.status,
            cached: result.cached,
            cached_remotely: result.remote_cached,
            start,
            duration,
            ended: Instant::now(),
            log,
            xml,
            strategy: strategy.to_owned(),
        });
    });
}

/// The test summaries of `bazel test` (TestSummary events).
pub fn test_summaries(summaries: Vec<TestSummaryRecord>) {
    if !active() {
        return;
    }
    with_state(|state| state.summaries = summaries);
}

/// The workspace status the request's finalize computed (its stable and
/// volatile keys; the WorkspaceStatus event's items, sorted by key).
pub fn workspace_status(status: &crate::workspace_status::WorkspaceStatus) {
    if !active() {
        return;
    }
    with_state(|state| {
        let mut items: BTreeMap<String, String> = status.stable.clone();
        items.extend(status.volatile.clone());
        state.status = items.into_iter().collect();
    });
}

/// `run`: the command the client executes (ExecRequestConstructed).
pub fn exec_request(request: ExecRequest) {
    if !active() {
        return;
    }
    with_state(|state| state.exec_request = Some(request));
}

/// The ExitCode name of a Bazel exit code (util/ExitCode.java).
fn exit_code_name(code: i32) -> &'static str {
    match code {
        0 => "SUCCESS",
        1 => "BUILD_FAILURE",
        2 => "COMMAND_LINE_ERROR",
        3 => "TESTS_FAILED",
        4 => "NO_TESTS_FOUND",
        6 => "RUN_FAILURE",
        7 => "ANALYSIS_FAILURE",
        8 => "INTERRUPTED",
        9 => "LOCK_HELD_NOBLOCK_FOR_LOCK",
        33 => "OUT_OF_MEMORY",
        34 => "REMOTE_ERROR",
        36 => "LOCAL_ENVIRONMENTAL_ERROR",
        37 => "BLAZE_INTERNAL_ERROR",
        _ => "UNKNOWN",
    }
}

/// A BEP File of an artifact before its digest: a remote-only output's
/// complete File, or a local file's name, path prefix and path, whose
/// digest and length [`resolve_files`] fills in for all files at once.
enum PendingFile {
    Ready(Msg),
    Local {
        name: String,
        prefix: Vec<String>,
        uri: PathBuf,
        /// The output's action entry path (one inode with `uri` when that
        /// is its link in the output tree): where the executor knows its
        /// digest from (crate::action::known_file_digest).
        entry: Option<PathBuf>,
    },
}

/// A BEP File of an artifact: name relative to its root, the root's path
/// prefix, its URI, digest and length ([`PendingFile`]). `entry`: the
/// generated file's path in its action's cache entry.
fn artifact_file(
    exec: &str,
    location: &Path,
    entry: Option<&Path>,
    execution_root: &Path,
    workspace: &Path,
) -> PendingFile {
    let (prefix, name): (Vec<String>, String) = {
        let parts: Vec<&str> = exec.split('/').collect();
        if parts.len() > 3 && parts[0] == "bazel-out" {
            (
                parts[..3].iter().map(|part| (*part).to_owned()).collect(),
                parts[3..].join("/"),
            )
        } else {
            (Vec::new(), exec.to_owned())
        }
    };
    let uri = if location.is_absolute() {
        location.to_path_buf()
    } else if prefix.is_empty() {
        workspace.join(location)
    } else {
        execution_root.join(location)
    };
    // A remote-only output (Build without the Bytes): its remote CAS URI
    // (ByteStreamBuildEventArtifactUploader's `bytestream://`) with a gRPC
    // cache; with an HTTP cache Bazel keeps LocalFilesArtifactUploader
    // (`file://`), the digest and length from the output's metadata.
    if !uri.exists()
        && let Some(file) = crate::remote_outputs::by_exec(Path::new(exec))
    {
        let location = match crate::remote_cache::active().and_then(|r| r.bytestream_prefix()) {
            Some(remote) => format!("{remote}blobs/{}/{}", file.hash, file.size),
            None => file_uri(&uri),
        };
        return PendingFile::Ready(
            Msg::new()
                .str(1, "name", name)
                .str(2, "uri", location)
                .strs(4, "path_prefix", prefix)
                .str(5, "digest", file.hash)
                .i64(6, "length", file.size as i64),
        );
    }
    PendingFile::Local {
        name,
        prefix,
        uri,
        entry: entry.map(Path::to_path_buf),
    }
}

/// Most threads [`resolve_files`] reads files on.
const DIGEST_THREADS: usize = 8;

/// The BEP Files of `pending`, in order: a local file's digest and length
/// as Bazel takes them from the output's metadata — the executor's when it
/// knows them (crate::action::known_file_digest: an output it checked,
/// produced or took from a cache, through any link of its inode), else read
/// from the file, on several threads.
fn resolve_files(pending: Vec<PendingFile>) -> Vec<Msg> {
    let locals: Vec<(&Path, Option<&Path>)> = pending
        .iter()
        .filter_map(|file| match file {
            PendingFile::Local { uri, entry, .. } => Some((uri.as_path(), entry.as_deref())),
            PendingFile::Ready(_) => None,
        })
        .collect();
    let start = std::time::Instant::now();
    let read = std::sync::atomic::AtomicU64::new(0);
    let read_bytes = std::sync::atomic::AtomicU64::new(0);
    let digests = map_parallel(&locals, |(uri, entry)| {
        local_digest(uri, *entry).unwrap_or_else(|| {
            let (digest, length) = file_digest(uri);
            read.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            read_bytes.fetch_add(length as u64, std::sync::atomic::Ordering::Relaxed);
            (digest, length)
        })
    });
    if crate::repository_store::timing::enabled() {
        crate::snapshot::diag::line_fmt(format_args!(
            "PERF-BEP files={} known={} read={}/{}B elapsed={:.3}s",
            locals.len(),
            locals.len() as u64 - read.load(std::sync::atomic::Ordering::Relaxed),
            read.load(std::sync::atomic::Ordering::Relaxed),
            read_bytes.load(std::sync::atomic::Ordering::Relaxed),
            start.elapsed().as_secs_f64(),
        ));
    }
    let mut digests = digests.into_iter();
    pending
        .into_iter()
        .map(|file| match file {
            PendingFile::Ready(msg) => msg,
            PendingFile::Local {
                name, prefix, uri, ..
            } => {
                let (digest, length) = digests.next().unwrap_or_default();
                Msg::new()
                    .str(1, "name", name)
                    .str(2, "uri", file_uri(&uri))
                    .strs(4, "path_prefix", prefix)
                    .str(5, "digest", digest)
                    .i64(6, "length", length)
            }
        })
        .collect()
}

/// `map` over `items` on up to [`DIGEST_THREADS`] threads (the calling
/// thread included), results in `items` order.
fn map_parallel<T: Sync, R: Send + Default>(items: &[T], map: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let threads = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(DIGEST_THREADS)
        .min(items.len());
    if threads <= 1 {
        return items.iter().map(map).collect();
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let work = || {
        let mut done = Vec::new();
        loop {
            let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let Some(item) = items.get(index) else {
                return done;
            };
            done.push((index, map(item)));
        }
    };
    let mut results: Vec<R> = (0..items.len()).map(|_| R::default()).collect();
    std::thread::scope(|scope| {
        let helpers: Vec<_> = (1..threads)
            .filter_map(|_| std::thread::Builder::new().spawn_scoped(scope, work).ok())
            .collect();
        let mut done = work();
        for helper in helpers {
            match helper.join() {
                Ok(more) => done.extend(more),
                Err(payload) => std::panic::resume_unwind(payload),
            }
        }
        for (index, result) in done {
            results[index] = result;
        }
    });
    results
}

/// The digest (lowercase hex) and length of the local file `uri` when the
/// executor knows the file's state ([`resolve_files`]).
fn local_digest(uri: &Path, entry: Option<&Path>) -> Option<(String, i64)> {
    // snapshot-unrecorded: a built output's (or reported source's) stat for
    // the build event file.
    let metadata = std::fs::metadata(uri).ok()?;
    let sha256 = crate::action::known_file_digest(uri, &metadata, entry)?;
    Some((crate::digest_memo::hex(&sha256), metadata.len() as i64))
}

/// PathConverter.FileUriPathConverter: `file://` and the absolute path,
/// percent-encoded like java.net.URI's path component.
pub fn file_uri(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt as _;
    let mut out = String::from("file://");
    for &byte in path.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~!$&'()*+,;=:@".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn file_digest(path: &Path) -> (String, i64) {
    // snapshot-unrecorded: digests of built outputs for the build event file.
    let Ok(mut file) = std::fs::File::open(path) else {
        return (String::new(), 0);
    };
    let size = file.metadata().map(|metadata| metadata.len()).unwrap_or(0);
    match crate::digest_memo::sha256_reader(&mut file, size) {
        Ok((digest, length)) => (
            digest.iter().map(|byte| format!("{byte:02x}")).collect(),
            length as i64,
        ),
        Err(_) => (String::new(), 0),
    }
}

/// The owner label of an action id (`//pkg:name#suffix`).
fn action_label(id: &str) -> String {
    if id.starts_with(crate::request::STATUS_ID_PREFIX) {
        return "@@bazel_tools//tools:internal_platform".to_owned();
    }
    let label = match id.find("#") {
        Some(index) if id[..index].contains(':') => &id[..index],
        _ => id,
    };
    label.to_owned()
}

/// The command ends with `exit_code` (`failure`: the error it reports):
/// stream the execution's events, BuildFinished, the final progress
/// event, Aborted events for what never posted, BuildToolLogs and
/// BuildMetrics; close the files and end the Build Event Service upload.
/// Returns the exit code a failed (or timed out) upload imposes instead of
/// `exit_code` (BlazeRuntime.afterCommand: a module's AbruptExitException
/// replaces a command result that is not an infrastructure failure).
/// Idempotent.
pub fn finish(exit_code: i32, failure: Option<&str>) -> Option<i32> {
    // A command ending before main installed the credential helpers.
    bes::credentials_ready();
    if !active() {
        return None;
    }
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let state = guard.as_mut()?;
    if state.finished {
        return None;
    }
    if let Some(bes) = &state.bes {
        bes.set_exit_code(exit_code);
    }
    post_execution(state, exit_code);
    post_final(state, exit_code, failure);
    state.streamer.flush();
    state.finished = true;
    ACTIVE.store(false, Ordering::Relaxed);
    let bes = state.bes.clone();
    let files = state.files;
    let error = state.streamer.error.clone();
    drop(guard);
    if let Some(error) = error {
        crate::note!("WARNING: Build Event Protocol upload failed: {error}");
    }
    // closeBepTransports, then the results URL (a BES backend) or the files'
    // message.
    let Some(bes) = bes else {
        if files {
            crate::note!("INFO: Build Event Protocol files produced successfully.");
        }
        return None;
    };
    let imposed = bes.finish();
    if imposed.is_none()
        && let Some(prefix) = bes.options.results_prefix()
    {
        crate::note!(
            "INFO: Streaming build results to: {prefix}{}",
            invocation_id()
        );
    }
    // Infrastructure failures (ExitCode.isInfrastructureFailure) keep
    // their code.
    imposed.filter(|_| !matches!(exit_code, 32..=34 | 36..=39))
}

/// The targets' completion, the failed (or, publishing all actions, every
/// executed) actions, the tests and the convenience symlinks.
/// The NamedSetOfFiles events of a stream: their index in its events, id
/// and files (completed once every file's digest is known).
type NamedSets = Vec<(usize, usize, Vec<PendingFile>)>;

/// The output groups of `target`'s TargetComplete, their NamedSetOfFiles
/// events pushed to `events`. With `built`, only the files it keeps (a
/// failed target lists the files that built, its other groups left out:
/// genuine tests/fixtures/test_dep_failure, B111).
fn completion_groups(
    target: &plan::BepTarget,
    planned: &PlannedState,
    outputs: &HashMap<String, Vec<PathBuf>>,
    roots: (&Path, &Path),
    built: Option<&dyn Fn(&Produced) -> bool>,
    sets: (&mut usize, &mut NamedSets),
    events: &mut Vec<Event>,
) -> Vec<Msg> {
    let (execution_root, workspace) = roots;
    let (named_set, named_sets) = sets;
    let mut groups = Vec::new();
    for (group, files) in &target.groups {
        let mut entries = Vec::new();
        for &file in files {
            let Some(produced) = planned.requested.get(file) else {
                continue;
            };
            if built.is_some_and(|built| !built(produced)) {
                continue;
            }
            // A generated file at its place in the output tree below
            // the execution root (crate::output_tree), else in its
            // action's cache entry.
            let entry = produced.producer.as_ref().and_then(|(producer, output)| {
                outputs
                    .get(producer)
                    .and_then(|outputs| outputs.get(*output))
            });
            let location = match &produced.producer {
                Some(_) => {
                    let published = execution_root.join(&produced.real);
                    if published.is_file() {
                        published
                    } else {
                        entry.cloned().unwrap_or_else(|| produced.real.clone())
                    }
                }
                None => produced.real.clone(),
            };
            let exec = if produced.producer.is_some() {
                produced.real.display().to_string()
            } else {
                produced
                    .real
                    .strip_prefix(workspace)
                    .unwrap_or(&produced.real)
                    .display()
                    .to_string()
            };
            entries.push(artifact_file(
                &exec,
                &location,
                entry.map(PathBuf::as_path),
                execution_root,
                workspace,
            ));
        }
        if built.is_some() && entries.is_empty() {
            continue;
        }
        let set = *named_set;
        *named_set += 1;
        named_sets.push((events.len(), set, entries));
        events.push(Event::new(
            id::named_set(set),
            (15, "named_set_of_files", Msg::new()),
        ));
        groups.push(Msg::new().str(1, "name", group.clone()).msgs(
            3,
            "file_sets",
            [Msg::new().str(1, "id", set.to_string())],
        ));
    }
    groups
}

/// How long after the last action a target waited for genuine posts its
/// TargetComplete, for the execution events' order ([`post_execution`],
/// B123): Skyframe completes the target after the action's node, tens of
/// milliseconds later; the window is wider natively, whose order is
/// reconstructed after the fact from the actions' recorded end times, so
/// that actions failing together (their ends a scheduling jitter apart)
/// precede their targets' completions as in genuine.
const COMPLETION_DELAY: Duration = Duration::from_secs(1);

fn post_execution(state: &mut State, exit_code: i32) {
    let Some(planned) = state.planned.take() else {
        return;
    };
    let execution_root = state.header.execution_root.clone();
    let workspace = state.header.workspace_directory.clone();
    let by_id: HashMap<&str, usize> = state
        .actions
        .iter()
        .enumerate()
        .map(|(index, action)| (action.id.as_str(), index))
        .collect();
    let mut events: Vec<Event> = Vec::new();
    // The NamedSetOfFiles events (their index in `events`, id and files),
    // completed once every file's digest is known (resolve_files).
    let mut named_sets: NamedSets = Vec::new();
    let configuration_of = |index: usize| -> String {
        planned.plan.configurations.get(index).map_or_else(
            || "none".to_owned(),
            |configuration| configuration.id.clone(),
        )
    };
    // ActionExecuted: failed actions always, executed ones with
    // --build_event_publish_all_actions (cache hits never).
    let mut action_events: Vec<(usize, Event)> = Vec::new();
    // An action's configuration: its owner's when the owner is a requested
    // target, else the (trimmed) top-level one.
    let default_configuration =
        configuration_of(planned.plan.configurations.len().min(2).saturating_sub(1));
    let target_configurations: HashMap<&str, String> = planned
        .plan
        .targets
        .iter()
        .map(|target| {
            (
                target.label.as_str(),
                configuration_of(target.configuration),
            )
        })
        .collect();
    let mut none_posted = false;
    for (index, action) in state.actions.iter().enumerate() {
        if action.success && !(state.publish_all_actions && !action.cache_hit) {
            continue;
        }
        let label = action_label(&action.id);
        let configuration = if action.id.starts_with(crate::request::STATUS_ID_PREFIX) {
            "none".to_owned()
        } else {
            target_configurations
                .get(label.as_str())
                .cloned()
                .unwrap_or_else(|| default_configuration.clone())
        };
        // ActionExecutedEvent's exit code is the build's (BUILD_FAILURE);
        // the spawn's own is in the failure detail.
        let mut payload = Msg::new()
            .bool(1, "success", action.success)
            .i32(2, "exit_code", i32::from(!action.success))
            .str(5, "label", label.clone())
            .msg(7, "configuration", id::configuration_id(&configuration))
            .str(8, "type", action.mnemonic.clone())
            .strs(9, "command_line", action.argv.iter().cloned());
        if action.success {
            payload = payload.msg(
                6,
                "primary_output",
                Msg::new().str(
                    2,
                    "uri",
                    file_uri(&execution_root.join(&action.primary_output)),
                ),
            );
        }
        if let Some(error) = &action.error {
            let stderr = match crate::action_console::reported(error) {
                Some(reported) => Some(reported.stderr),
                None => error.split_once("\nstderr:\n").map(|(_, stderr)| stderr),
            };
            if let Some(stderr) = stderr {
                let stderr = stderr
                    .strip_suffix(crate::sandbox::SANDBOX_DEBUG_SUGGESTION)
                    .unwrap_or(stderr);
                if let Some(path) = write_stderr(&execution_root, index, stderr) {
                    payload = payload.msg(
                        4,
                        "stderr",
                        Msg::new()
                            .str(1, "name", "stderr")
                            .str(2, "uri", file_uri(&path)),
                    );
                }
            }
            payload = payload.msg(
                11,
                "failure_detail",
                failure_detail(error, action.exit_code),
            );
        }
        // NullConfiguration: the configuration event of an action without
        // one (the workspace status), before the first event naming it.
        if configuration == "none" && !none_posted {
            none_posted = true;
            events.push(Event::new(
                id::configuration("none"),
                (17, "configuration", Msg::new()),
            ));
        }
        let id_configuration = if action.id.starts_with(crate::request::STATUS_ID_PREFIX) {
            "system".to_owned()
        } else {
            configuration
        };
        action_events.push((
            index,
            Event::new(
                id::action_completed(&action.primary_output, &label, &id_configuration),
                (7, "action", payload),
            ),
        ));
    }
    // When an action ended, on the monotonic clock (the execution events'
    // order below, B123); a target whose actions did not run completes at
    // the start.
    let ended = |index: usize| -> Instant { state.actions[index].ended };
    let started = state.clock;
    // The successful published actions' events when they ended (genuine
    // posts each as its action completes), the failed ones' with the first
    // target that names them (each a chunk of its own, below).
    let mut action_chunks: Vec<(Instant, Event)> = Vec::new();
    let mut failed_events: HashMap<usize, Event> = HashMap::new();
    for (index, event) in action_events {
        if state.actions[index].success {
            action_chunks.push((ended(index), event));
        } else {
            failed_events.insert(index, event);
        }
    }
    let mut named_set = 0usize;
    let tests_by_label: BTreeMap<&str, Vec<&TestRecord>> =
        state.tests.iter().fold(BTreeMap::new(), |mut map, test| {
            map.entry(test.label.as_str()).or_default().push(test);
            map
        });
    let summaries: HashMap<&str, &TestSummaryRecord> = state
        .summaries
        .iter()
        .map(|summary| (summary.label.as_str(), summary))
        .collect();
    let testing = state.header.command == "test";
    let mut skipped_tests: Vec<Msg> = Vec::new();
    // The failed actions' ActionExecuted ids once posted (B111: every
    // TargetComplete they stopped names theirs as a child).
    let mut posted_failures: HashMap<usize, Msg> = HashMap::new();
    // B123: the execution's events in genuine's timing (its order is the
    // order things happen): a failed action's ActionExecuted when the
    // action ended, a target's TargetComplete when Skyframe completed it,
    // shortly after the last action it waited for — so actions failing
    // together all precede their targets' completions, a later failure
    // follows the completions before it (genuine 9.3.1, two captures each:
    // tests/fixtures/test_dep_failure `build_two_fail_kg`,
    // `build_late_fail_kg`). Each target's events (its NamedSetOfFiles, its
    // TargetComplete) are one chunk keyed by that time, each published
    // action one keyed by its end, each test attempt's TestResult its end
    // in the same window (its TestSummary with the last); the chunks are
    // posted in key order (a stable sort) on the monotonic clock.
    let mut chunks: Vec<(Instant, std::ops::Range<usize>)> = vec![(started, 0..events.len())];
    // The tests' results and summaries, keyed like the completions (B123).
    let mut test_events: Vec<(Instant, Event)> = Vec::new();
    for target in &planned.plan.targets {
        let start = events.len();
        let key = 'target: {
            let configuration = configuration_of(target.configuration);
            let completed_id = id::target_completed(&target.label, &configuration);
            match target.compatibility {
                plan::Compatibility::Skipped => {
                    events.push(Event::new(
                        completed_id,
                        (
                            4,
                            "aborted",
                            Msg::new().enumeration(1, "reason", (7, "SKIPPED")).str(
                                2,
                                "description",
                                format!("Target {} build was skipped.", target.label),
                            ),
                        ),
                    ));
                    break 'target started;
                }
                plan::Compatibility::Rejected => {
                    // An early analysis failure (B106, genuine
                    // `build_incompatible`, `nobuild_incompatible`): the
                    // TargetConfigured abort only beside an execution phase, the
                    // TargetComplete aborted INCOMPLETE by `build` (`test` and
                    // `run`, whose BuildFinished has no failure detail, abort it
                    // without a reason: `test_incompatible`, `run_incompatible`).
                    let early = state
                        .early
                        .as_ref()
                        .filter(|early| matches!(early.kind, EarlyKind::Analysis));
                    if early.is_none_or(|early| early.execution) {
                        events.push(Event::new(
                            id::target_configured(&target.label),
                            (
                                4,
                                "aborted",
                                Msg::new().enumeration(1, "reason", (6, "ANALYSIS_FAILURE")),
                            ),
                        ));
                    }
                    let payload = match early {
                        Some(_) if state.header.command == "build" => {
                            Msg::new().enumeration(1, "reason", (10, "INCOMPLETE"))
                        }
                        _ => Msg::new(),
                    };
                    events.push(Event::new(completed_id, (4, "aborted", payload)));
                    break 'target started;
                }
                plan::Compatibility::Compatible => {}
            }
            if !planned.execute {
                break 'target started;
            }
            // A failed action kept the target from completing (B108): its own
            // or a dependency's (TargetCompleteEvent with the root cause's
            // failure detail; no TestSummary for a test that did not build).
            // The files of a failed target that built (its other groups left
            // out: genuine lists a test's executable, not a failed genrule's
            // output, B111).
            let built = |produced: &Produced| match &produced.producer {
                None => true,
                Some((producer, _)) => by_id
                    .get(producer.as_str())
                    .is_some_and(|index| state.actions[*index].success),
            };
            if let Some(root) = state.target_failures.get(&target.label)
                && let Some(&index) = by_id.get(root.as_str())
            {
                let mut children = Vec::new();
                if let Some(event) = failed_events.remove(&index) {
                    posted_failures.insert(index, event.id.clone());
                    children.push(event.id.clone());
                    action_chunks.push((ended(index), event));
                } else if let Some(id) = posted_failures.get(&index) {
                    // (Each target the failure stopped names it.)
                    children.push(id.clone());
                }
                let groups = completion_groups(
                    target,
                    &planned,
                    &state.outputs,
                    (&execution_root, &workspace),
                    Some(&built),
                    (&mut named_set, &mut named_sets),
                    &mut events,
                );
                let error = state.actions[index].error.clone().unwrap_or_default();
                let payload = Msg::new()
                    .msgs(2, "output_group", groups)
                    .strs(3, "tag", target.completion_tags.iter().cloned())
                    .msg(
                        9,
                        "failure_detail",
                        failure_detail(&error, state.actions[index].exit_code),
                    );
                events.push(Event::new(completed_id, (8, "completed", payload)).children(children));
                break 'target ended(index) + COMPLETION_DELAY;
            }
            if state.unbuilt_targets.contains(&target.label) {
                // Closed by an Aborted event at the end.
                break 'target started;
            }
            // The producers of the target's reported files: built when each
            // succeeded.
            let mut producers: Vec<&str> = Vec::new();
            for (_, files) in &target.groups {
                for &file in files {
                    if let Some(produced) = planned.requested.get(file)
                        && let Some((producer, _)) = &produced.producer
                        && !producers.contains(&producer.as_str())
                    {
                        producers.push(producer);
                    }
                }
            }
            let failed: Vec<usize> = producers
                .iter()
                .filter_map(|producer| by_id.get(producer).copied())
                .filter(|index| !state.actions[*index].success)
                .collect();
            let missing = producers
                .iter()
                .any(|producer| !by_id.contains_key(producer));
            // When its last producer ended (none ran: the start).
            let last_ended = producers
                .iter()
                .filter_map(|producer| by_id.get(producer).copied())
                .map(ended)
                .max()
                .unwrap_or(started);
            if !failed.is_empty() {
                let mut children = Vec::new();
                for index in &failed {
                    if let Some(event) = failed_events.remove(index) {
                        posted_failures.insert(*index, event.id.clone());
                        children.push(event.id.clone());
                        action_chunks.push((ended(*index), event));
                    } else if let Some(id) = posted_failures.get(index) {
                        children.push(id.clone());
                    }
                }
                let groups = completion_groups(
                    target,
                    &planned,
                    &state.outputs,
                    (&execution_root, &workspace),
                    Some(&built),
                    (&mut named_set, &mut named_sets),
                    &mut events,
                );
                let error = state.actions[failed[0]].error.clone().unwrap_or_default();
                let payload = Msg::new()
                    .msgs(2, "output_group", groups)
                    .strs(3, "tag", target.completion_tags.iter().cloned())
                    .msg(
                        9,
                        "failure_detail",
                        failure_detail(&error, state.actions[failed[0]].exit_code),
                    );
                events.push(Event::new(completed_id, (8, "completed", payload)).children(children));
                break 'target last_ended + COMPLETION_DELAY;
            }
            if missing {
                // Never built (a failure elsewhere stopped the build): closed by
                // an Aborted event at the end.
                break 'target started;
            }
            let groups = completion_groups(
                target,
                &planned,
                &state.outputs,
                (&execution_root, &workspace),
                None,
                (&mut named_set, &mut named_sets),
                &mut events,
            );
            let mut payload = Msg::new()
                .bool(1, "success", true)
                .msgs(2, "output_group", groups)
                .strs(3, "tag", target.completion_tags.iter().cloned());
            let mut children = Vec::new();
            let tests = tests_by_label.get(target.label.as_str());
            if testing && let Some((_, timeout)) = &target.test {
                payload = payload
                    .i64(7, "test_timeout_seconds", *timeout as i64)
                    .duration(10, "test_timeout", Duration::from_secs(*timeout));
                for test in tests.into_iter().flatten() {
                    children.push(id::test_result(
                        &test.label,
                        &configuration,
                        test.run,
                        test.shard,
                        test.attempt,
                    ));
                }
                if summaries.contains_key(target.label.as_str()) {
                    children.push(id::test_summary(&target.label, &configuration));
                } else if tests.is_none_or(Vec::is_empty)
                    && let Some(&(runs, shards)) = state.test_plan.get(target.label.as_str())
                {
                    // A test that built but did not run (a failure stopped the
                    // build first): TargetCompleteEvent still announces its
                    // attempts and summary — each run and shard's first
                    // attempt — which the end aborts (B111, genuine
                    // tests/fixtures/test_dep_failure `test_built`). Only a test
                    // the command runs (TargetCompletor: skyKey.willTest()):
                    // one the test filters excluded announces none
                    // (`test_tag_filtered`).
                    for run in 1..=runs {
                        for shard in 1..=shards {
                            children.push(id::test_result(
                                &target.label,
                                &configuration,
                                run as i32,
                                shard as i32,
                                1,
                            ));
                        }
                    }
                    children.push(id::test_summary(&target.label, &configuration));
                    skipped_tests.extend(children.iter().cloned());
                }
            }
            events.push(Event::new(completed_id, (8, "completed", payload)).children(children));
            let completed = last_ended + COMPLETION_DELAY;
            if testing {
                // Each attempt's TestResult when it ended, its TestSummary
                // with the last (genuine: the test strategy posts them as
                // the test finishes, after its target completed), in the
                // completions' window (never before the target's own).
                let mut summarized = completed;
                for test in tests.into_iter().flatten() {
                    let key = (test.ended + COMPLETION_DELAY).max(completed);
                    summarized = summarized.max(key);
                    test_events.push((key, test_result_event(test, &configuration)));
                }
                if let Some(summary) = summaries.get(target.label.as_str()) {
                    let records: Vec<&TestRecord> = tests.into_iter().flatten().copied().collect();
                    test_events.push((
                        summarized,
                        test_summary_event(summary, &records, &configuration),
                    ));
                }
            }
            completed
        };
        chunks.push((key, start..events.len()));
    }
    // Failed actions no completed target named (a hidden artifact's).
    let mut rest: Vec<(usize, Event)> = failed_events.into_iter().collect();
    rest.sort_by_key(|(index, _)| *index);
    action_chunks.extend(rest.into_iter().map(|(index, event)| (ended(index), event)));
    let symlinks_start = events.len();
    // ExecutionTool.handleConvenienceSymlinks (crate::convenience_symlinks;
    // not with --noexperimental_convenience_symlinks_bep_event).
    if planned.execute
        && let Some(identified) = crate::convenience_symlinks::identified()
    {
        let symlinks = identified.into_iter().map(|entry| {
            let message = Msg::new().str(1, "path", entry.path);
            match entry.target {
                Some(target) => message
                    .enumeration(2, "action", (1, "CREATE"))
                    .str(3, "target", target),
                None => message.enumeration(2, "action", (2, "DELETE")),
            }
        });
        events.push(Event::new(
            id::convenience_symlinks_identified(),
            (
                27,
                "convenience_symlinks_identified",
                Msg::new().msgs(1, "convenience_symlinks", symlinks),
            ),
        ));
    }
    // Every set's files at once: their digests are read in parallel.
    let mut sizes = Vec::with_capacity(named_sets.len());
    let mut pending = Vec::new();
    for (index, set, files) in named_sets {
        sizes.push((index, set, files.len()));
        pending.extend(files);
    }
    let mut files = resolve_files(pending).into_iter();
    for (index, set, count) in sizes {
        events[index] = Event::new(
            id::named_set(set),
            (
                15,
                "named_set_of_files",
                Msg::new().msgs(1, "files", files.by_ref().take(count).collect::<Vec<_>>()),
            ),
        );
    }
    let _ = exit_code;
    // The chunks in time order (ties: as built), then the tests' events,
    // then the convenience symlinks.
    enum Chunk {
        Events(std::ops::Range<usize>),
        Action(Event),
    }
    let mut ordered: Vec<(Instant, usize, Chunk)> = Vec::new();
    for (key, range) in chunks {
        ordered.push((key, ordered.len(), Chunk::Events(range)));
    }
    for (key, event) in action_chunks.into_iter().chain(test_events) {
        ordered.push((key, ordered.len(), Chunk::Action(event)));
    }
    ordered.sort_by_key(|(key, sequence, _)| (*key, *sequence));
    let symlinks = events.split_off(symlinks_start);
    let mut events: Vec<Option<Event>> = events.into_iter().map(Some).collect();
    for (_, _, chunk) in ordered {
        match chunk {
            Chunk::Events(range) => {
                for event in &mut events[range] {
                    if let Some(event) = event.take() {
                        state.streamer.post(event);
                    }
                }
            }
            Chunk::Action(event) => state.streamer.post(event),
        }
    }
    for event in symlinks {
        state.streamer.post(event);
    }
    state.skipped_tests = skipped_tests;
    state.planned = Some(planned);
}

/// The stderr of a failed action, saved where Bazel keeps it
/// (`bazel-out/_tmp/actions/stderr-N`) for ActionExecuted.stderr.
fn write_stderr(execution_root: &Path, index: usize, stderr: &str) -> Option<PathBuf> {
    let directory = execution_root.join("bazel-out/_tmp/actions");
    // snapshot-unrecorded: a failed action's stderr for the build event file.
    std::fs::create_dir_all(&directory).ok()?;
    let path = directory.join(format!("stderr-{index}"));
    std::fs::write(&path, stderr).ok()?;
    Some(path)
}

/// A FailureDetail: the message, and for a spawn's non-zero exit its
/// Spawn category (failure_details.proto Spawn.Code NON_ZERO_EXIT); a spawn
/// no requested strategy can execute is NO_USABLE_STRATEGY_FOUND, its
/// message ending in a newline like SpawnStrategyResolver's (a text block;
/// genuine capture tests/fixtures/strategy_refusal).
fn failure_detail(error: &str, exit_code: i32) -> Msg {
    let reported = crate::action_console::reported(error);
    let mut message = match &reported {
        Some(reported) => reported.message,
        None => error
            .split_once("\nstdout:\n")
            .map_or(error, |(head, _)| head),
    }
    .to_owned();
    if message.contains(crate::sandbox::NO_USABLE_STRATEGY) {
        message.push('\n');
        return Msg::new().str(1, "message", message).msg(
            123,
            "spawn",
            Msg::new().enumeration(1, "code", (11, "NO_USABLE_STRATEGY_FOUND")),
        );
    }
    let spawn_exit = match &reported {
        Some(reported) => reported
            .message
            .split_once(" failed: (")
            .is_some_and(|(_, rest)| !rest.starts_with("Timeout)")),
        None => error.contains("exit status: "),
    };
    // A spawn's non-zero exit: SpawnExecException's message, without the
    // action's `PROGRESS failed: (Exit N): ` the console prints before it
    // (genuine captures tests/fixtures/bep action_failure,
    // tests/fixtures/test_dep_failure).
    if spawn_exit
        && let Some((_, rest)) = message.split_once(" failed: (Exit ")
        && let Some((code, tail)) = rest.split_once("): ")
        && code.bytes().all(|byte| byte.is_ascii_digit())
    {
        message = tail.to_owned();
    }
    let mut detail = Msg::new().str(1, "message", message);
    // AbstractSandboxSpawnRunner.runSpawn's EnvironmentalExecException for
    // outputs it cannot move out of the sandbox (B112,
    // crate::action_console::unpublished_outputs).
    if reported.as_ref().is_some_and(|reported| {
        reported
            .message
            .contains(" failed: Could not copy outputs from sandbox: ")
    }) {
        detail = detail.msg(
            137,
            "sandbox",
            Msg::new().enumeration(1, "code", (13, "COPY_OUTPUTS_IO_EXCEPTION")),
        );
    }
    if spawn_exit {
        detail = detail.msg(
            123,
            "spawn",
            Msg::new().enumeration(1, "code", (1, "NON_ZERO_EXIT")).i32(
                3,
                "spawn_exit_code",
                exit_code,
            ),
        );
    }
    detail
}

fn test_status(status: crate::test_command::TestStatus) -> (i32, &'static str) {
    (status as i32, status.name())
}

fn test_result_event(test: &TestRecord, configuration: &str) -> Event {
    let mut outputs = Vec::new();
    for (name, path) in [("test.log", &test.log), ("test.xml", &test.xml)] {
        if let Some(path) = path {
            outputs.push(
                Msg::new()
                    .str(1, "name", name)
                    .str(2, "uri", file_uri(path)),
            );
        }
    }
    let payload = Msg::new()
        .msgs(2, "test_action_output", outputs)
        .i64(
            3,
            "test_attempt_duration_millis",
            test.duration.as_millis() as i64,
        )
        .bool(4, "cached_locally", test.cached)
        .enumeration(5, "status", test_status(test.status))
        .i64(6, "test_attempt_start_millis_epoch", millis(test.start))
        .msg(
            8,
            "execution_info",
            Msg::new().str(2, "strategy", test.strategy.clone()).bool(
                6,
                "cached_remotely",
                test.cached_remotely,
            ),
        )
        .timestamp_millis(10, "test_attempt_start", millis(test.start))
        .duration(11, "test_attempt_duration", test.duration);
    Event::new(
        id::test_result(
            &test.label,
            configuration,
            test.run,
            test.shard,
            test.attempt,
        ),
        (10, "test_result", payload),
    )
}

fn test_summary_event(
    summary: &TestSummaryRecord,
    tests: &[&TestRecord],
    configuration: &str,
) -> Event {
    let first = tests.iter().map(|test| test.start).min();
    let last = tests.iter().map(|test| test.start + test.duration).max();
    let total: Duration = tests.iter().map(|test| test.duration).sum();
    let file = |path: &PathBuf| Msg::new().str(2, "uri", file_uri(path));
    let mut payload = Msg::new()
        .i32(1, "total_run_count", summary.total_run_count)
        .msgs(3, "passed", summary.passed.iter().map(file))
        .msgs(4, "failed", summary.failed.iter().map(file))
        .enumeration(5, "overall_status", test_status(summary.status))
        .i32(6, "total_num_cached", summary.num_cached)
        .i32(10, "run_count", summary.total_run_count)
        .i32(
            11,
            "shard_count",
            if summary.shard_count > 1 {
                summary.shard_count
            } else {
                0
            },
        )
        .i32(
            15,
            "attempt_count",
            tests.iter().map(|test| test.attempt).max().unwrap_or(0),
        );
    if let (Some(first), Some(last)) = (first, last) {
        payload = payload
            .i64(7, "first_start_time_millis", millis(first))
            .i64(8, "last_stop_time_millis", millis(last))
            .i64(9, "total_run_duration_millis", total.as_millis() as i64)
            .duration(12, "total_run_duration", total)
            .timestamp_millis(13, "first_start_time", millis(first))
            .timestamp_millis(14, "last_stop_time", millis(last));
    }
    Event::new(
        id::test_summary(&summary.label, configuration),
        (9, "test_summary", payload),
    )
}

/// BuildFinished, the final progress event, Aborted events for every
/// announced event that never posted, BuildToolLogs, `run`'s exec
/// request and BuildMetrics (the last message).
/// BuildToolLogs: the elapsed time, critical path and process stats (and
/// the profile's location).
fn build_tool_logs(state: &State) -> Event {
    let elapsed = state.clock.elapsed();
    let mut logs = vec![
        Msg::new().str(1, "name", "elapsed time").bytes(
            3,
            "contents",
            format!("{:.6}", elapsed.as_secs_f64()).into_bytes(),
        ),
        Msg::new().str(1, "name", "critical path").bytes(
            3,
            "contents",
            critical_path_text(&state.actions).into_bytes(),
        ),
        Msg::new().str(1, "name", "process stats").bytes(
            3,
            "contents",
            process_stats(&state.actions).into_bytes(),
        ),
    ];
    if let Some(profile) = &state.header.profile {
        logs.push(
            Msg::new()
                .str(1, "name", "command.profile.gz")
                .str(2, "uri", file_uri(profile)),
        );
    }
    Event::new(
        id::build_tool_logs(),
        (23, "build_tool_logs", Msg::new().msgs(1, "log", logs)),
    )
}

/// The requested targets whose analysis failed, before BuildFinished
/// (B117): genuine posts their TargetConfigured aborted ANALYSIS_FAILURE
/// while it analyzes (AnalysisFailureEvent), each with its own root causes
/// as children, and each AnalysisFailedCause's ConfiguredLabel aborted
/// ANALYSIS_FAILURE (AnalysisRootCauseEvent) — only one a posted
/// TargetConfigured names (no orphan); a LoadingFailedCause's
/// UnconfiguredLabel is aborted at the stream's end ([`post_final`]).
/// Requested targets that were not configured yet stay announced and are
/// aborted there too (genuine `build_two_*`). An early failure's one failed
/// target names every cause (the analysis stopped at its first error); a
/// `--keep_going` target the causes its own error reports. Linear in the
/// failed targets and their causes.
fn post_analysis_failures(state: &mut State) {
    // (label, whether it names every cause: an early failure's)
    let mut failed: Vec<(&str, bool)> = Vec::new();
    let mut known: HashSet<&str> = HashSet::new();
    if let Some(early) = state
        .early
        .as_ref()
        .filter(|early| early.kind == EarlyKind::Analysis)
    {
        for label in &early.failed {
            if known.insert(label) {
                failed.push((label, true));
            }
        }
    }
    if let Some(planned) = &state.planned {
        for label in &planned.analysis_failed {
            if known.insert(label) {
                failed.push((label, false));
            }
        }
    }
    if failed.is_empty() {
        return;
    }
    // An early failure's causes are this analysis's (none was planned); a
    // `--keep_going` build's are its plan's (S1: a snapshot hit streams the
    // miss's).
    let early = failed.iter().any(|(_, every)| *every);
    let (causes, mut of_target): (Vec<RootCause>, HashMap<String, Vec<usize>>) =
        match &state.planned {
            Some(planned) if !early => (
                planned.root_causes.causes.clone(),
                planned
                    .root_causes
                    .of_target
                    .iter()
                    .map(|(label, own)| {
                        (
                            label.clone(),
                            own.iter().map(|&index| index as usize).collect(),
                        )
                    })
                    .collect(),
            ),
            _ => {
                let recorded =
                    std::mem::take(&mut *ROOT_CAUSES.lock().unwrap_or_else(|e| e.into_inner()));
                (recorded.causes, recorded.of_target)
            }
        };
    let ids: Vec<Msg> = causes
        .iter()
        .map(|cause| {
            if cause.loading {
                id::unconfigured_label(&cause.label)
            } else {
                id::configured_label(&cause.label, cause.configuration.as_deref())
            }
        })
        .collect();
    let all: Vec<usize> = (0..causes.len()).collect();
    let mut named = vec![false; causes.len()];
    let aborted = || Msg::new().enumeration(1, "reason", (6, "ANALYSIS_FAILURE"));
    let mut events = Vec::new();
    for &(label, every) in &failed {
        let configured = id::target_configured(label);
        if state.streamer.is_posted(&configured) {
            continue;
        }
        let own = if every {
            all.clone()
        } else {
            of_target.remove(label).unwrap_or_default()
        };
        for &index in &own {
            named[index] = true;
        }
        let children = own.iter().map(|&index| ids[index].clone()).collect();
        events.push(Event::new(configured, (4, "aborted", aborted())).children(children));
    }
    drop(failed);
    // The AnalysisFailedCauses first (genuine's AnalysisRootCauseEvent
    // precedes the AnalysisFailureEvent naming it, B123), each once.
    state.loading_causes = Vec::new();
    for (index, cause) in causes.into_iter().enumerate() {
        if !named[index] {
            continue;
        }
        let id = ids[index].clone();
        if cause.loading {
            state.loading_causes.push(id);
        } else if !state.streamer.is_posted(&id) {
            let mut payload = aborted();
            if let Some(description) = cause.description {
                payload = payload.str(2, "description", description);
            }
            state.streamer.post(Event::new(id, (4, "aborted", payload)));
        }
    }
    for event in events {
        state.streamer.post(event);
    }
}

fn post_final(state: &mut State, exit_code: i32, failure: Option<&str>) {
    let now = SystemTime::now();
    // A command that failed before its workspace status posted: the empty
    // event (no execution phase).
    let status_id = id::workspace_status();
    if !state.streamer.is_posted(&status_id)
        && state
            .planned
            .as_ref()
            .is_some_and(|planned| !planned.execute)
    {
        state.streamer.post(workspace_status_event(&[]));
    }
    post_analysis_failures(state);
    let mut children = vec![id::build_tool_logs(), id::build_metrics()];
    if state.exec_request.is_some() {
        children.push(id::exec_request());
    }
    // An analysis failure is ExitCode.PARSING_FAILURE (BuildTool's
    // ViewCreationFailedException handler), also exit code 1.
    let exit_name = match &state.early {
        Some(early) if early.kind == EarlyKind::Analysis && exit_code == 1 => "PARSING_FAILURE",
        _ => exit_code_name(exit_code),
    };
    let mut finished = Msg::new()
        .bool(1, "overall_success", exit_code == 0)
        .i64(2, "finish_time_millis", millis(now))
        .msg(
            3,
            "exit_code",
            Msg::new()
                .str(1, "name", exit_name)
                .i32(2, "code", exit_code),
        )
        .timestamp_millis(5, "finish_time", millis(now));
    if exit_code != 0 {
        // An action's failure is BuildFinished's detail for a `build` (or
        // `run`), --keep_going or not; `test` reports none (genuine captures
        // tests/fixtures/test_dep_failure, tests/fixtures/bep).
        let action_detail = state.header.command != "test";
        let message = state
            .actions
            .iter()
            .filter(|_| action_detail)
            .find(|action| !action.success)
            .and_then(|action| action.error.clone())
            .or_else(|| failure.map(str::to_owned));
        if let Some(message) = message {
            let code = state
                .actions
                .iter()
                .find(|action| !action.success)
                .map_or(1, |action| action.exit_code);
            let mut detail = failure_detail(&message, code);
            let parse = matches!(
                &state.early,
                Some(EarlyFailure {
                    kind: EarlyKind::Loading { parse: true, .. },
                    ..
                })
            );
            if parse {
                detail = detail.msg(
                    142,
                    "target_patterns",
                    Msg::new().enumeration(1, "code", (8, "LABEL_SYNTAX_ERROR")),
                );
            } else if (state.early.is_some() || keep_going_category(&message).is_some())
                && let Some((field, name, value)) = early_failure_category(&message)
            {
                detail = detail.msg(field, name, Msg::new().enumeration(1, "code", value));
            }
            finished = finished.msg(6, "failure_detail", detail);
        }
    }
    state
        .streamer
        .post(Event::new(id::build_finished(), (14, "finished", finished)).children(children));
    // `test` and `run` post BuildToolLogs right after BuildFinished, `build`
    // after the final progress and the aborted events (genuine
    // tests/fixtures/bep, tests/fixtures/test_dep_failure's `bep_order`).
    let logs_first = matches!(state.header.command.as_str(), "test" | "run");
    if logs_first {
        let logs = build_tool_logs(state);
        state.streamer.post(logs);
    }
    // ProgressEvent.finalProgressUpdate: the chain's last link.
    let final_progress = Event::new(
        id::progress(state.streamer.progress_count),
        (3, "progress", Msg::new()),
    );
    state.streamer.post(final_progress);
    // clearAnnouncedEvents: every announced, unposted event is aborted.
    let reason = match &state.planned {
        Some(planned) if !planned.execute => (9, "NO_BUILD"),
        Some(_) => (10, "INCOMPLETE"),
        None if exit_code == 0 => (10, "INCOMPLETE"),
        None => (5, "LOADING_FAILURE"),
    };
    let final_ids = [
        id::build_tool_logs().encode(),
        id::build_metrics().encode(),
        id::exec_request().encode(),
    ];
    let mut pending: Vec<Vec<u8>> = state
        .streamer
        .announced
        .difference(&state.streamer.posted)
        .filter(|key| !final_ids.contains(key))
        .cloned()
        .collect();
    pending.sort();
    let pending_ids = aborted_ids(state, &pending);
    // An early failure (B106): the failed pattern's loading failure with its
    // message, the requested targets' analysis failure.
    let pattern_id = id::pattern(&state.header.patterns).encode();
    // The ids the arms below look for, encoded once (a `test //...` of many
    // targets aborts many events).
    let early_failed: HashSet<Vec<u8>> = state.early.as_ref().map_or_else(HashSet::new, |early| {
        early
            .failed
            .iter()
            .map(|label| id::target_configured(label).encode())
            .collect()
    });
    let (planned_completions, analysis_failed): (HashSet<Vec<u8>>, HashSet<Vec<u8>>) = state
        .planned
        .as_ref()
        .map_or_else(Default::default, |planned| {
            let completions = planned
                .plan
                .targets
                .iter()
                .map(|target| {
                    let configuration = planned
                        .plan
                        .configurations
                        .get(target.configuration)
                        .map_or("none", |configuration| configuration.id.as_str());
                    id::target_completed(&target.label, configuration).encode()
                })
                .collect();
            let analysis_failed = planned
                .analysis_failed
                .iter()
                .map(|label| id::target_configured(label).encode())
                .collect();
            (completions, analysis_failed)
        });
    let skipped_tests: HashSet<Vec<u8>> = state.skipped_tests.iter().map(Msg::encode).collect();
    let loading_causes: HashSet<Vec<u8>> = state.loading_causes.iter().map(Msg::encode).collect();
    let unconfigured: HashSet<Vec<u8>> = state.early.as_ref().map_or_else(HashSet::new, |early| {
        early
            .unconfigured
            .iter()
            .map(|label| id::target_configured(label).encode())
            .collect()
    });
    for aborted in pending_ids {
        let mut payload = Msg::new();
        let key = aborted.encode();
        match &state.early {
            Some(EarlyFailure {
                kind: EarlyKind::Loading { reported, .. },
                pattern_description,
                ..
            }) if key == pattern_id => {
                if *reported {
                    payload = payload.enumeration(1, "reason", (5, "LOADING_FAILURE"));
                    if let Some(description) = pattern_description {
                        payload = payload.str(2, "description", description.clone());
                    }
                }
            }
            Some(early) if early_failed.contains(&key) => match early.kind {
                EarlyKind::Analysis => {
                    payload = payload.enumeration(1, "reason", (6, "ANALYSIS_FAILURE"));
                }
                EarlyKind::Inputs => {
                    payload = payload.enumeration(1, "reason", (10, "INCOMPLETE"));
                }
                EarlyKind::Unrunnable | EarlyKind::Loading { .. } => {}
            },
            // The TargetComplete of a requested target that was configured
            // when another one's analysis failed (B106, genuine
            // `build_two_dep_fail`; `test` and `run` abort it without a
            // reason, as an incompatible target's).
            Some(EarlyFailure {
                kind: EarlyKind::Analysis,
                ..
            }) if planned_completions.contains(&key) => {
                if state.header.command == "build" {
                    payload = payload.enumeration(1, "reason", (10, "INCOMPLETE"));
                }
            }
            // A requested target whose analysis failed under --keep_going
            // (AnalysisFailureEvent: ANALYSIS_FAILURE, genuine 9.3.1).
            _ if analysis_failed.contains(&key) => {
                payload = payload.enumeration(1, "reason", (6, "ANALYSIS_FAILURE"));
            }
            // A loading root cause (B117): INCOMPLETE when a `build` (also
            // `--nobuild`) stopped at it, none under --keep_going or for
            // `test` (genuine `build_missing_target`, `_kg`,
            // `test_two_missing_target`).
            // A requested target a missing dependency stopped before it
            // was configured (B120, genuine `build_two_*`, `test_two_*`).
            _ if loading_causes.contains(&key) || unconfigured.contains(&key) => {
                if matches!(
                    &state.early,
                    Some(EarlyFailure {
                        kind: EarlyKind::Analysis,
                        ..
                    })
                ) && state.header.command == "build"
                {
                    payload = payload.enumeration(1, "reason", (10, "INCOMPLETE"));
                }
            }
            // A test a failure kept from completing: `test` aborts its
            // TargetComplete without a reason (B108, genuine
            // tests/fixtures/test_dep_failure; `build` says INCOMPLETE).
            // A test that built but did not run: `test` aborts its attempts
            // and summary without a reason (B111).
            _ if state.header.command == "test"
                && (planned_completions.contains(&key) || skipped_tests.contains(&key)) => {}
            _ => payload = payload.enumeration(1, "reason", reason),
        }
        state
            .streamer
            .post(Event::new(aborted, (4, "aborted", payload)));
    }
    if !logs_first {
        let logs = build_tool_logs(state);
        state.streamer.post(logs);
    }
    if let Some(request) = state.exec_request.take() {
        use std::os::unix::ffi::OsStrExt as _;
        let payload = Msg::new()
            .bytes(
                1,
                "working_directory",
                request.working_directory.as_os_str().as_bytes().to_vec(),
            )
            .bytes_list(
                2,
                "argv",
                request.argv.iter().map(|arg| arg.as_bytes().to_vec()),
            )
            .msgs(
                3,
                "environment_variable",
                request.environment.iter().map(|(name, value)| {
                    Msg::new().bytes(1, "name", name.as_bytes().to_vec()).bytes(
                        2,
                        "value",
                        value.as_bytes().to_vec(),
                    )
                }),
            )
            .bool(5, "should_exec", true);
        state.streamer.post(Event::new(
            id::exec_request(),
            (29, "exec_request", payload),
        ));
    }
    let metrics = build_metrics(state, state.clock.elapsed());
    state.streamer.post(Event::new(
        id::build_metrics(),
        (24, "build_metrics", metrics),
    ));
}

/// The announced, unposted ids among the encodings `pending`, as messages.
/// Every announcement this stream makes is one of a known set, so the
/// encodings are mapped back through the ids the stream built.
fn aborted_ids(state: &State, pending: &[Vec<u8>]) -> Vec<Msg> {
    let mut known: Vec<Msg> = vec![
        id::unstructured_command_line(),
        id::structured_command_line("original"),
        id::structured_command_line("canonical"),
        id::structured_command_line("tool"),
        id::build_metadata(),
        id::options_parsed(),
        id::workspace_status(),
        id::pattern(&state.header.patterns),
        id::workspace(),
    ];
    if let Some(planned) = &state.planned {
        for target in &planned.plan.targets {
            known.push(id::target_configured(&target.label));
            let configuration = planned
                .plan
                .configurations
                .get(target.configuration)
                .map_or("none", |configuration| configuration.id.as_str());
            known.push(id::target_completed(&target.label, configuration));
        }
        for label in &planned.analysis_failed {
            known.push(id::target_configured(label));
        }
    }
    if let Some(early) = &state.early {
        for label in early.failed.iter().chain(&early.unconfigured) {
            known.push(id::target_configured(label));
        }
    }
    known.extend(state.loading_causes.iter().cloned());
    for count in 0..=state.streamer.progress_count + 1 {
        known.push(id::progress(count));
    }
    known.extend(state.skipped_tests.iter().cloned());
    let by_key: HashMap<Vec<u8>, Msg> = known
        .into_iter()
        .map(|message| (message.encode(), message))
        .collect();
    pending
        .iter()
        .filter_map(|key| by_key.get(key).cloned())
        .collect()
}

/// The critical path log (CriticalPathSummary-like): the longest chain of
/// finished actions by wall time, approximated by the actions' own spans.
fn critical_path_text(actions: &[ActionRecord]) -> String {
    let path = crate::profile::critical_path();
    let total: Duration = path.iter().map(|(_, duration)| *duration).sum();
    let mut text = format!("Critical Path: {:.2}s", total.as_secs_f64());
    for (description, duration) in &path {
        text.push_str(&format!(
            "\n  {:.2}s action '{description}'",
            duration.as_secs_f64()
        ));
    }
    let _ = actions;
    text
}

/// `N processes: X action cache hit, R remote cache hit, Y internal,
/// E remote, Z <strategy>.`
fn process_stats(actions: &[ActionRecord]) -> String {
    let hits = actions.iter().filter(|action| action.cache_hit).count();
    let executed: Vec<&ActionRecord> = actions
        .iter()
        .filter(|action| !action.cache_hit && action.success)
        .collect();
    let remote_hits = executed.iter().filter(|action| action.remote_hit).count();
    let remote = executed
        .iter()
        .filter(|action| action.remote_executed)
        .count();
    let spawns = executed
        .iter()
        .filter(|action| !action.remote_hit && !action.remote_executed)
        .filter(|action| !action.argv.is_empty() || action.mnemonic == "Genrule")
        .count();
    let internal = executed.len() - spawns - remote_hits - remote;
    let total = executed.len();
    let mut parts = Vec::new();
    if hits > 0 {
        parts.push(format!("{hits} action cache hit"));
    }
    if remote_hits > 0 {
        parts.push(format!("{remote_hits} remote cache hit"));
    }
    if internal > 0 {
        parts.push(format!("{internal} internal"));
    }
    if remote > 0 {
        parts.push(format!("{remote} remote"));
    }
    if spawns > 0 {
        let strategy = if crate::sandbox::all_sandboxed() {
            crate::sandbox::sandboxed_runner_name()
        } else {
            "local"
        };
        parts.push(format!("{spawns} {strategy}"));
    }
    let noun = if total == 1 { "process" } else { "processes" };
    if parts.is_empty() {
        format!("{total} {noun}.")
    } else {
        format!("{total} {noun}: {}.", parts.join(", "))
    }
}

/// BuildMetrics: the action summary (per mnemonic), target and timing
/// metrics; the JVM- and Skyframe-specific ones are left out.
fn build_metrics(state: &State, elapsed: Duration) -> Msg {
    let (created, created_by_mnemonic) = state
        .planned
        .as_ref()
        .map(|planned| (planned.actions_created, planned.created_by_mnemonic.clone()))
        .unwrap_or_default();
    let mut by_mnemonic: BTreeMap<String, (i64, i64, i64)> = BTreeMap::new();
    let mut executed = 0i64;
    for action in &state.actions {
        if action.cache_hit || !action.success {
            continue;
        }
        executed += 1;
        let entry = by_mnemonic
            .entry(action.mnemonic.clone())
            .or_insert((0, i64::MAX, 0));
        entry.0 += 1;
        entry.1 = entry.1.min(millis(action.start));
        entry.2 = entry.2.max(millis(action.end));
    }
    let mut mnemonics: Vec<&String> = created_by_mnemonic.keys().collect();
    for mnemonic in by_mnemonic.keys() {
        if !created_by_mnemonic.contains_key(mnemonic) {
            mnemonics.push(mnemonic);
        }
    }
    let action_data = mnemonics.into_iter().map(|mnemonic| {
        let mut data = Msg::new().str(1, "mnemonic", mnemonic.clone());
        if let Some((count, first, last)) = by_mnemonic.get(mnemonic) {
            data = data
                .i64(2, "actions_executed", *count)
                .i64(3, "first_started_ms", *first)
                .i64(4, "last_ended_ms", *last);
        }
        data.i64(
            7,
            "actions_created",
            created_by_mnemonic.get(mnemonic).copied().unwrap_or(0) as i64,
        )
    });
    let action_summary = Msg::new()
        .i64(1, "actions_created", created as i64)
        .i64(2, "actions_executed", executed)
        .i64(3, "actions_created_not_including_aspects", created as i64)
        .msgs(4, "action_data", action_data)
        .msgs(
            6,
            "runner_count",
            [Msg::new()
                .str(1, "name", "total")
                .i32(2, "count", executed as i32)],
        );
    let targets = state
        .planned
        .as_ref()
        .map_or(0, |planned| planned.plan.targets.len() as i64);
    let (user, system) = crate::profile::cpu_times();
    let timing = Msg::new()
        .i64(1, "cpu_time_in_ms", (user + system).as_millis() as i64)
        .i64(2, "wall_time_in_ms", elapsed.as_millis() as i64)
        .i64(
            3,
            "analysis_phase_time_in_ms",
            crate::profile::phase_millis("plan.start", "plan.end"),
        )
        .i64(
            4,
            "execution_phase_time_in_ms",
            crate::profile::phase_millis("plan.end", "execute.end"),
        )
        .duration(
            6,
            "critical_path_time",
            crate::profile::critical_path()
                .iter()
                .map(|(_, duration)| *duration)
                .sum(),
        );
    Msg::new()
        .msg(1, "action_summary", action_summary)
        .msg(
            3,
            "target_metrics",
            Msg::new().i64(2, "targets_configured", targets).i64(
                3,
                "targets_configured_not_including_aspects",
                targets,
            ),
        )
        .msg(5, "timing_metrics", timing)
        .msg(
            6,
            "cumulative_metrics",
            Msg::new()
                .i32(11, "num_analyses", 1)
                .i32(12, "num_builds", 1),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn streamer() -> Streamer {
        Streamer {
            transports: Vec::new(),
            announced: HashSet::new(),
            posted: HashSet::new(),
            progress_count: 0,
            started: false,
            error: None,
        }
    }

    /// B112 review: outputs a sandboxed spawn could not publish carry
    /// genuine's Sandbox category (COPY_OUTPUTS_IO_EXCEPTION).
    #[test]
    fn unpublished_sandbox_outputs_carry_the_sandbox_code() {
        let error = format!(
            "{}linux-sandbox\u{2}/ws/BUILD:1:1: \u{2}Executing genrule //:x failed: Could not copy outputs from sandbox: boom\u{3}\u{3}",
            crate::action_console::REPORTED
        );
        let json = failure_detail(&error, 0).to_json();
        assert!(
            json.contains("\"sandbox\":{\"code\":\"COPY_OUTPUTS_IO_EXCEPTION\"}"),
            "{json}"
        );
        assert!(
            json.contains(
                "\"message\":\"Executing genrule //:x failed: Could not copy outputs from sandbox: boom\""
            ),
            "{json}"
        );
        let other = format!(
            "{}local\u{2}\u{2}Executing genrule //:x failed: not all outputs were created or valid\u{3}\u{3}",
            crate::action_console::REPORTED
        );
        assert!(!failure_detail(&other, 0).to_json().contains("sandbox"));
    }

    #[test]
    fn unannounced_events_link_through_the_progress_chain() {
        let mut streamer = streamer();
        streamer.post(
            Event::new(id::started(), (5, "started", Msg::new()))
                .children(vec![id::progress(0), id::build_finished()]),
        );
        streamer.post(Event::new(
            id::workspace(),
            (25, "workspace_info", Msg::new()),
        ));
        assert_eq!(streamer.progress_count, 1);
        assert!(streamer.is_posted(&id::progress(0)));
        streamer.post(Event::new(
            id::build_finished(),
            (14, "finished", Msg::new()),
        ));
        // progress 1 is still announced.
        assert_ne!(streamer.announced.len(), streamer.posted.len());
        streamer.post(Event::new(id::progress(1), (3, "progress", Msg::new())));
        assert_eq!(streamer.announced.len(), streamer.posted.len());
    }

    #[test]
    fn options_parse_files_and_reject_the_backend() {
        let mut options = Options::default();
        assert_eq!(
            options.parse("--build_event_json_file=/x.json", None),
            Some(Ok(false))
        );
        assert_eq!(
            options.parse("--build_event_text_file", Some("t")),
            Some(Ok(true))
        );
        assert_eq!(
            options.parse("--nobuild_event_json_file_path_conversion", None),
            Some(Ok(false))
        );
        assert_eq!(
            options.parse("--build_event_publish_all_actions", None),
            Some(Ok(false))
        );
        assert_eq!(options.parse("--build_metadata=A=b", None), Some(Ok(false)));
        assert_eq!(options.parse("--jobs=2", None), None);
        assert!(options.enabled() && options.publish_all_actions);
        assert_eq!(
            options.build_metadata,
            vec![("A".to_owned(), "b".to_owned())]
        );
        assert!(options.validate().is_ok());
        options.parse("--bes_backend=grpc://x", None);
        assert!(options.validate().is_ok() && options.bes.enabled());
        options.parse("--bes_proxy=unix:/s", None);
        assert!(options.validate().unwrap_err().contains("not implemented"));
        assert!(
            options
                .parse("--build_event_json_file_upload_mode=bogus", None)
                .unwrap()
                .is_err()
        );
    }

    #[test]
    fn helpers() {
        assert_eq!(
            exit_code_of("action 'x' failed (exit status: 3):\nstdout:"),
            3
        );
        assert_eq!(
            exit_code_of("LOC: Executing genrule //x failed: (Exit 4): bash failed: ..."),
            4
        );
        assert_eq!(
            exit_code_of("LOC: Executing genrule //x failed: (Killed): bash failed: ..."),
            137
        );
        assert_eq!(action_label("//pkg:a#0"), "//pkg:a");
        assert_eq!(action_label("@@r+//p:t#runfiles_tree"), "@@r+//p:t");
        assert_eq!(file_uri(Path::new("/a b/c")), "file:///a%20b/c");
        assert_eq!(
            split_option("--noshow_progress"),
            ("show_progress".to_owned(), "0".to_owned())
        );
        assert_eq!(
            split_option("--color=no"),
            ("color".to_owned(), "no".to_owned())
        );
        let id = invocation_id();
        assert_eq!(id.len(), 36);
        assert_eq!(&id[14..15], "4");
    }
}
