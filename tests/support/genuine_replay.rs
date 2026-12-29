// A genuine capture replayed natively (B106 tests/fatal_console.rs, B107
// tests/syntax_errors.rs, B108 tests/test_dep_failure.rs): each row of a
// fixture's reference_receipt.json (capture.py) runs on a fresh cache and is
// compared per its [`Mode`]. Needs `fixture_dir()` and the explicit_modules
// and module_archives support files.

/// How a row is compared (the replaying test's documentation; the declared
/// differences in its docs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // each replaying test declares some of the modes
enum Mode {
    /// stderr, stdout, exit code and the build events.
    Full,
    /// stderr, stdout and exit code; of the build events BuildFinished's
    /// exit code (a `--keep_going` pattern failure's Pattern event, the
    /// TargetConfigured/TargetComplete events of missing inputs: declared).
    Console,
    /// stdout, exit code and stderr from the first line starting with the
    /// prefix on (the error's own text differs: a Starlark traceback's
    /// format, a syntax error's, a package with errors).
    From(&'static str),
    /// stdout, exit code and stderr without the `INFO: N processes` line
    /// (genuine's internal actions that ran before the failure interrupted
    /// them; the internal count of a runfiles tree).
    WithoutProcesses,
    /// [`Mode::WithoutProcesses`] and the build events.
    WithoutProcessesWithEvents,
    /// Exit code and stderr without the `INFO: N processes` line: which
    /// requested targets genuine reports failed is a race (stdout's test
    /// summary, the build events).
    StderrWithoutProcesses,
    /// stdout, exit code, the build events and stderr without the lines
    /// that contain the text (a genuine report native does not make).
    Without(&'static str),
    /// [`Mode::Console`] without the stderr lines that contain the text
    /// (a line genuine prints in some runs only: `test`'s `Skipping`).
    ConsoleWithout(&'static str),
    /// stdout, exit code, the build events (but BuildFinished's detail: which
    /// failure is the build's own) and stderr as a multiset of lines (two
    /// failing targets' events in Skyframe's evaluation order, which varies
    /// between genuine's runs).
    Unordered,
    /// [`Mode::Unordered`] from the first line starting with the prefix on
    /// (a package with errors' traceback, then events in Skyframe's order).
    FromUnordered(&'static str),
    /// [`Mode::From`] and the build events, a rule error's root-cause
    /// description (its Starlark traceback: the error's own text) aside
    /// (B123).
    FromWithEvents(&'static str),
    /// [`Mode::Full`] with the two labels exchanged in the native output:
    /// which of the requested targets a fail-fast build stops at is
    /// genuine's evaluation race (native: the first in order).
    Swapped(&'static str, &'static str),
    /// stdout and exit code (a successful command's console, unchanged:
    /// genuine runs the workspace status action of an empty build and
    /// prints `cquery`'s build summary).
    ExitOnly,
    /// Not compared: `cquery --keep_going` is unsupported natively.
    Unsupported,
}

/// A scratch directory holding the workspaces and the caches.
struct Scratch(tempfile::TempDir);

impl Drop for Scratch {
    fn drop(&mut self) {
        // Published outputs and sealed trees are read-only.
        let _ = Command::new("chmod")
            .args(["-R", "u+w"])
            .arg(self.0.path())
            .status();
    }
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// `line` without ANSI SGR sequences.
fn strip_attributes(line: &str) -> String {
    let mut out = String::new();
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            for c in chars.by_ref() {
                if c == 'm' {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// `(HEX)` configuration ids of 6, 7 or 64 hex digits and `(config: HEX)`
/// as `(CONFIG)` / `(config: CONFIG)`, and a select() error's
/// `configuration identifier HEX` and `bazel config HEX` as `CONFIG`.
fn normalize_config_ids(line: &str) -> String {
    let mut line = line.to_owned();
    for lead in ["configuration identifier ", "bazel config "] {
        if let Some(at) = line.find(lead) {
            let start = at + lead.len();
            let digits = line[start..]
                .bytes()
                .take_while(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
                .count();
            if digits >= 6 {
                line.replace_range(start..start + digits, "CONFIG");
            }
        }
    }
    let line = line.as_str();
    let mut out = String::new();
    let mut rest = line;
    while let Some(open) = rest.find('(') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let (prefix, body) = match after.strip_prefix("config: ") {
            Some(body) => ("config: ", body),
            None => ("", after),
        };
        let digits = body
            .bytes()
            .take_while(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
            .count();
        if body[digits..].starts_with(')')
            && (matches!(digits, 6 | 7 | 64) || (!prefix.is_empty() && digits > 0))
        {
            out.push('(');
            out.push_str(prefix);
            out.push_str("CONFIG)");
            rest = &body[digits + 1..];
        } else {
            out.push('(');
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

/// capture.py's `console` (its DROP prefixes, ` in N.Ns` as ` in <T>s`),
/// then the comparison's normalization: no empty lines, no native notes, no
/// UiStateTracker `currently loading:` detail, attributes stripped, the
/// configuration ids normalized.
fn console(text: &str, ws: &str, scratch: &str) -> Vec<String> {
    const DROP: &[&str] = &[
        "INFO: Analyzed ",
        "INFO: Found ",
        "INFO: Elapsed time",
        "INFO: Invocation ID",
        "Loading:",
        "Analyzing:",
        "Computing main repo mapping",
        "INFO: From ",
        "DEBUG: ",
        "INFO: Reading ",
        "INFO: Current date",
        "Extracting Bazel installation",
        "Starting local Bazel server",
        "OpenJDK 64-Bit Server VM warning",
        "bazel-rs: memory limit defaulted",
        "bazel-rs: peak RSS",
        "    currently loading: ",
        // (Genuine `query`'s progress lines on its stdout.)
        " no actions running",
    ];
    let progress = |line: &str| {
        line.strip_prefix('[')
            .and_then(|rest| rest.split_once(" / "))
            .is_some_and(|(done, _)| !done.is_empty() && done.bytes().all(|b| b.is_ascii_digit()))
    };
    text.lines()
        .map(|line| strip_attributes(&line.replace(ws, "<WS>").replace(scratch, "<S>")))
        .filter(|line| {
            !line.is_empty()
                && !DROP.iter().any(|prefix| line.starts_with(prefix))
                && !progress(line)
        })
        .map(|line| {
            let line = match line.split_once(" in ") {
                Some((head, rest))
                    if rest
                        .split_once('s')
                        .is_some_and(|(seconds, _)| seconds.parse::<f64>().is_ok()) =>
                {
                    let (_, tail) = rest.split_once('s').unwrap();
                    format!("{head} in <T>s{tail}")
                }
                _ => line,
            };
            stack_overflow_location(&normalize_config_ids(&test_stats(&line)))
        })
        .collect()
}

/// A test's `Stats over N runs: max = Xs, min = Xs, avg = Xs, dev = Xs`
/// with its timings as `<T>`.
fn test_stats(line: &str) -> String {
    let Some(at) = line.find("Stats over ") else {
        return line.to_owned();
    };
    let Some((head, _)) = line[at..].split_once(": max = ") else {
        return line.to_owned();
    };
    format!(
        "{}{head}: max = <T>s, min = <T>s, avg = <T>s, dev = <T>s",
        &line[..at]
    )
}

/// A stack overflow's `PATH:LINE:COLUMN: internal error: stack overflow in
/// Starlark parser…` as `PATH:<L>:<C>: …`: genuine reports it wherever its
/// JVM stack ran out, which varies run to run (B109, declared; native at
/// its parser's nesting limit).
fn stack_overflow_location(line: &str) -> String {
    const MESSAGE: &str = ": internal error: stack overflow in Starlark parser.";
    let Some(at) = line.find(MESSAGE) else {
        return line.to_owned();
    };
    let head = &line[..at];
    let mut parts = head.rsplitn(3, ':');
    let (Some(column), Some(row), Some(path)) = (parts.next(), parts.next(), parts.next()) else {
        return line.to_owned();
    };
    if column.parse::<u64>().is_err() || row.parse::<u64>().is_err() {
        return line.to_owned();
    }
    format!("{path}:<L>:<C>{}", &line[at..])
}

/// An event id as capture.py's `id_text`: `kind` or `kind LABEL`, a pattern
/// as `pattern P...`.
fn id_text(id: &serde_json::Value) -> String {
    let (kind, body) = id.as_object().unwrap().iter().next().unwrap();
    if kind == "pattern" || kind == "patternSkipped" {
        let patterns: Vec<&str> = body["pattern"]
            .as_array()
            .map(|items| items.iter().map(|item| item.as_str().unwrap()).collect())
            .unwrap_or_default();
        return format!("{kind} {}", patterns.join(" "));
    }
    let label = body.get("label").and_then(serde_json::Value::as_str);
    if kind == "testResult"
        && let Some(label) = label
    {
        return format!(
            "{kind} {label} run {} shard {} attempt {}",
            body["run"], body["shard"], body["attempt"]
        );
    }
    match label {
        Some(label) => format!("{kind} {label}"),
        None => kind.clone(),
    }
}

/// capture.py's `bep_events` of a build event JSON file, as the
/// comparison's projection: each event as sorted JSON text, the root-cause
/// ids genuine aborts left out (but for a receipt that records the stream's
/// end, `root_causes`: B117), hex ids normalized, sorted (the order of
/// concurrent events is no contract).
fn bep_events(text: &str, extended: bool, root_causes: bool) -> Vec<String> {
    let mut events = Vec::new();
    for line in text.lines() {
        let event: serde_json::Value = serde_json::from_str(line).unwrap();
        let ident = id_text(&event["id"]);
        let get =
            |value: &serde_json::Value, key: &str| value.get(key).cloned().unwrap_or_default();
        let summary = if let Some(aborted) = event.get("aborted") {
            if !root_causes
                && (ident.starts_with("configuredLabel ")
                    || ident.starts_with("unconfiguredLabel "))
            {
                continue;
            }
            serde_json::json!({"aborted": ident, "reason": get(aborted, "reason"),
                "description": get(aborted, "description")})
        } else if event.get("expanded").is_some() {
            serde_json::json!({"expanded": ident})
        } else if event.get("configured").is_some() {
            serde_json::json!({"configured": ident})
        } else if let Some(completed) = event.get("completed") {
            let mut summary = serde_json::json!({"completed": ident,
                "success": completed.get("success").cloned().unwrap_or(serde_json::json!(false)),
                "failureDetail": get(completed, "failureDetail")});
            // A receipt that records them (capture.py of B111): the output
            // groups' names and the announced children's ids.
            if extended {
                let groups: Vec<serde_json::Value> = completed
                    .get("outputGroup")
                    .and_then(serde_json::Value::as_array)
                    .into_iter()
                    .flatten()
                    .map(|group| group["name"].clone())
                    .collect();
                let mut children: Vec<String> = event
                    .get("children")
                    .and_then(serde_json::Value::as_array)
                    .into_iter()
                    .flatten()
                    .map(id_text)
                    .collect();
                children.sort();
                summary["outputGroups"] = serde_json::json!(groups);
                summary["children"] = serde_json::json!(children);
            }
            summary
        } else if let Some(action) = event.get("action") {
            serde_json::json!({"action": get(action, "label"), "type": get(action, "type"),
                "exitCode": get(action, "exitCode"), "failureDetail": get(action, "failureDetail")})
        } else if let Some(summary) = event.get("testSummary") {
            serde_json::json!({"testSummary": ident, "status": get(summary, "overallStatus")})
        } else if let Some(finished) = event.get("finished") {
            serde_json::json!({"finished": get(finished, "exitCode"),
                "failureDetail": get(finished, "failureDetail")})
        } else {
            continue;
        };
        events.push(normalize_hex(&summary.to_string()));
    }
    events.sort();
    events
}

/// capture.py's `bep_order`: the ids from BuildFinished on, in order (no
/// progress), an aborted one marked; each run of aborted ids sorted
/// (genuine posts them in its HashSet's order, which varies run to run).
fn bep_order(ids: Vec<String>) -> Vec<String> {
    let mut ordered = Vec::new();
    let mut aborted = Vec::new();
    for id in ids {
        if id.ends_with(" (aborted)") {
            aborted.push(id);
        } else {
            aborted.sort();
            ordered.append(&mut aborted);
            ordered.push(id);
        }
    }
    aborted.sort();
    ordered.append(&mut aborted);
    ordered
}

/// A projected event (bep_events) without its description when it is an
/// aborted ConfiguredLabel of a rule error (anything but a missing
/// package's NoSuchPackageException), and BuildFinished without the
/// detail of an early failure (which quotes the rule error).
fn without_rule_error_description(event: &str) -> String {
    let mut value: serde_json::Value = serde_json::from_str(event).unwrap();
    let rule_error = value["aborted"]
        .as_str()
        .is_some_and(|id| id.starts_with("configuredLabel "))
        && !value["description"]
            .as_str()
            .is_some_and(|description| description.starts_with("no such package '"));
    if rule_error {
        value["description"] = serde_json::json!("<rule error>");
    }
    // An early failure's detail names the rule error (its text, too).
    if value.get("finished").is_some()
        && value["failureDetail"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("; build aborted: "))
    {
        value["failureDetail"] = serde_json::json!("<rule error>");
    }
    value.to_string()
}

/// capture.py's `bep_children` of the native build event file: each
/// aborted TargetConfigured's children (its root causes, B117), sorted, a
/// ConfiguredLabel's with whether it names a configuration.
fn native_bep_children(text: &str) -> serde_json::Map<String, serde_json::Value> {
    let mut children = serde_json::Map::new();
    for line in text.lines() {
        let event: serde_json::Value = serde_json::from_str(line).unwrap();
        let ident = id_text(&event["id"]);
        if !ident.starts_with("targetConfigured ") || event.get("aborted").is_none() {
            continue;
        }
        let mut named: Vec<String> = event["children"]
            .as_array()
            .map(|ids| {
                ids.iter()
                    .map(|child| {
                        let text = id_text(child);
                        match child.get("configuredLabel") {
                            Some(body)
                                if body["configuration"]["id"]
                                    .as_str()
                                    .is_some_and(|id| !id.is_empty()) =>
                            {
                                format!("{text} (configuration)")
                            }
                            Some(_) => format!("{text} (no configuration)"),
                            None => text,
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        named.sort();
        children.insert(ident, serde_json::json!(named));
    }
    children
}

/// capture.py's `exec_order` (B123): the ActionExecuted, TargetComplete,
/// TestResult and TestSummary ids before BuildFinished, in order, each run of
/// consecutive ids of one kind sorted (the order of two actions failing
/// together, or of two targets completing together, is genuine's race).
fn exec_order(ids: Vec<String>) -> Vec<String> {
    let mut ordered = Vec::new();
    let mut run: Vec<String> = Vec::new();
    for id in ids {
        if run
            .first()
            .is_some_and(|first| first.split(' ').next() != id.split(' ').next())
        {
            run.sort();
            ordered.append(&mut run);
        }
        run.push(id);
    }
    run.sort();
    ordered.append(&mut run);
    ordered
}

/// The native build event file's [`exec_order`] ids.
fn native_exec_order(text: &str) -> Vec<String> {
    let mut ids = Vec::new();
    for line in text.lines() {
        let event: serde_json::Value = serde_json::from_str(line).unwrap();
        let ident = id_text(&event["id"]);
        if ident == "buildFinished" {
            break;
        }
        if [
            "actionCompleted ",
            "targetCompleted ",
            "testResult ",
            "testSummary ",
        ]
        .iter()
        .any(|kind| ident.starts_with(kind))
        {
            ids.push(ident);
        }
    }
    exec_order(ids)
}

/// The native build event file's [`bep_order`] ids.
fn native_bep_order(text: &str) -> Vec<String> {
    let mut ids = Vec::new();
    for line in text.lines() {
        let event: serde_json::Value = serde_json::from_str(line).unwrap();
        let ident = id_text(&event["id"]);
        if (ident == "buildFinished" || !ids.is_empty()) && !ident.starts_with("progress") {
            let aborted = if event.get("aborted").is_some() {
                " (aborted)"
            } else {
                ""
            };
            ids.push(format!("{ident}{aborted}"));
        }
    }
    bep_order(ids)
}

/// The receipt's `bep` projection (capture.py's summaries) like
/// [`bep_events`]'.
fn receipt_events(value: &serde_json::Value, root_causes: bool) -> Option<Vec<String>> {
    let mut events: Vec<String> = value
        .as_array()?
        .iter()
        .filter(|event| {
            root_causes
                || !event
                    .get("aborted")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|id| {
                        id.starts_with("configuredLabel ") || id.starts_with("unconfiguredLabel ")
                    })
        })
        .map(|event| {
            // Missing keys as null, like the native projection's.
            let mut event = event.clone();
            let keys: &[&str] = if event.get("aborted").is_some() {
                &["reason", "description"]
            } else if event.get("completed").is_some() || event.get("finished").is_some() {
                &["failureDetail"]
            } else {
                &[]
            };
            for key in keys {
                if event.get(*key).is_none() {
                    event[*key] = serde_json::Value::Null;
                }
            }
            normalize_hex(&event.to_string())
        })
        .collect();
    events.sort();
    Some(events)
}

/// Hex runs of 6..=64 digits as `H` (configuration ids in descriptions).
fn normalize_hex(text: &str) -> String {
    let mut out = String::new();
    let mut run = String::new();
    let flush = |run: &mut String, out: &mut String| {
        let boundary =
            run.len() >= 6 && run.len() <= 64 && run.bytes().any(|byte| byte.is_ascii_digit());
        if boundary {
            out.push('H');
        } else {
            out.push_str(run);
        }
        run.clear();
    };
    for c in text.chars() {
        if c.is_ascii_digit() || ('a'..='f').contains(&c) {
            run.push(c);
        } else {
            if !run.is_empty() && (c.is_alphanumeric() || c == '_') {
                // Part of a word: not an id.
                out.push_str(&run);
                run.clear();
                out.push(c);
                continue;
            }
            flush(&mut run, &mut out);
            out.push(c);
        }
    }
    flush(&mut run, &mut out);
    out
}

fn strings(value: &serde_json::Value) -> Vec<String> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|line| line.as_str().unwrap().to_owned())
        .collect()
}

/// The receipt's console lines normalized like native's ([`console`]).
fn receipt_console(value: &serde_json::Value) -> Vec<String> {
    console(&strings(value).join("\n"), "<WS>", "<S>")
}

/// `lines` from the first one starting with `prefix` on (empty without).
fn from(lines: &[String], prefix: &str) -> Vec<String> {
    match lines.iter().position(|line| line.starts_with(prefix)) {
        Some(index) => lines[index..].to_vec(),
        None => Vec::new(),
    }
}

/// Replay every row of the fixture's receipt (`rows` of them, genuine Bazel
/// 9.3.1) natively, four at a time, each worker with its own copy of the
/// workspace (the convenience symlinks are the workspace's), each row
/// compared per `modes` ([`Mode::Full`] when not listed); every mismatch
/// fails the test.
#[allow(dead_code)] // (a test that generates files calls replay_receipt_with)
fn replay_receipt(scratch_prefix: &str, rows_expected: usize, modes: &[(&str, Mode)]) {
    replay_receipt_with(scratch_prefix, rows_expected, modes, |_| {});
}

/// [`replay_receipt`] with `prepare` adding to each worker's copy of the
/// workspace (files generated rather than kept in the fixture).
fn replay_receipt_with(
    scratch_prefix: &str,
    rows_expected: usize,
    modes: &[(&str, Mode)],
    prepare: fn(&Path),
) {
    let receipt: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(fixture_dir().join("reference_receipt.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(receipt["reference"], "bazel 9.3.1");
    let rows: Vec<(String, serde_json::Value)> = receipt["rows"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(name, row)| (name.clone(), row.clone()))
        .collect();
    assert_eq!(rows.len(), rows_expected);
    for (name, _) in modes {
        assert!(
            rows.iter().any(|(row, _)| row == name),
            "{name}: no such row"
        );
    }
    let mode = |name: &str| {
        modes
            .iter()
            .find(|(row, _)| *row == name)
            .map_or(Mode::Full, |(_, mode)| *mode)
    };
    let scratch = Scratch(
        tempfile::Builder::new()
            .prefix(scratch_prefix)
            .tempdir_in(crate::test_temp::root())
            .unwrap(),
    );
    let scratch_text = scratch.0.path().display().to_string();
    let registry = builtin_registry_flag();
    let mismatches = Mutex::new(Vec::new());
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for worker in 0..4 {
            let (rows, next, mismatches, mode) = (&rows, &next, &mismatches, &mode);
            let (scratch, scratch_text, registry) = (&scratch, &scratch_text, &registry);
            scope.spawn(move || {
                let ws = scratch.0.path().join(format!("ws{worker}"));
                copy_dir(&fixture_dir().join("workspace"), &ws);
                prepare(&ws);
                let ws_text = ws.display().to_string();
                loop {
                    let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some((name, row)) = rows.get(index) else {
                        break;
                    };
                    let mode = mode(name);
                    if mode == Mode::Unsupported {
                        continue;
                    }
                    if let Some(mismatch) = replay(
                        name,
                        row,
                        mode,
                        &ws,
                        &ws_text,
                        scratch.0.path(),
                        scratch_text,
                        registry,
                    ) {
                        mismatches.lock().unwrap().push(mismatch);
                    }
                }
            });
        }
    });
    let mismatches = mismatches.into_inner().unwrap();
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n\n"));
}

/// One row natively, compared per `mode`: the mismatch, if any.
#[allow(clippy::too_many_arguments)]
fn replay(
    name: &str,
    row: &serde_json::Value,
    mode: Mode,
    ws: &Path,
    ws_text: &str,
    scratch: &Path,
    scratch_text: &str,
    registry: &str,
) -> Option<String> {
    let argv = strings(&row["argv"]);
    let command = argv[0].as_str();
    let cache = scratch.join("cases").join(name);
    let bep = scratch.join("bep").join(format!("{name}.json"));
    fs::create_dir_all(bep.parent().unwrap()).unwrap();
    let mut args: Vec<String> = vec![
        "--ignore_all_rc_files".to_owned(),
        format!("--cache-dir={}", cache.display()),
        command.to_owned(),
        "--experimental-builtin-modules".to_owned(),
        registry.to_owned(),
        "--curses=no".to_owned(),
    ];
    // The build event file of a row captured with one (native `cquery` and
    // `query` write none).
    if !row["bep"].is_null() && command != "cquery" && command != "query" {
        args.push(format!("--build_event_json_file={}", bep.display()));
    }
    args.extend(argv[1..].iter().cloned());
    let output = Command::new(TIMEOUT)
        .args(["--kill-after=5s", "300s", env!("CARGO_BIN_EXE_bazel-rs")])
        .args(&args)
        .current_dir(ws)
        .env("PATH", "/usr/bin:/bin")
        // Genuine's console: the plain progress lines on, no native result
        // lines.
        .env_remove("BAZEL_RS_PROGRESS")
        .env_remove("BAZEL_RS_RESULT_LINES")
        .env_remove("CI")
        .seeded_archives()
        .output()
        .unwrap();
    assert_ne!(output.status.code(), Some(124), "{name}: CLI timed out");
    // The two labels of a fail-fast race exchanged (Mode::Swapped).
    let swap = |text: String| -> String {
        match mode {
            Mode::Swapped(first, second) => text
                .replace(first, "\u{0}")
                .replace(second, first)
                .replace('\u{0}', second),
            _ => text,
        }
    };
    let raw_stderr = swap(String::from_utf8_lossy(&output.stderr).into_owned());
    let stdout = console(
        &swap(String::from_utf8_lossy(&output.stdout).into_owned()),
        ws_text,
        scratch_text,
    );
    let stderr = console(&raw_stderr, ws_text, scratch_text);
    let code = i64::from(output.status.code().unwrap_or(-1));
    let expected_code = row["exit_code"].as_i64().unwrap();
    let expected_stdout = receipt_console(&row["stdout"]);
    let expected_stderr = receipt_console(&row["stderr"]);
    let mut problems = Vec::new();
    if code != expected_code {
        problems.push(format!("exit {code}, genuine {expected_code}"));
    }
    if stdout != expected_stdout && mode != Mode::StderrWithoutProcesses {
        problems.push(format!("stdout {stdout:#?}\ngenuine {expected_stdout:#?}"));
    }
    // Never native's fatal report (its notes aside).
    if let Some(fatal) = raw_stderr.lines().find(|line| {
        line.starts_with("bazel-rs: ")
            && !line.starts_with("bazel-rs: memory limit defaulted")
            && !line.starts_with("bazel-rs: peak RSS")
    }) {
        problems.push(format!("fatal report: {fatal}"));
    }
    let sorted = |lines: Vec<String>| -> Vec<String> {
        let mut lines = lines;
        lines.sort();
        lines
    };
    let (native, genuine) = match mode {
        Mode::Full | Mode::Console | Mode::Swapped(..) => (stderr.clone(), expected_stderr.clone()),
        Mode::From(prefix) | Mode::FromWithEvents(prefix) => {
            (from(&stderr, prefix), from(&expected_stderr, prefix))
        }
        Mode::FromUnordered(prefix) => (
            sorted(from(&stderr, prefix)),
            sorted(from(&expected_stderr, prefix)),
        ),
        Mode::WithoutProcesses
        | Mode::WithoutProcessesWithEvents
        | Mode::StderrWithoutProcesses => {
            let without = |lines: &[String]| -> Vec<String> {
                lines
                    .iter()
                    .filter(|line| !(line.starts_with("INFO: ") && line.contains(" process")))
                    .cloned()
                    .collect()
            };
            (without(&stderr), without(&expected_stderr))
        }
        Mode::Without(text) | Mode::ConsoleWithout(text) => {
            let without = |lines: &[String]| -> Vec<String> {
                lines
                    .iter()
                    .filter(|line| !line.contains(text))
                    .cloned()
                    .collect()
            };
            (without(&stderr), without(&expected_stderr))
        }
        Mode::Unordered => (sorted(stderr.clone()), sorted(expected_stderr.clone())),
        Mode::ExitOnly | Mode::Unsupported => (Vec::new(), Vec::new()),
    };
    if native != genuine
        || (matches!(
            mode,
            Mode::From(_) | Mode::FromUnordered(_) | Mode::FromWithEvents(_)
        ) && native.is_empty())
    {
        problems.push(format!("stderr {native:#?}\ngenuine {genuine:#?}"));
    }
    // A receipt that records the stream's end records its root causes too
    // (B117).
    let root_causes = row["bep_order"].is_array();
    if let Some(expected) = receipt_events(&row["bep"], root_causes) {
        // (The pattern's expansion keeps the command line's order.)
        let text = fs::read_to_string(&bep)
            .unwrap_or_default()
            .lines()
            .map(|line| {
                if line.contains("{\"pattern\":") {
                    format!("{line}\n")
                } else {
                    swap(format!("{line}\n"))
                }
            })
            .collect::<String>()
            .replace(ws_text, "<WS>")
            .replace(scratch_text, "<S>");
        let extended = row["bep"].as_array().is_some_and(|events| {
            events
                .iter()
                .any(|event| event.get("completed").is_some() && event.get("children").is_some())
        });
        let mut events = bep_events(&text, extended, root_causes);
        let mut expected = expected;
        // A rule error's root cause: its description is the error's own
        // text, a Starlark traceback (declared, Mode::FromWithEvents).
        if matches!(mode, Mode::FromWithEvents(_)) {
            for list in [&mut events, &mut expected] {
                for event in list.iter_mut() {
                    *event = without_rule_error_description(event);
                }
                list.sort();
            }
        }
        // Which of two failures is the build's own (BuildFinished's detail)
        // is genuine's race too (Mode::Unordered).
        if matches!(mode, Mode::Unordered | Mode::FromUnordered(_)) {
            for list in [&mut events, &mut expected] {
                for event in list.iter_mut() {
                    let mut value: serde_json::Value = serde_json::from_str(event).unwrap();
                    if value.get("finished").is_some() {
                        value["failureDetail"] = serde_json::Value::Null;
                        *event = value.to_string();
                    }
                }
                list.sort();
            }
        }
        // The modes comparing the build events in full.
        let with_events = matches!(
            mode,
            Mode::Full
                | Mode::WithoutProcessesWithEvents
                | Mode::Without(_)
                | Mode::Unordered
                | Mode::FromUnordered(_)
                | Mode::FromWithEvents(_)
                | Mode::Swapped(..)
        );
        // How the stream ends, where the receipt records it.
        if let Some(order) = row["bep_order"].as_array()
            && with_events
        {
            let expected = bep_order(strings(&serde_json::json!(order)));
            let native = native_bep_order(&text);
            if native != expected {
                problems.push(format!(
                    "build event order {native:#?}\ngenuine {expected:#?}"
                ));
            }
        }
        // The execution's events in order, where the receipt records it.
        if let Some(order) = row["exec_order"].as_array()
            && with_events
        {
            let expected = exec_order(strings(&serde_json::json!(order)));
            let native = native_exec_order(&text);
            if native != expected {
                problems.push(format!(
                    "execution order {native:#?}\ngenuine {expected:#?}"
                ));
            }
        }
        // Each failed target's root causes, where the receipt records them.
        if let Some(expected) = row["children"].as_object()
            && !matches!(mode, Mode::ExitOnly | Mode::StderrWithoutProcesses)
        {
            let native = native_bep_children(&text);
            if native != *expected {
                problems.push(format!(
                    "root causes {:#}\ngenuine {:#}",
                    serde_json::Value::Object(native),
                    serde_json::Value::Object(expected.clone())
                ));
            }
        }
        if with_events {
            if events != expected {
                problems.push(format!("build events {events:#?}\ngenuine {expected:#?}"));
            }
        } else if !matches!(mode, Mode::ExitOnly | Mode::StderrWithoutProcesses) {
            let finished = |events: &[String]| -> Vec<String> {
                events
                    .iter()
                    .filter(|event| {
                        event.starts_with("{\"failureDetail\"") || event.contains("\"finished\"")
                    })
                    .map(|event| {
                        let value: serde_json::Value = serde_json::from_str(event).unwrap();
                        value["finished"].to_string()
                    })
                    .collect()
            };
            if finished(&events) != finished(&expected) {
                problems.push(format!(
                    "BuildFinished {:?}, genuine {:?}",
                    finished(&events),
                    finished(&expected)
                ));
            }
        }
    }
    if problems.is_empty() {
        return None;
    }
    Some(format!(
        "{name} {argv:?} ({mode:?}):\n{}\nfull stderr:\n{raw_stderr}",
        problems.join("\n")
    ))
}
