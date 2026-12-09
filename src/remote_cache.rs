//! Bazel 9.3's HTTP and gRPC remote caches (N41, docs/REMOTE_CACHE.md).
//!
//! Pinned source (`src/main/java/com/google/devtools/build/lib/remote/`):
//! `RemoteModule.java:429-640, 1458-1490` (setup and the http:// credential
//! check), `CombinedCacheClientFactory.java:77-150`, `http/HttpCacheClient.java`
//! and `http/Http{Download,Upload}Handler.java`/`AbstractHttpHandler.java`
//! (the `/ac/` and `/cas/` protocol), `RemoteSpawnCache.java:85-305` (lookup,
//! fallback and store), `RemoteExecutionService.java:269-591` (the action key)
//! and `UploadManifest.java` (the uploaded blobs and ActionResult).
//!
//! The action key is computed exactly as Bazel computes it
//! (crate::reapi), so a native build and genuine Bazel share entries when
//! their spawns agree (same argv, environment, inputs and output paths).
//! The gRPC protocol is crate::remote_grpc; remote execution
//! (`--remote_executor`) is crate::remote_execution over the same endpoint
//! type (docs/REMOTE_EXECUTION.md).

use crate::credentials::{Credentials, HelperError};
pub use crate::grpc_channel::TlsOptions;
use crate::reapi::{self, Digest};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The modelled `RemoteOptions` (remote/options/RemoteOptions.java).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteOptions {
    /// `--remote_cache` (old name `--remote_http_cache`).
    pub cache: String,
    /// `--remote_executor`.
    pub executor: String,
    pub accept_cached: bool,
    pub upload_local_results: bool,
    /// Not part of HTTP cache requests (HttpCacheClient ignores it).
    pub instance_name: String,
    pub timeout: Duration,
    pub headers: Vec<(String, String)>,
    pub cache_headers: Vec<(String, String)>,
    /// `--remote_retries` (gRPC and HTTP).
    pub retries: i32,
    pub retry_max_delay: Duration,
    pub max_connections: i32,
    pub max_concurrency_per_connection: i32,
    /// `--remote_download_outputs` (Build without the Bytes,
    /// crate::remote_outputs).
    pub download_outputs: DownloadOutputs,
    /// `--remote_download_regex` (old `--experimental_remote_download_regex`).
    pub download_regex: Vec<String>,
    /// `--experimental_remote_cache_ttl` (default 3h).
    pub cache_ttl: Duration,
    /// `--experimental_remote_cache_eviction_retries` (default 5).
    pub eviction_retries: i32,
    /// `--disk_cache` as given (RemoteOptions.java:400-406; empty: none),
    /// resolved against the working directory (crate::remote_cache::DiskCache).
    pub disk_cache: String,
    /// `--tls_certificate`, `--tls_client_certificate`, `--tls_client_key`,
    /// `--tls_authority_override` (AuthAndTLSOptions).
    pub tls: TlsOptions,
    /// `--remote_exec_header` (RemoteOptions.java:205-217).
    pub exec_headers: Vec<(String, String)>,
    /// `--remote_default_exec_properties` (RemoteOptions.java:600-610).
    pub default_exec_properties: Vec<(String, String)>,
    /// `--remote_local_fallback` (RemoteOptions.java:306-313).
    pub local_fallback: bool,
    /// `--remote_print_execution_messages` (default `failure`).
    pub print_execution_messages: PrintExecutionMessages,
    /// `--remote_cache_compression` (gRPC zstd ByteStream).
    pub cache_compression: bool,
    /// `--experimental_remote_cache_compression_threshold` (default 100).
    pub cache_compression_threshold: i32,
}

/// RemoteOptions.ExecutionMessagePrintMode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrintExecutionMessages {
    Failure,
    Success,
    All,
}

impl PrintExecutionMessages {
    pub fn should_print(self, success: bool) -> bool {
        match self {
            PrintExecutionMessages::Failure => !success,
            PrintExecutionMessages::Success => success,
            PrintExecutionMessages::All => true,
        }
    }
}

/// RemoteOutputsMode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DownloadOutputs {
    All,
    Minimal,
    Toplevel,
}

impl Default for RemoteOptions {
    fn default() -> Self {
        Self {
            cache: String::new(),
            executor: String::new(),
            accept_cached: true,
            upload_local_results: true,
            instance_name: String::new(),
            // defaultValue = "60s" (RemoteOptions.java:234-236).
            timeout: Duration::from_secs(60),
            headers: Vec::new(),
            cache_headers: Vec::new(),
            retries: 5,
            retry_max_delay: Duration::from_secs(5),
            max_connections: 100,
            max_concurrency_per_connection: 100,
            download_outputs: DownloadOutputs::Toplevel,
            tls: TlsOptions::default(),
            exec_headers: Vec::new(),
            default_exec_properties: Vec::new(),
            local_fallback: false,
            print_execution_messages: PrintExecutionMessages::Failure,
            cache_compression: false,
            cache_compression_threshold: 100,
            download_regex: Vec::new(),
            cache_ttl: Duration::from_secs(3 * 3600),
            eviction_retries: 5,
            disk_cache: String::new(),
        }
    }
}

/// CommonRemoteOptions.RemoteDurationConverter (:61-77): unitless values
/// are seconds.
fn remote_duration(option: &str, value: &str) -> Result<Duration, String> {
    let input = if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        format!("{value}s")
    } else {
        value.to_owned()
    };
    crate::credentials::parse_duration(&input)
        .map_err(|error| format!("While parsing option --{option}={value}: {error}"))
}

/// Converters.IntegerConverter.
fn integer(option: &str, value: &str) -> Result<i32, String> {
    value
        .parse::<i32>()
        .map_err(|_| format!("While parsing option --{option}={value}: '{value}' is not an int"))
}

fn value_option<'a>(
    arg: &'a str,
    next: Option<&'a str>,
    names: &[&str],
) -> Option<Result<(&'a str, bool), String>> {
    let body = arg.strip_prefix("--")?;
    for name in names {
        if body == *name {
            return Some(
                next.map(|value| (value, true))
                    .ok_or_else(|| format!("Expected value after --{name}")),
            );
        }
        if let Some(value) = body.strip_prefix(name).and_then(|v| v.strip_prefix('=')) {
            return Some(Ok((value, false)));
        }
    }
    None
}

/// Converters.AssignmentConverter (common/options/Converters.java:483-501).
fn assignment(option: &str, input: &str) -> Result<(String, String), String> {
    match input.find('=') {
        Some(position) if position > 0 => Ok((
            input[..position].to_owned(),
            input[position + 1..].to_owned(),
        )),
        _ => Err(format!(
            "While parsing option --{option}={input}: Variable definitions must be in the form of a 'name=value' assignment"
        )),
    }
}

impl RemoteOptions {
    /// One modelled option; `None` if `arg` is not one of them. The result
    /// says whether the separate value `next` was consumed.
    pub fn parse(&mut self, arg: &str, next: Option<&str>) -> Option<Result<bool, String>> {
        for (name, target) in [
            ("remote_accept_cached", &mut self.accept_cached),
            (
                "remote_upload_local_results",
                &mut self.upload_local_results,
            ),
            ("remote_local_fallback", &mut self.local_fallback),
        ] {
            if let Some(value) = crate::configuration::boolean_option(arg, name) {
                return Some(value.map(|value| {
                    *target = value;
                    false
                }));
            }
        }
        if let Some(found) = value_option(arg, next, &["remote_cache", "remote_http_cache"]) {
            return Some(found.map(|(value, used)| {
                self.cache = value.to_owned();
                used
            }));
        }
        if let Some(found) = value_option(arg, next, &["disk_cache"]) {
            return Some(found.map(|(value, used)| {
                self.disk_cache = value.to_owned();
                used
            }));
        }
        if let Some(found) = value_option(arg, next, &["remote_executor"]) {
            return Some(found.map(|(value, used)| {
                self.executor = value.to_owned();
                used
            }));
        }
        if let Some(found) = value_option(arg, next, &["remote_instance_name"]) {
            return Some(found.map(|(value, used)| {
                self.instance_name = value.to_owned();
                used
            }));
        }
        if let Some(found) = value_option(arg, next, &["remote_timeout"]) {
            return Some(found.and_then(|(value, used)| {
                self.timeout = remote_duration("remote_timeout", value)?;
                Ok(used)
            }));
        }
        if let Some(found) = value_option(
            arg,
            next,
            &[
                "remote_download_regex",
                "experimental_remote_download_regex",
            ],
        ) {
            return Some(found.and_then(|(value, used)| {
                crate::remote_outputs::pattern("remote_download_regex", value)?;
                self.download_regex.push(value.to_owned());
                Ok(used)
            }));
        }
        if let Some(found) = value_option(arg, next, &["experimental_remote_cache_ttl"]) {
            return Some(found.and_then(|(value, used)| {
                self.cache_ttl = remote_duration("experimental_remote_cache_ttl", value)?;
                Ok(used)
            }));
        }
        if let Some(found) = value_option(arg, next, &["remote_retry_max_delay"]) {
            return Some(found.and_then(|(value, used)| {
                self.retry_max_delay = remote_duration("remote_retry_max_delay", value)?;
                Ok(used)
            }));
        }
        for (names, target) in [
            (
                &["remote_retries", "experimental_remote_retry_max_attempts"][..],
                &mut self.retries,
            ),
            (&["remote_max_connections"][..], &mut self.max_connections),
            (
                &["experimental_remote_cache_eviction_retries"][..],
                &mut self.eviction_retries,
            ),
            (
                &["experimental_remote_cache_compression_threshold"][..],
                &mut self.cache_compression_threshold,
            ),
            (
                &["remote_max_concurrency_per_connection"][..],
                &mut self.max_concurrency_per_connection,
            ),
        ] {
            if let Some(found) = value_option(arg, next, names) {
                return Some(found.and_then(|(value, used)| {
                    *target = integer(names[0], value)?;
                    Ok(used)
                }));
            }
        }
        if let Some(found) = value_option(
            arg,
            next,
            &[
                "remote_download_outputs",
                "experimental_remote_download_outputs",
            ],
        ) {
            return Some(found.and_then(|(value, used)| {
                self.download_outputs = match value.to_ascii_lowercase().as_str() {
                    "all" => DownloadOutputs::All,
                    "minimal" => DownloadOutputs::Minimal,
                    "toplevel" => DownloadOutputs::Toplevel,
                    _ => {
                        return Err(format!(
                            "While parsing option --remote_download_outputs={value}: Not a valid download remote outputs: '{value}' (should be all, minimal or toplevel)"
                        ));
                    }
                };
                Ok(used)
            }));
        }
        // Expansion options (RemoteOptions.java:542-578).
        for (names, mode) in [
            (
                [
                    "remote_download_minimal",
                    "experimental_remote_download_minimal",
                ],
                DownloadOutputs::Minimal,
            ),
            (
                [
                    "remote_download_toplevel",
                    "experimental_remote_download_toplevel",
                ],
                DownloadOutputs::Toplevel,
            ),
            (
                ["remote_download_all", "remote_download_all"],
                DownloadOutputs::All,
            ),
        ] {
            if let Some(name) = arg.strip_prefix("--")
                && names.contains(&name)
            {
                self.download_outputs = mode;
                return Some(Ok(false));
            }
        }
        for name in [
            "remote_cache_compression",
            "experimental_remote_cache_compression",
        ] {
            if let Some(value) = crate::configuration::boolean_option(arg, name) {
                return Some(value.map(|value| {
                    self.cache_compression = value;
                    false
                }));
            }
        }
        for (name, target) in [
            ("tls_certificate", &mut self.tls.certificate),
            ("tls_client_certificate", &mut self.tls.client_certificate),
            ("tls_client_key", &mut self.tls.client_key),
        ] {
            if let Some(found) = value_option(arg, next, &[name]) {
                return Some(found.map(|(value, used)| {
                    *target = (!value.is_empty()).then(|| PathBuf::from(value));
                    used
                }));
            }
        }
        if let Some(found) = value_option(arg, next, &["tls_authority_override"]) {
            return Some(found.map(|(value, used)| {
                self.tls.authority_override = (!value.is_empty()).then(|| value.to_owned());
                used
            }));
        }
        if let Some(found) = value_option(arg, next, &["remote_print_execution_messages"]) {
            return Some(found.and_then(|(value, used)| {
                self.print_execution_messages = match value.to_ascii_lowercase().as_str() {
                    "failure" => PrintExecutionMessages::Failure,
                    "success" => PrintExecutionMessages::Success,
                    "all" => PrintExecutionMessages::All,
                    _ => {
                        return Err(format!(
                            "While parsing option --remote_print_execution_messages={value}: Not a valid execution message print mode: '{value}' (should be failure, success or all)"
                        ));
                    }
                };
                Ok(used)
            }));
        }
        // `--remote_local_fallback_strategy` (deprecated, default `local`):
        // the standalone strategy is the only local fallback modelled.
        if let Some(found) = value_option(arg, next, &["remote_local_fallback_strategy"]) {
            return Some(found.and_then(|(value, used)| {
                if matches!(value, "local" | "standalone") {
                    Ok(used)
                } else {
                    Err(format!(
                        "unsupported option --remote_local_fallback_strategy={value}: only the default local fallback strategy (local/standalone) is modelled by the native profile"
                    ))
                }
            }));
        }
        // Priorities are server-dependent ExecuteRequest fields with a
        // capability range check; only the default 0 is modelled.
        for name in ["remote_execution_priority", "remote_result_cache_priority"] {
            if let Some(found) = value_option(arg, next, &[name]) {
                return Some(found.and_then(|(value, used)| {
                    if integer(name, value)? == 0 {
                        Ok(used)
                    } else {
                        Err(format!(
                            "unsupported option --{name}={value}: only the default priority 0 is modelled by the native profile"
                        ))
                    }
                }));
            }
        }
        for (name, list) in [
            ("remote_header", &mut self.headers),
            ("remote_cache_header", &mut self.cache_headers),
            ("remote_exec_header", &mut self.exec_headers),
            (
                "remote_default_exec_properties",
                &mut self.default_exec_properties,
            ),
        ] {
            if let Some(found) = value_option(arg, next, &[name]) {
                return Some(found.and_then(|(value, used)| {
                    list.push(assignment(name, value)?);
                    Ok(used)
                }));
            }
        }
        None
    }
}

/// The cache base URI as HttpCacheClient stores it: an absent port becomes
/// the scheme's default (HttpCacheClient.java:240-253), so credentials are
/// requested for `https://host:443`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CacheUri {
    pub scheme: String,
    pub user_info: Option<String>,
    pub host: String,
    pub port: u16,
    pub path: String,
}

impl CacheUri {
    /// java.net.URI.create for the `http(s)://[userinfo@]host[:port][/path][?q][#f]` subset.
    pub fn parse(text: &str) -> Result<Self, String> {
        let invalid = |detail: &str| format!("invalid --remote_cache URI '{text}': {detail}");
        let (scheme, rest) = text.split_once("://").ok_or_else(|| invalid("no scheme"))?;
        let scheme = scheme.to_ascii_lowercase();
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let (authority, tail) = rest.split_at(end);
        let path = tail.split(['?', '#']).next().unwrap_or("").to_owned();
        let (user_info, host_port) = match authority.rsplit_once('@') {
            Some((user, host)) => (Some(user.to_owned()), host),
            None => (None, authority),
        };
        let (host, port) = if host_port.starts_with('[') {
            let close = host_port
                .find(']')
                .ok_or_else(|| invalid("unterminated IPv6 host"))?;
            (&host_port[..=close], &host_port[close + 1..])
        } else {
            match host_port.find(':') {
                Some(colon) => (&host_port[..colon], &host_port[colon..]),
                None => (host_port, ""),
            }
        };
        if host.is_empty() {
            return Err(invalid("no host"));
        }
        let port = match port.strip_prefix(':') {
            None if port.is_empty() => {
                if scheme == "https" {
                    443
                } else {
                    80
                }
            }
            Some(digits) if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) => {
                digits.parse().map_err(|_| invalid("port out of range"))?
            }
            _ => return Err(invalid("malformed port")),
        };
        Ok(Self {
            scheme,
            user_info,
            host: host.to_owned(),
            port,
            path,
        })
    }

    /// The URI string credentials are requested for (`URI.toString`).
    pub fn credential_uri(&self, original: &str) -> String {
        let query_fragment = original
            .find(['?', '#'])
            .filter(|index| *index > original.find("://").map_or(0, |i| i + 3))
            .map(|index| &original[index..])
            .unwrap_or("");
        let user = self
            .user_info
            .as_ref()
            .map(|user| format!("{user}@"))
            .unwrap_or_default();
        let scheme = original.split_once("://").map_or("", |(scheme, _)| scheme);
        format!(
            "{scheme}://{user}{}:{}{}{query_fragment}",
            self.host, self.port, self.path
        )
    }

    /// AbstractHttpHandler.constructPath (:95-104).
    fn request_path(&self, cas: bool, hash: &str) -> String {
        let mut path = self.path.clone();
        if !path.ends_with('/') {
            path.push('/');
        }
        path.push_str(if cas { "cas/" } else { "ac/" });
        path.push_str(hash);
        path
    }
}

/// A remote cache failure. Credential helper failures fail the action
/// (RemoteSpawnCache.java:185-190); others are `Remote Cache:` warnings and
/// the action runs locally.
#[derive(Debug)]
pub enum CacheError {
    Credentials(HelperError),
    /// The gRPC capability check failed: every action using the cache
    /// fails with this message (RemoteSpawnCache.java:189-197 without
    /// `--remote_local_fallback`).
    Capabilities(String),
    Other(String),
}

impl std::fmt::Display for CacheError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CacheError::Credentials(error) => write!(f, "{error}"),
            CacheError::Capabilities(error) | CacheError::Other(error) => f.write_str(error),
        }
    }
}

/// The HTTP protocol (HttpCacheClient).
struct HttpCache {
    uri: CacheUri,
    credential_uri: String,
    client: reqwest::blocking::Client,
    /// The same client without idle connections (retries), built on the
    /// first retry from `options`.
    fresh_client: OnceLock<Option<reqwest::blocking::Client>>,
    options: Box<RemoteOptions>,
    headers: Vec<(String, String)>,
    /// `--remote_retries` and `--remote_retry_max_delay` (RemoteRetrier
    /// with RemoteModule.HTTP_RESULT_CLASSIFIER).
    retries: u32,
    retry_max_delay: Duration,
    /// `--remote_max_connections` (HttpCacheClient's FixedChannelPool):
    /// at most this many requests at once (0: unlimited).
    connections: ConnectionLimit,
    /// Some answer came from the cache in this process: the cache exists,
    /// so a connection it refuses later is a momentary overload (retried),
    /// not a cache that is down.
    answered: AtomicBool,
}

/// How long an idle pooled connection is kept: below common server
/// keep-alive timeouts, so a reused connection is rarely one the server
/// is closing.
const HTTP_POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// A counting semaphore over the cache's concurrent requests.
struct ConnectionLimit {
    max: usize,
    used: Mutex<usize>,
    freed: std::sync::Condvar,
}

struct ConnectionPermit<'a>(&'a ConnectionLimit);

impl ConnectionLimit {
    fn new(max: usize) -> Self {
        Self {
            max,
            used: Mutex::new(0),
            freed: std::sync::Condvar::new(),
        }
    }

    fn acquire(&self) -> Option<ConnectionPermit<'_>> {
        if self.max == 0 {
            return None;
        }
        let mut used = self.used.lock().unwrap_or_else(|e| e.into_inner());
        while *used >= self.max {
            used = self.freed.wait(used).unwrap_or_else(|e| e.into_inner());
        }
        *used += 1;
        Some(ConnectionPermit(self))
    }
}

impl Drop for ConnectionPermit<'_> {
    fn drop(&mut self) {
        let mut used = self.0.used.lock().unwrap_or_else(|e| e.into_inner());
        *used -= 1;
        self.0.freed.notify_one();
    }
}

/// One HTTP attempt's failure and whether HTTP_RESULT_CLASSIFIER calls it
/// transient (retried with backoff).
struct HttpFailure {
    error: CacheError,
    transient: bool,
}

impl HttpFailure {
    fn permanent(error: CacheError) -> Self {
        Self {
            error,
            transient: false,
        }
    }
}

enum Backend {
    Http(Box<HttpCache>),
    Grpc(Arc<crate::remote_grpc::GrpcCache>),
    /// Only a `--disk_cache`.
    None,
}

/// Bazel's disk cache (`--disk_cache`, remote/disk/DiskCacheClient.java):
/// `<root>/ac/<first two hex digits>/<hash>` holds ActionResult protos,
/// `<root>/cas/<..>/<hash>` blobs, written through `<root>/tmp/<random>`
/// renamed into place; a read or a CAS write of an existing blob refreshes
/// the entry's mtime (the garbage collector's LRU order). The layout of the
/// default SHA-256 digest function, so genuine Bazel and bazel-rs share one
/// directory.
pub struct DiskCache {
    root: PathBuf,
}

impl DiskCache {
    /// DiskCacheClient's constructor: the root and `tmp/` exist.
    pub fn new(root: PathBuf) -> Result<Self, String> {
        std::fs::create_dir_all(root.join("tmp"))
            .map_err(|error| format!("{}: {error}", root.display()))?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// DiskCacheClient.toPath.
    fn path(&self, cas: bool, hash: &str) -> PathBuf {
        self.root
            .join(if cas { "cas" } else { "ac" })
            .join(hash.get(..2).unwrap_or(hash))
            .join(hash)
    }

    /// DiskCacheClient.refresh: touch an existing entry.
    fn refresh(path: &Path) -> bool {
        std::fs::File::options()
            .write(true)
            .open(path)
            .and_then(|file| file.set_modified(SystemTime::now()))
            .is_ok()
    }

    /// An entry's bytes (refreshed), `None` when absent.
    fn get(&self, cas: bool, hash: &str) -> Result<Option<Vec<u8>>, CacheError> {
        let path = self.path(cas, hash);
        if !Self::refresh(&path) {
            return Ok(None);
        }
        match std::fs::read(&path) {
            Ok(bytes) => Ok(Some(bytes)),
            // Deleted by a concurrent collection: a miss.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(CacheError::Other(format!(
                "Disk cache: {}: {error}",
                path.display()
            ))),
        }
    }

    /// Whether the CAS holds `digest` (refreshing it; the empty blob always).
    fn contains(&self, digest: &Digest) -> bool {
        digest.size == 0 || Self::refresh(&self.path(true, &digest.hash))
    }

    /// DiskCacheClient.save: a CAS entry that exists is only refreshed;
    /// otherwise a temporary file under `tmp/`, synced, renamed into place.
    fn put(&self, cas: bool, hash: &str, bytes: &[u8]) -> Result<(), CacheError> {
        let path = self.path(cas, hash);
        if cas && Self::refresh(&path) {
            return Ok(());
        }
        let store = || -> std::io::Result<()> {
            let mut temp = tempfile::Builder::new()
                .prefix("")
                .tempfile_in(self.root.join("tmp"))?;
            std::io::Write::write_all(temp.as_file_mut(), bytes)?;
            // Synced before the rename, like DiskCacheClient.saveFile: action
            // cache entries are not verified on read (review).
            temp.as_file().sync_all()?;
            // An entry stays readable by every user of a shared cache.
            std::fs::set_permissions(
                temp.path(),
                std::os::unix::fs::PermissionsExt::from_mode(0o644),
            )?;
            std::fs::create_dir_all(path.parent().expect("entry parent"))?;
            temp.persist(&path).map_err(|error| error.error)?;
            Ok(())
        };
        store()
            .map_err(|error| CacheError::Other(format!("Disk cache: {}: {error}", path.display())))
    }

    /// DiskCacheClient.refreshActionResult (without the integrity check:
    /// `--rewind_lost_inputs` is on by default, and a lost blob is a miss
    /// when it is downloaded): the referenced blobs' mtimes.
    fn refresh_result(&self, result: &reapi::ActionResult) {
        for file in &result.output_files {
            self.contains(&file.digest);
        }
        for digest in result.stdout_digest.iter().chain(&result.stderr_digest) {
            self.contains(digest);
        }
        for directory in &result.output_directories {
            self.contains(&directory.tree_digest);
        }
    }
}

/// Where a cache read may go (RemoteExecutionService.getReadCachePolicy /
/// getWriteCachePolicy, CachePolicy): the remote cache and the disk cache.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CachePolicy {
    pub remote: bool,
    pub disk: bool,
}

impl CachePolicy {
    pub fn any(self) -> bool {
        self.remote || self.disk
    }

    /// The remote cache only (remote execution's own lookups).
    pub const REMOTE: Self = Self {
        remote: true,
        disk: false,
    };
}

/// Which cache served an action result (`cacheName`: the runner is
/// `disk cache hit` or `remote cache hit`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheSource {
    Disk,
    Remote,
}

impl CacheSource {
    /// The SpawnResult runner name of a hit from this cache.
    pub fn runner(self) -> &'static str {
        match self {
            Self::Disk => "disk cache hit",
            Self::Remote => "remote cache hit",
        }
    }
}

impl From<crate::grpc_channel::Status> for CacheError {
    fn from(status: crate::grpc_channel::Status) -> Self {
        CacheError::Other(status.to_string())
    }
}

/// The configured remote cache (and remote executor) of this invocation.
pub struct RemoteCache {
    backend: Backend,
    /// `--disk_cache` (consulted before the remote cache).
    disk: Option<DiskCache>,
    /// The `--remote_executor` endpoint (the cache's own when both options
    /// name one target).
    executor: Option<Arc<crate::remote_grpc::GrpcCache>>,
    pub accept_cached: bool,
    pub upload_local_results: bool,
    /// `--remote_local_fallback`.
    pub local_fallback: bool,
    /// `--remote_default_exec_properties` in flag order.
    pub default_exec_properties: Vec<(String, String)>,
    pub print_execution_messages: PrintExecutionMessages,
    uploaded: Mutex<HashSet<Digest>>,
    /// Blobs known to be in the CAS (RemoteExecutionCache's findMissingCache:
    /// reported present or uploaded in this invocation): not asked again.
    present: Mutex<HashSet<Digest>>,
    /// In-flight uploads: concurrent uploads of one blob run once
    /// (CombinedCache/RemoteCacheClient upload deduplication).
    uploading: Mutex<HashMap<Digest, Arc<Mutex<()>>>>,
    /// In-flight downloads: concurrent fetches of one blob run once.
    downloading: Mutex<HashMap<Digest, Arc<Mutex<()>>>>,
    hits: AtomicUsize,
    /// Spawns executed remotely (ExecuteResponse without `cached_result`).
    executions: AtomicUsize,
}

impl std::fmt::Debug for RemoteCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.backend {
            Backend::Http(http) => f
                .debug_struct("RemoteCache")
                .field("uri", &http.credential_uri)
                .finish(),
            Backend::Grpc(grpc) => f.debug_struct("RemoteCache").field("grpc", grpc).finish(),
            Backend::None => f
                .debug_struct("RemoteCache")
                .field("disk", &self.disk.as_ref().map(DiskCache::root))
                .finish(),
        }
    }
}

/// A setup failure: the error lines Bazel prints, then its exit message.
#[derive(Debug, PartialEq, Eq)]
pub struct SetupError {
    pub errors: Vec<String>,
    pub exit: String,
}

fn netrc_file() -> Option<PathBuf> {
    // GoogleAuthUtils.newCredentialsFromNetrc (:393-414).
    let path = match std::env::var_os("NETRC") {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(std::env::var_os("HOME")?).join(".netrc"),
    };
    path.exists().then_some(path)
}

/// The `--disk_cache` directory (CombinedCacheClientFactory.createDiskCache:
/// relative to the working directory; PathFragmentConverter's `~/`).
pub fn disk_cache_path(value: &str, working_directory: &Path) -> Option<PathBuf> {
    if value.is_empty() {
        return None;
    }
    let path = match value.strip_prefix("~/") {
        Some(rest) => match std::env::var_os("HOME") {
            Some(home) => Path::new(&home).join(rest),
            None => PathBuf::from(value),
        },
        None => PathBuf::from(value),
    };
    let path = if path.is_absolute() {
        path
    } else {
        working_directory.join(path)
    };
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    Some(normalized)
}

/// RemoteModule.setup for the modelled subset. `Ok(None)` without any
/// cache. A `--disk_cache` alone is a cache without a remote backend; with
/// a remote cache both are used, the disk cache first (CombinedCache).
/// Prints the http:// plaintext-credentials warning like
/// RemoteModule.createCredentials (:1458-1490), which also invokes the
/// helper for the cache URI once at startup.
pub fn setup(
    options: &RemoteOptions,
    credentials: Option<&Credentials>,
) -> Result<Option<RemoteCache>, SetupError> {
    let fail = |error: String| SetupError {
        errors: Vec::new(),
        exit: error,
    };
    let disk = match std::env::current_dir()
        .ok()
        .and_then(|cwd| disk_cache_path(&options.disk_cache, &cwd))
    {
        // CombinedCacheClientFactory: an IOException is a CACHE_INIT_FAILURE.
        Some(path) => Some(DiskCache::new(path).map_err(fail)?),
        None => None,
    };
    let remote = setup_remote(options, credentials)?;
    Ok(match (remote, disk) {
        (Some(mut remote), disk) => {
            remote.disk = disk;
            Some(remote)
        }
        (None, Some(disk)) => Some(RemoteCache {
            backend: Backend::None,
            disk: Some(disk),
            executor: None,
            accept_cached: options.accept_cached,
            upload_local_results: options.upload_local_results,
            local_fallback: options.local_fallback,
            default_exec_properties: options.default_exec_properties.clone(),
            print_execution_messages: options.print_execution_messages,
            uploaded: Mutex::new(HashSet::new()),
            uploading: Mutex::new(HashMap::new()),
            downloading: Mutex::new(HashMap::new()),
            present: Mutex::new(HashSet::new()),
            hits: AtomicUsize::new(0),
            executions: AtomicUsize::new(0),
        }),
        (None, None) => None,
    })
}

fn setup_remote(
    options: &RemoteOptions,
    credentials: Option<&Credentials>,
) -> Result<Option<RemoteCache>, SetupError> {
    let fail = |error: String| SetupError {
        errors: Vec::new(),
        exit: error,
    };
    // RemoteModule.setup: an empty --remote_cache reuses --remote_executor.
    let executor_target = options.executor.as_str();
    let cache_target = if options.cache.is_empty() {
        executor_target
    } else {
        options.cache.as_str()
    };
    if cache_target.is_empty() {
        return Ok(None);
    }
    let lower = cache_target.to_ascii_lowercase();
    let http = lower.starts_with("http://") || lower.starts_with("https://");
    if http && !executor_target.is_empty() {
        return Err(fail(
            "Cannot combine gRPC based remote execution with HTTP-based caching".into(),
        ));
    }
    // Like Bazel, local results are uploaded unless
    // --noremote_upload_local_results (docs/REMOTE_CACHE.md).
    let upload_local_results = options.upload_local_results;
    if !http {
        // GrpcCacheClient.isRemoteCacheOptions: anything else is gRPC.
        let endpoint = |target: &str,
                        option: &str,
                        headers: Vec<(String, String)>,
                        requirement: crate::remote_grpc::Requirement|
         -> Result<Arc<crate::remote_grpc::GrpcCache>, SetupError> {
            let grpc = crate::remote_grpc::GrpcCache::new(
                target,
                crate::remote_grpc::GrpcOptions {
                    instance_name: options.instance_name.clone(),
                    timeout: options.timeout,
                    retries: options.retries.max(0) as u32,
                    retry_max_delay: options.retry_max_delay,
                    headers,
                    limits: crate::grpc_channel::Limits {
                        max_connections: options.max_connections.max(0) as usize,
                        max_concurrency_per_connection: options
                            .max_concurrency_per_connection
                            .max(0)
                            as usize,
                        connect_timeout: options.timeout,
                    },
                    tls: options.tls.clone(),
                    upload_local_results: options.upload_local_results,
                    requirement,
                    compression: options.cache_compression,
                    compression_threshold: options.cache_compression_threshold.max(0) as u64,
                },
            )
            .map_err(|error| fail(format!("--{option}={target}: {error}")))?;
            // GoogleAuthUtils.newCredentials falls back to .netrc for gRPC
            // services too.
            let probe = grpc.credential_uri("build.bazel.remote.execution.v2.Capabilities");
            if credentials.is_none_or(|credentials| credentials.helper_for(&probe).is_none())
                && let Some(netrc) = netrc_file()
            {
                return Err(fail(format!(
                    "the remote cache {target} has no matching --credential_helper and Bazel would fall back to the .netrc file {}; .netrc credentials are not implemented by the native profile",
                    netrc.display()
                )));
            }
            Ok(Arc::new(grpc))
        };
        // newCacheHeadersInterceptor / newExecHeadersInterceptor
        // (TracingMetadataUtils.java:139-155): one endpoint for both
        // options carries the execution headers.
        let with = |extra: &[(String, String)]| -> Vec<(String, String)> {
            options.headers.iter().chain(extra).cloned().collect()
        };
        use crate::remote_grpc::Requirement;
        let (cache, executor) = if executor_target.is_empty() {
            (
                endpoint(
                    cache_target,
                    "remote_cache",
                    with(&options.cache_headers),
                    Requirement::Cache,
                )?,
                None,
            )
        } else if cache_target == executor_target {
            let shared = endpoint(
                executor_target,
                "remote_executor",
                with(&options.exec_headers),
                Requirement::ExecutionAndCache,
            )?;
            (shared.clone(), Some(shared))
        } else {
            let executor = endpoint(
                executor_target,
                "remote_executor",
                with(&options.exec_headers),
                Requirement::Execution,
            )?;
            let cache = endpoint(
                cache_target,
                "remote_cache",
                with(&options.cache_headers),
                Requirement::Cache,
            )?;
            (cache, Some(executor))
        };
        return Ok(Some(RemoteCache {
            backend: Backend::Grpc(cache),
            disk: None,
            executor,
            accept_cached: options.accept_cached,
            upload_local_results,
            local_fallback: options.local_fallback,
            default_exec_properties: options.default_exec_properties.clone(),
            print_execution_messages: options.print_execution_messages,
            uploaded: Mutex::new(HashSet::new()),
            uploading: Mutex::new(HashMap::new()),
            downloading: Mutex::new(HashMap::new()),
            present: Mutex::new(HashSet::new()),
            hits: AtomicUsize::new(0),
            executions: AtomicUsize::new(0),
        }));
    }
    let uri = CacheUri::parse(&options.cache).map_err(fail)?;
    let credential_uri = uri.credential_uri(&options.cache);
    if lower.starts_with("http://")
        && let Some(credentials) = credentials
    {
        // createCredentials: `new URI(remoteCache)`, the original string.
        match credentials.headers(&options.cache) {
            Ok(Some(headers)) if !headers.is_empty() => crate::note!(
                "WARNING: Credentials are transmitted in plaintext to {}. Please consider using an HTTPS endpoint.",
                options.cache
            ),
            Ok(_) => {}
            Err(error) => {
                return Err(SetupError {
                    errors: vec![error.0],
                    exit: "Error initializing RemoteModule".into(),
                });
            }
        }
    }
    if uri.user_info.is_none()
        && credentials.is_none_or(|credentials| credentials.helper_for(&credential_uri).is_none())
        && let Some(netrc) = netrc_file()
    {
        return Err(fail(format!(
            "the remote cache {} has no matching --credential_helper and Bazel would fall back to the .netrc file {}; .netrc credentials are not implemented by the native profile",
            options.cache,
            netrc.display()
        )));
    }
    let max_connections = options.max_connections.max(0) as usize;
    let client = http_client(options, true).map_err(fail)?;

    // CombinedCacheClientFactory.effectiveHeaders (:144-150).
    let headers = options
        .headers
        .iter()
        .chain(&options.cache_headers)
        .cloned()
        .collect();
    Ok(Some(RemoteCache {
        disk: None,
        backend: Backend::Http(Box::new(HttpCache {
            uri,
            credential_uri,
            client,
            fresh_client: OnceLock::new(),
            options: Box::new(options.clone()),
            headers,
            retries: options.retries.max(0) as u32,
            retry_max_delay: options.retry_max_delay,
            connections: ConnectionLimit::new(max_connections),
            answered: AtomicBool::new(false),
        })),
        executor: None,
        accept_cached: options.accept_cached,
        upload_local_results,
        local_fallback: options.local_fallback,
        default_exec_properties: options.default_exec_properties.clone(),
        print_execution_messages: options.print_execution_messages,
        uploaded: Mutex::new(HashSet::new()),
        uploading: Mutex::new(HashMap::new()),
        downloading: Mutex::new(HashMap::new()),
        present: Mutex::new(HashSet::new()),
        hits: AtomicUsize::new(0),
        executions: AtomicUsize::new(0),
    }))
}

/// The HTTP cache's client: pooled (idle connections kept up to
/// `--remote_max_connections`), or without idle connections, for retries:
/// a retry never reuses a pooled keep-alive connection the server may be
/// closing.
fn http_client(options: &RemoteOptions, pooled: bool) -> Result<reqwest::blocking::Client, String> {
    let fail = |error: String| error;
    let max_connections = options.max_connections.max(0) as usize;
    let mut builder = reqwest::blocking::Client::builder()
        .use_rustls_tls()
        .no_proxy()
        .http1_only()
        .referer(false)
        .redirect(reqwest::redirect::Policy::none())
        .pool_idle_timeout(HTTP_POOL_IDLE_TIMEOUT)
        .user_agent(concat!("bazel-rs/", env!("CARGO_PKG_VERSION")));
    builder = if !pooled {
        builder.pool_max_idle_per_host(0)
    } else if max_connections > 0 {
        builder.pool_max_idle_per_host(max_connections)
    } else {
        builder
    };
    if !options.timeout.is_zero() {
        builder = builder
            .timeout(options.timeout)
            .connect_timeout(options.timeout);
    }
    // AuthAndTLSOptions for an https:// cache (HttpCacheClient's SslContext).
    if let Some(path) = &options.tls.certificate {
        let pem = std::fs::read(path).map_err(|error| {
            fail(format!(
                "Failed to init TLS infrastructure using '{}' as root certificate: {error}",
                path.display()
            ))
        })?;
        let certificates = reqwest::Certificate::from_pem_bundle(&pem).map_err(|error| {
            fail(format!(
                "Failed to init TLS infrastructure using '{}' as root certificate: {error}",
                path.display()
            ))
        })?;
        builder = builder.tls_built_in_root_certs(false);
        for certificate in certificates {
            builder = builder.add_root_certificate(certificate);
        }
    }
    if let (Some(certificate), Some(key)) =
        (&options.tls.client_certificate, &options.tls.client_key)
    {
        let failed = |error: String| {
            fail(format!(
                "Failed to init TLS infrastructure using '{}' as client certificate: {error}",
                certificate.display()
            ))
        };
        let mut pem = std::fs::read(certificate).map_err(|error| failed(error.to_string()))?;
        pem.push(b'\n');
        pem.extend(std::fs::read(key).map_err(|error| failed(error.to_string()))?);
        builder = builder.identity(
            reqwest::Identity::from_pem(&pem).map_err(|error| failed(error.to_string()))?,
        );
    }
    builder
        .build()
        .map_err(|_| fail("cannot initialize the remote cache HTTP client".into()))
}

static ACTIVE: OnceLock<RemoteCache> = OnceLock::new();

/// Installs the invocation's cache (once, from main) and starts the gRPC
/// endpoints' capability checks in the background, like RemoteModule's
/// eager `channel.withChannelFuture` (RemoteModule.java:1011-1017): the
/// warnings print when the server answers, and a failure is reported by
/// the first spawn that needs the endpoint (`Failed to query remote
/// execution capabilities: …`).
pub fn install(cache: RemoteCache) {
    let _ = ACTIVE.set(cache);
    let Some(cache) = active() else {
        return;
    };
    let mut endpoints: Vec<&'static crate::remote_grpc::GrpcCache> = Vec::new();
    if let Backend::Grpc(grpc) = &cache.backend {
        endpoints.push(grpc);
    }
    if let Some(executor) = &cache.executor
        && !endpoints
            .iter()
            .any(|endpoint| std::ptr::eq(*endpoint, &**executor))
    {
        endpoints.push(executor);
    }
    for endpoint in endpoints {
        let _ = std::thread::Builder::new()
            .name("bazel-rs-capabilities".into())
            .spawn(move || {
                let _ = endpoint.capabilities();
            });
    }
}

/// Set when a spawn failed for a remote reason (ExitCode.REMOTE_ERROR: a
/// `(Exit 34)` remote execution failure, a capability check failure, a
/// lost remote input or a failed top-level output download): the command
/// then exits with 34 instead of 1, like Bazel's DetailedExitCode of
/// RemoteExecution codes (failure_details.proto: CAPABILITIES_QUERY_FAILURE,
/// TOPLEVEL_OUTPUTS_DOWNLOAD_FAILURE, …). A typed flag, never the error
/// text.
static REMOTE_FAILURE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Records a remote failure of a spawn (see [`remote_failure_occurred`]).
pub fn note_remote_failure() {
    REMOTE_FAILURE.store(true, Ordering::Relaxed);
}

/// Whether a spawn failed for a remote reason in this invocation.
pub fn remote_failure_occurred() -> bool {
    REMOTE_FAILURE.load(Ordering::Relaxed)
}

/// The invocation's cache, if one is configured.
pub fn active() -> Option<&'static RemoteCache> {
    ACTIVE.get()
}

fn decode_body(encoding: Option<&str>, body: Vec<u8>) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    match encoding.map(|e| e.trim().to_ascii_lowercase()).as_deref() {
        None | Some("" | "identity") => return Ok(body),
        Some("gzip" | "x-gzip") => flate2::read::MultiGzDecoder::new(body.as_slice())
            .read_to_end(&mut out)
            .map(|_| ())
            .map_err(|error| format!("cannot decode gzip response: {error}"))?,
        Some("deflate") => {
            if flate2::read::ZlibDecoder::new(body.as_slice())
                .read_to_end(&mut out)
                .is_err()
            {
                out.clear();
                flate2::read::DeflateDecoder::new(body.as_slice())
                    .read_to_end(&mut out)
                    .map_err(|error| format!("cannot decode deflate response: {error}"))?;
            }
        }
        Some(other) => {
            return Err(format!(
                "unsupported Content-Encoding '{other}' from the remote cache"
            ));
        }
    }
    Ok(out)
}

/// One output of a remote cache hit.
#[derive(Debug)]
pub struct Hit {
    /// Declared outputs in declaration order.
    pub outputs: Vec<Output>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// The cache the action result came from.
    pub source: CacheSource,
}

/// One output of a spawn as the cache holds it: a file's bytes, or a
/// symlink's text (`output_symlinks`, an unresolved symlink artifact).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Output {
    File(Vec<u8>),
    Symlink(String),
    /// A file left in the remote CAS (Build without the Bytes).
    Remote(Digest),
    /// A tree artifact (`output_directories` and its `Tree`).
    Directory(DownloadedTree),
}

/// A [`RemoteCache::lookup_spawn`] hit: the outputs, `None` for a missing
/// optional one, in declaration order (`Hit::outputs` is empty).
pub type PartialHit = (Hit, Vec<Option<Output>>);

/// The REAPI form of one spawn.
#[derive(Clone, Debug)]
pub struct RemoteAction {
    pub command: Vec<u8>,
    pub command_digest: Digest,
    pub action: Vec<u8>,
    pub key: Digest,
    /// Every `Directory` blob of the input root (the root last).
    pub directories: Vec<reapi::DirectoryBlob>,
}

/// What RemoteExecutionService.buildRemoteAction reads from a spawn.
#[derive(Clone, Debug, Default)]
pub struct SpawnSpec {
    pub arguments: Vec<String>,
    pub environment: BTreeMap<String, String>,
    /// Input files by execution path.
    pub inputs: BTreeMap<String, Digest>,
    /// Unresolved symlink inputs by execution path (their link text).
    pub symlinks: BTreeMap<String, String>,
    /// Directories that exist even when empty: empty tree artifact or
    /// source directory inputs and every tree artifact output
    /// (MerkleTreeComputer's EmptyInputDirectory).
    pub directories: std::collections::BTreeSet<String>,
    /// The declared outputs.
    pub outputs: Vec<String>,
    /// The outputs that are tree artifacts.
    pub output_directories: std::collections::BTreeSet<String>,
    /// The sorted `Platform` properties (PlatformUtils.getPlatformProto).
    pub platform: Vec<(String, String)>,
    /// `Action.timeout` (Spawns.getTimeout), whole seconds.
    pub timeout_seconds: Option<u64>,
    /// Spawns.mayBeCachedRemotely (`Action.do_not_cache` when false).
    pub cacheable: bool,
    pub may_be_executed_remotely: bool,
    /// `Command.output_paths` (REAPI >= 2.1) or REAPI 2.0's
    /// `output_files`/`output_directories`.
    pub use_output_paths: bool,
}

/// RemoteExecutionService.buildRemoteAction (:530-591): the Command, the
/// input root and the Action of `spec`.
pub fn remote_action_of(spec: &SpawnSpec) -> Result<RemoteAction, String> {
    let mut output_paths = spec.outputs.clone();
    output_paths.sort();
    let command = reapi::Command {
        arguments: spec.arguments.clone(),
        environment: spec.environment.clone(),
        output_paths,
        output_directories: spec.output_directories.clone(),
        platform: spec.platform.clone(),
    }
    .encode_with(spec.use_output_paths);
    let command_digest = Digest::of(&command);
    let mut files: BTreeMap<String, reapi::InputFile> = spec
        .inputs
        .iter()
        .map(|(path, digest)| {
            (
                path.clone(),
                reapi::InputFile {
                    digest: digest.clone(),
                    symlink: None,
                },
            )
        })
        .collect();
    for (path, target) in &spec.symlinks {
        let symlink = reapi::InputFile {
            digest: Digest::of(b""),
            symlink: Some(target.clone()),
        };
        if files.insert(path.clone(), symlink).is_some() {
            return Err(format!("conflicting input path '{path}'"));
        }
    }
    let (input_root_digest, directories) = reapi::input_tree(&files, &spec.directories)?;
    let action = reapi::Action {
        command_digest: command_digest.clone(),
        input_root_digest,
        timeout_seconds: spec.timeout_seconds,
        do_not_cache: !spec.cacheable,
        may_be_executed_remotely: spec.may_be_executed_remotely,
        platform: spec.platform.clone(),
    }
    .encode();
    let key = Digest::of(&action);
    Ok(RemoteAction {
        command,
        command_digest,
        action,
        key,
        directories,
    })
}

/// RemoteExecutionService.buildRemoteAction for the HTTP cache: `inputs`
/// maps execution paths to digests, `outputs` are the declared output paths.
pub fn remote_action(
    arguments: Vec<String>,
    environment: &BTreeMap<String, String>,
    inputs: &BTreeMap<String, Digest>,
    symlinks: &BTreeMap<String, String>,
    outputs: &[String],
    may_be_executed_remotely: bool,
    use_output_paths: bool,
) -> Result<RemoteAction, String> {
    remote_action_of(&SpawnSpec {
        arguments,
        environment: environment.clone(),
        inputs: inputs.clone(),
        symlinks: symlinks.clone(),
        outputs: outputs.to_vec(),
        cacheable: true,
        may_be_executed_remotely,
        use_output_paths,
        ..SpawnSpec::default()
    })
}

impl HttpCache {
    /// AbstractHttpHandler.addCredentialHeaders: URI user info is Basic
    /// authentication (Guava base64Url); otherwise the helper's headers.
    fn credential_headers(&self) -> Result<Vec<(String, String)>, CacheError> {
        if let Some(user) = &self.uri.user_info {
            use base64::Engine as _;
            let value = base64::engine::general_purpose::URL_SAFE.encode(user.as_bytes());
            return Ok(vec![("Authorization".into(), format!("Basic {value}"))]);
        }
        match crate::credentials::global() {
            Some(credentials) => credentials
                .headers(&self.credential_uri)
                .map(Option::unwrap_or_default)
                .map_err(CacheError::Credentials),
            None => Ok(Vec::new()),
        }
    }

    fn url(&self, cas: bool, hash: &str) -> String {
        format!(
            "{}://{}:{}{}",
            self.uri.scheme,
            self.uri.host,
            self.uri.port,
            self.uri.request_path(cas, hash)
        )
    }

    fn request(
        &self,
        builder: reqwest::blocking::RequestBuilder,
    ) -> Result<reqwest::blocking::RequestBuilder, CacheError> {
        let mut builder = builder.header(reqwest::header::ACCEPT, "*/*");
        for (name, value) in self.credential_headers()?.iter().chain(&self.headers) {
            builder = builder.header(name.as_str(), value.as_str());
        }
        Ok(builder)
    }

    /// HttpCacheClient.authTokenExpired (:800-812): credentials always
    /// exist, so a 401 (or a Bearer `invalid_token` challenge) refreshes the
    /// helper cache and retries once.
    fn token_expired(response: &reqwest::blocking::Response) -> bool {
        let value = response
            .headers()
            .get_all(reqwest::header::WWW_AUTHENTICATE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .collect::<Vec<_>>()
            .join(",");
        if value.starts_with("Bearer") {
            let lower = value.replace(' ', "");
            lower.contains("error=\"invalid_token\"") || lower.contains("error=invalid_token")
        } else {
            response.status() == reqwest::StatusCode::UNAUTHORIZED
        }
    }

    /// An unexpected status: HttpException (the status line, a newline
    /// and the body); 408, 429, 500, 502, 503 and 504 are transient
    /// (HTTP_RESULT_CLASSIFIER).
    fn failure(response: reqwest::blocking::Response) -> HttpFailure {
        let status = response.status();
        let transient = matches!(status.as_u16(), 408 | 429 | 500 | 502 | 503 | 504);
        let body = response.text().unwrap_or_default();
        HttpFailure {
            error: CacheError::Other(format!(
                "{} {}\n{body}",
                status.as_u16(),
                status.canonical_reason().unwrap_or("")
            )),
            transient,
        }
    }

    /// A transport failure. Transient (HTTP_RESULT_CLASSIFIER: a closed
    /// channel, a reset connection, a timeout — also a pooled keep-alive
    /// connection the server closed meanwhile: the retry opens a fresh
    /// one) unless the connection could not be established at all
    /// (refused, DNS, TLS: Bazel's `ConnectException` is permanent). Once
    /// the cache has answered in this process, a failed connection is a
    /// momentary refusal (a burst, a full accept queue, an exhausted port
    /// range, a transient name lookup) and is retried too; a certificate
    /// failure never is.
    fn transport(&self, error: reqwest::Error) -> HttpFailure {
        // Never echo URLs (they may carry user info).
        let kind = if error.is_timeout() {
            "timed out"
        } else if error.is_connect() {
            "connection failed"
        } else {
            "request failed"
        };
        let transient = error.is_timeout()
            || !error.is_connect()
            || (!certificate_failure(&error)
                && (self.answered.load(Ordering::Relaxed) || connection_reset(&error)));
        let cause = root_cause(&error);
        let mut message = format!("HTTP cache {kind}: {}", error.without_url());
        if let Some(cause) = cause {
            message.push_str(&format!(" ({cause})"));
        }
        HttpFailure {
            error: CacheError::Other(message),
            transient,
        }
    }

    /// RemoteRetrier.execute: `attempt` again after a transient failure,
    /// with exponential backoff (100 ms doubling up to
    /// `--remote_retry_max_delay`, jitter 0.1), at most `--remote_retries`
    /// times.
    fn retrying<T>(
        &self,
        mut attempt: impl FnMut(&reqwest::blocking::Client) -> Result<T, HttpFailure>,
    ) -> Result<T, CacheError> {
        let mut backoff = crate::remote_grpc::Backoff::with(self.retries, self.retry_max_delay);
        let mut client = &self.client;
        loop {
            match attempt(client) {
                Ok(value) => return Ok(value),
                Err(failure) if failure.transient => match backoff.next_delay() {
                    Some(delay) => {
                        std::thread::sleep(delay);
                        client = self
                            .fresh_client
                            .get_or_init(|| http_client(&self.options, false).ok())
                            .as_ref()
                            .unwrap_or(&self.client);
                    }
                    None => return Err(failure.error),
                },
                Err(failure) => return Err(failure.error),
            }
        }
    }

    /// GET `/ac/HASH` or `/cas/HASH`; `Ok(None)` for 404/204 (cacheMiss).
    pub fn get(&self, cas: bool, hash: &str) -> Result<Option<Vec<u8>>, CacheError> {
        self.retrying(|client| self.get_once(client, cas, hash))
    }

    fn get_once(
        &self,
        client: &reqwest::blocking::Client,
        cas: bool,
        hash: &str,
    ) -> Result<Option<Vec<u8>>, HttpFailure> {
        for attempt in 0..2 {
            let request = self
                .request(
                    client
                        .get(self.url(cas, hash))
                        .header(reqwest::header::ACCEPT_ENCODING, "gzip,deflate"),
                )
                .map_err(HttpFailure::permanent)?;
            let _permit = self.connections.acquire();
            let response = request.send().map_err(|error| self.transport(error))?;
            self.answered.store(true, Ordering::Relaxed);
            let status = response.status().as_u16();
            if status == 200 {
                let encoding = response
                    .headers()
                    .get(reqwest::header::CONTENT_ENCODING)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned);
                let body = response
                    .bytes()
                    .map_err(|error| self.transport(error))?
                    .to_vec();
                return decode_body(encoding.as_deref(), body)
                    .map(Some)
                    .map_err(|error| HttpFailure::permanent(CacheError::Other(error)));
            }
            if attempt == 0 && Self::token_expired(&response) {
                if let Some(credentials) = crate::credentials::global() {
                    credentials.refresh();
                }
                continue;
            }
            if matches!(status, 404 | 204) {
                return Ok(None);
            }
            return Err(Self::failure(response));
        }
        unreachable!("the loop returns on its second attempt")
    }

    /// PUT `/ac/HASH` or `/cas/HASH`; 200/201/202/204 succeed.
    pub fn put(&self, cas: bool, hash: &str, body: &[u8]) -> Result<(), CacheError> {
        self.retrying(|client| self.put_once(client, cas, hash, body))
    }

    fn put_once(
        &self,
        client: &reqwest::blocking::Client,
        cas: bool,
        hash: &str,
        body: &[u8],
    ) -> Result<(), HttpFailure> {
        for attempt in 0..2 {
            let request = self
                .request(client.put(self.url(cas, hash)))
                .map_err(HttpFailure::permanent)?;
            let _permit = self.connections.acquire();
            let response = request
                .header(reqwest::header::CONTENT_LENGTH, body.len())
                .body(body.to_vec())
                .send()
                .map_err(|error| self.transport(error))?;
            self.answered.store(true, Ordering::Relaxed);
            if matches!(response.status().as_u16(), 200 | 201 | 202 | 204) {
                return Ok(());
            }
            if attempt == 0 && Self::token_expired(&response) {
                if let Some(credentials) = crate::credentials::global() {
                    credentials.refresh();
                }
                continue;
            }
            return Err(Self::failure(response));
        }
        unreachable!("the loop returns on its second attempt")
    }
}

/// The innermost cause of a request error (`Connection refused (os
/// error 111)`, `dns error: …`), which reqwest's own text omits.
fn root_cause(error: &reqwest::Error) -> Option<String> {
    let mut source = std::error::Error::source(error);
    let mut last = None;
    while let Some(current) = source {
        last = Some(current.to_string());
        source = current.source();
    }
    last.filter(|text| !text.is_empty())
}

fn error_chain(error: &reqwest::Error) -> impl Iterator<Item = &(dyn std::error::Error + 'static)> {
    std::iter::successors(std::error::Error::source(error), |current| current.source())
}

/// A server certificate the client rejects (permanent, like Bazel's
/// SSLHandshakeException with a certificate cause).
fn certificate_failure(error: &reqwest::Error) -> bool {
    error_chain(error).any(|current| {
        let text = current.to_string().to_ascii_lowercase();
        text.contains("certificate") || text.contains("certpathvalidator")
    })
}

/// A connection the server reset or closed while it was being set up
/// (also during the TLS handshake).
fn connection_reset(error: &reqwest::Error) -> bool {
    use std::io::ErrorKind::*;
    error_chain(error).any(|current| {
        current.downcast_ref::<std::io::Error>().is_some_and(|io| {
            matches!(
                io.kind(),
                ConnectionReset | ConnectionAborted | BrokenPipe | UnexpectedEof
            )
        }) || {
            let text = current.to_string().to_ascii_lowercase();
            text.contains("connection reset") || text.contains("connectionreset")
        }
    })
}

/// A failed capability check fails the spawn that needed it with exit
/// code 34 (CAPABILITIES_QUERY_FAILURE).
fn capability_failure(error: String) -> CacheError {
    note_remote_failure();
    CacheError::Capabilities(error)
}

impl RemoteCache {
    pub fn hits(&self) -> usize {
        self.hits.load(Ordering::Relaxed)
    }

    /// Whether a remote cache (HTTP or gRPC) is configured.
    pub fn has_remote(&self) -> bool {
        !matches!(self.backend, Backend::None)
    }

    /// Whether a `--disk_cache` is configured.
    pub fn has_disk(&self) -> bool {
        self.disk.is_some()
    }

    /// RemoteExecutionService.getReadCachePolicy (:342-352): the remote
    /// cache under `--remote_accept_cached` for a spawn that may be cached
    /// remotely (`Spawns.mayBeCachedRemotely`), the disk cache for any
    /// spawn that may be cached (`Spawns.mayBeCached`: no `no-cache`, no
    /// `local`).
    pub fn read_policy(&self, cacheable: bool, remotely_cacheable: bool) -> CachePolicy {
        CachePolicy {
            remote: self.has_remote() && self.accept_cached && remotely_cacheable,
            disk: self.has_disk() && cacheable,
        }
    }

    /// RemoteExecutionService.getWriteCachePolicy (:354-366): the remote
    /// cache under `--remote_upload_local_results`, the disk cache always.
    pub fn write_policy(&self, cacheable: bool, remotely_cacheable: bool) -> CachePolicy {
        CachePolicy {
            remote: self.has_remote() && self.upload_local_results && remotely_cacheable,
            disk: self.has_disk() && cacheable,
        }
    }

    /// CombinedCache.downloadActionResultAsync: the disk cache first, then
    /// the remote cache, whose hit enters the disk cache (when it may be
    /// written).
    fn action_result_from(
        &self,
        key: &Digest,
        read: CachePolicy,
        write: CachePolicy,
    ) -> Result<Option<(Vec<u8>, CacheSource)>, CacheError> {
        if read.disk
            && let Some(disk) = &self.disk
            && let Some(bytes) = disk.get(false, &key.hash)?
        {
            return Ok(Some((bytes, CacheSource::Disk)));
        }
        if read.remote
            && let Some(bytes) = self.action_result(key)?
        {
            if write.disk
                && let Some(disk) = &self.disk
                && let Err(error) = disk.put(false, &key.hash, &bytes)
            {
                warn(&error);
            }
            return Ok(Some((bytes, CacheSource::Remote)));
        }
        Ok(None)
    }

    /// [`Self::cached_result`] under the read and write policies of a
    /// spawn: the disk cache first (CombinedCache), and which cache hit.
    pub fn cached_result_from(
        &self,
        key: &Digest,
        read: CachePolicy,
        write: CachePolicy,
    ) -> Result<Option<(reapi::ActionResult, CacheSource)>, CacheError> {
        let Some((bytes, source)) = self.action_result_from(key, read, write)? else {
            return Ok(None);
        };
        let result = reapi::ActionResult::decode(&bytes).map_err(|error| {
            CacheError::Other(format!("Failed to parse the ActionResult: {error}"))
        })?;
        if source == CacheSource::Disk
            && let Some(disk) = &self.disk
        {
            disk.refresh_result(&result);
        }
        Ok(Some((result, source)))
    }

    /// Whether `Command` lists `output_paths` (REAPI >= 2.1) rather than
    /// `output_files`: always for HTTP; for gRPC it needs the capability
    /// check, whose failure fails the action (CacheError::Capabilities).
    /// With an executor, its endpoint's highest version counts too
    /// (RemoteExecutionService.initUseOutputPaths).
    pub fn output_paths(&self) -> Result<bool, CacheError> {
        let executor = match &self.executor {
            Some(executor) => executor.capabilities().map_err(capability_failure)?,
            None => true,
        };
        let cache = match &self.backend {
            Backend::Http(_) | Backend::None => true,
            Backend::Grpc(grpc) => grpc.capabilities().map_err(capability_failure)?,
        };
        Ok(executor && cache)
    }

    fn action_result(&self, key: &Digest) -> Result<Option<Vec<u8>>, CacheError> {
        match &self.backend {
            Backend::None => Ok(None),
            Backend::Http(http) => http.get(false, &key.hash),
            Backend::Grpc(grpc) => {
                grpc.capabilities().map_err(capability_failure)?;
                Ok(grpc.get_action_result(key)?.map(|bytes| bytes.to_vec()))
            }
        }
    }

    /// CombinedCache.downloadBlob: the disk cache, then the remote cache,
    /// whose blob enters the disk cache (captureFile).
    fn read(&self, digest: &Digest, key: &Digest) -> Result<Option<Vec<u8>>, CacheError> {
        if let Some(disk) = &self.disk
            && let Some(bytes) = disk.get(true, &digest.hash)?
            && Digest::of(&bytes) == *digest
        {
            return Ok(Some(bytes));
        }
        let bytes = match &self.backend {
            Backend::Http(http) => http.get(true, &digest.hash)?,
            Backend::Grpc(grpc) => grpc.read_blob(digest, &key.hash)?,
            Backend::None => None,
        };
        if let (Some(disk), Some(bytes)) = (&self.disk, &bytes)
            && Digest::of(bytes) == *digest
            && let Err(error) = disk.put(true, &digest.hash, bytes)
        {
            warn(&error);
        }
        Ok(bytes)
    }

    fn blob(
        &self,
        digest: &Digest,
        inline: &[u8],
        what: &str,
        key: &Digest,
    ) -> Result<Option<Vec<u8>>, CacheError> {
        // Inlined contents are verified like downloaded blobs.
        let bytes = if !inline.is_empty() || digest.size == 0 {
            inline.to_vec()
        } else {
            match self.fetch_once(digest, key)? {
                Some(bytes) => bytes,
                None => return Ok(None),
            }
        };
        // --remote_verify_downloads (default true): Utils.verifyBlobContents.
        let actual = Digest::of(&bytes);
        if actual != *digest {
            return Err(CacheError::Other(format!(
                "Output {what} download failed: Expected digest '{digest}' does not match received digest '{actual}'."
            )));
        }
        Ok(Some(bytes))
    }

    /// One blob, fetched at most once per invocation: a blob already in
    /// the local store (crate::action's download store) is read from
    /// there; concurrent fetches of one digest wait for the first, which
    /// stores what it verified.
    fn fetch_once(&self, digest: &Digest, key: &Digest) -> Result<Option<Vec<u8>>, CacheError> {
        let local = || {
            crate::action::stored_blob(&digest.hash, digest.size)
                .filter(|bytes| Digest::of(bytes) == *digest)
        };
        if let Some(bytes) = local() {
            return Ok(Some(bytes));
        }
        let flight = self
            .downloading
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(digest.clone())
            .or_default()
            .clone();
        let result = {
            let _single = flight.lock().unwrap_or_else(|e| e.into_inner());
            match local() {
                Some(bytes) => Ok(Some(bytes)),
                None => self.read(digest, key).inspect(|bytes| {
                    if let Some(bytes) = bytes
                        && Digest::of(bytes) == *digest
                    {
                        crate::action::store_downloaded(bytes);
                    }
                }),
            }
        };
        let mut downloading = self.downloading.lock().unwrap_or_else(|e| e.into_inner());
        if Arc::strong_count(&flight) == 2 {
            downloading.remove(digest);
        }
        result
    }

    /// RemoteSpawnCache.lookup: `Ok(None)` on a miss, including a failed
    /// cached action, a missing declared output or a missing CAS blob
    /// (CacheNotFoundException). Every declared output that may not stay
    /// remote is downloaded.
    /// `outputs`: the declared outputs and what each is: a file, an
    /// unresolved symlink artifact (read from `output_symlinks`) or a tree
    /// artifact (read from `output_directories` and its `Tree`).
    /// `stay_remote(index)`: whether a non-empty file output may stay in
    /// the remote CAS (crate::remote_outputs).
    pub fn lookup(
        &self,
        action: &RemoteAction,
        outputs: &[(String, OutputKind)],
        stay_remote: &dyn Fn(usize) -> bool,
        read: CachePolicy,
        write: CachePolicy,
    ) -> Result<Option<Hit>, CacheError> {
        Ok(self
            .lookup_spawn(action, outputs, &|_| true, stay_remote, read, write)?
            .map(|(hit, outputs)| Hit {
                outputs: outputs.into_iter().flatten().collect(),
                ..hit
            }))
    }

    /// [`Self::lookup`] of a spawn whose outputs need not all exist
    /// (Spawn.isMandatoryOutput: a reduced-classpath JavaBuilder attempt
    /// requires only its jdeps): a missing optional output is `None`.
    pub fn lookup_spawn(
        &self,
        action: &RemoteAction,
        outputs: &[(String, OutputKind)],
        mandatory: &dyn Fn(usize) -> bool,
        stay_remote: &dyn Fn(usize) -> bool,
        read: CachePolicy,
        write: CachePolicy,
    ) -> Result<Option<PartialHit>, CacheError> {
        let Some((bytes, source)) = self.action_result_from(&action.key, read, write)? else {
            return Ok(None);
        };
        let result = reapi::ActionResult::decode(&bytes).map_err(|error| {
            CacheError::Other(format!("Failed to parse the cached ActionResult: {error}"))
        })?;
        if source == CacheSource::Disk
            && let Some(disk) = &self.disk
        {
            disk.refresh_result(&result);
        }
        if result.exit_code != 0 {
            return Ok(None);
        }
        let remote_ok = match self.remote_only(
            outputs
                .iter()
                .enumerate()
                .filter_map(|(index, (output, kind))| {
                    let file = result
                        .output_files
                        .iter()
                        .find(|file| &file.path == output)?;
                    (*kind == OutputKind::File && file.digest.size != 0 && stay_remote(index))
                        .then(|| (index, file.digest.clone()))
                }),
            &action.key,
        )? {
            Some(remote_ok) => remote_ok,
            None => return Ok(None),
        };
        let mut downloaded: Vec<Option<Output>> = Vec::new();
        for (index, (output, kind)) in outputs.iter().enumerate() {
            if *kind == OutputKind::Directory {
                // A declared tree artifact must come back as a directory
                // (else a missing mandatory output, a miss).
                let Some(directory) = result
                    .output_directories
                    .iter()
                    .find(|directory| &directory.path == output)
                else {
                    return Ok(None);
                };
                match self.tree(&directory.tree_digest, output, &action.key)? {
                    Some(tree) => downloaded.push(Some(Output::Directory(tree))),
                    None => return Ok(None),
                }
                continue;
            }
            let symlink = &(*kind == OutputKind::Symlink);
            let linked = result
                .output_symlinks
                .iter()
                .find(|link| &link.path == output);
            match result.output_files.iter().find(|file| &file.path == output) {
                // A declared symlink output must come back as a symlink
                // (else SkyframeActionExecutor.checkOutputs fails it as `not
                // a symlink`, a miss here).
                Some(_) if *symlink => return Ok(None),
                Some(file) if remote_ok.contains(&index) => {
                    downloaded.push(Some(Output::Remote(file.digest.clone())))
                }
                Some(file) => match self.blob(&file.digest, &file.contents, output, &action.key)? {
                    Some(bytes) => downloaded.push(Some(Output::File(bytes))),
                    None => return Ok(None),
                },
                None if *symlink && linked.is_some() => downloaded.push(Some(Output::Symlink(
                    linked.expect("checked").target.clone(),
                ))),
                None if linked.is_some() => {
                    return Err(CacheError::Other(format!(
                        "cached output {output} is a directory or symlink, which the native profile does not materialize"
                    )));
                }
                None if result.other_outputs.contains(output) => {
                    return Err(CacheError::Other(format!(
                        "cached output {output} is a directory or symlink, which the native profile does not materialize"
                    )));
                }
                None if !mandatory(index) => downloaded.push(None),
                // maybeGetMissingMandatoryOutput: a miss.
                None => return Ok(None),
            }
        }
        let stream = |raw: &[u8], digest: &Option<Digest>, what: &str| match digest {
            Some(digest) => self.blob(digest, raw, what, &action.key),
            None => Ok(Some(raw.to_vec())),
        };
        let Some(stdout) = stream(&result.stdout_raw, &result.stdout_digest, "stdout")? else {
            return Ok(None);
        };
        let Some(stderr) = stream(&result.stderr_raw, &result.stderr_digest, "stderr")? else {
            return Ok(None);
        };
        self.hits.fetch_add(1, Ordering::Relaxed);
        Ok(Some((
            Hit {
                outputs: Vec::new(),
                stdout,
                stderr,
                source,
            },
            downloaded,
        )))
    }

    /// UploadManifest.create + upload: every non-empty blob not yet uploaded
    /// in this invocation (the Action and Command protos, outputs, stdout
    /// and stderr), then the ActionResult.
    #[allow(clippy::too_many_arguments)]
    pub fn upload(
        &self,
        action: &RemoteAction,
        outputs: &[(String, Output)],
        stdout: &[u8],
        stderr: &[u8],
        start: SystemTime,
        wall: Duration,
        write: CachePolicy,
    ) -> Result<(), CacheError> {
        // The `Tree` blobs of tree outputs (outliving `blobs`).
        let mut trees: Vec<Vec<u8>> = Vec::new();
        let mut blobs: Vec<(Digest, &[u8])> = vec![
            (action.key.clone(), &action.action),
            (action.command_digest.clone(), &action.command),
        ];
        let mut files = Vec::new();
        let mut symlinks = Vec::new();
        let mut directories = Vec::new();
        for (path, output) in outputs {
            match output {
                Output::File(bytes) => {
                    let digest = Digest::of(bytes);
                    blobs.push((digest.clone(), bytes));
                    files.push(reapi::OutputFile {
                        path: path.clone(),
                        digest,
                        is_executable: true,
                        contents: Vec::new(),
                    });
                }
                Output::Symlink(target) => symlinks.push(reapi::OutputSymlink {
                    path: path.clone(),
                    target: target.clone(),
                }),
                Output::Remote(_) => {
                    return Err(CacheError::Other(format!(
                        "remote-only output {path} cannot be uploaded"
                    )));
                }
                Output::Directory(tree) => {
                    let mut tree_files = Vec::new();
                    for (name, bytes, _) in &tree.files {
                        let digest = Digest::of(bytes);
                        blobs.push((digest.clone(), bytes));
                        tree_files.push((name.clone(), digest));
                    }
                    let blob = reapi::output_tree(&tree_files, &tree.symlinks, &tree.directories);
                    let tree_digest = Digest::of(&blob);
                    trees.push(blob);
                    directories.push(reapi::OutputDirectory {
                        path: path.clone(),
                        tree_digest,
                        is_topologically_sorted: true,
                    });
                }
            }
        }
        for blob in &trees {
            blobs.push((Digest::of(blob), blob));
        }
        let stdout_digest = Digest::of(stdout);
        let stderr_digest = Digest::of(stderr);
        blobs.push((stdout_digest.clone(), stdout));
        blobs.push((stderr_digest.clone(), stderr));
        // CombinedCache.uploadFile/uploadBlob: the disk cache, then the
        // remote cache (each under the spawn's write policy).
        let disk = self.disk.as_ref().filter(|_| write.disk);
        if let Some(disk) = disk {
            for (digest, bytes) in &blobs {
                if digest.size != 0 {
                    disk.put(true, &digest.hash, bytes)?;
                }
            }
        }
        if write.remote {
            self.upload_blobs(&blobs, &action.key)?;
        }
        // UploadManifest.create: timestamps only when the wall time is
        // nonzero (milliseconds).
        let millis = wall.as_millis() as u64;
        let execution = (millis != 0).then(|| {
            let since = start.duration_since(UNIX_EPOCH).unwrap_or_default();
            let end = since + Duration::from_millis(millis);
            let stamp = |d: Duration| reapi::Timestamp {
                seconds: d.as_secs() as i64,
                nanos: d.subsec_nanos() as i32,
            };
            (stamp(since), stamp(end))
        });
        let result = reapi::ActionResult {
            output_files: files,
            output_symlinks: symlinks,
            output_directories: directories,
            stdout_digest: Some(stdout_digest),
            stderr_digest: Some(stderr_digest),
            execution,
            ..reapi::ActionResult::default()
        };
        let encoded = result.encode();
        if let Some(disk) = disk {
            disk.put(false, &action.key.hash, &encoded)?;
        }
        if !write.remote {
            return Ok(());
        }
        match &self.backend {
            Backend::Http(http) => http.put(false, &action.key.hash, &encoded),
            Backend::Grpc(grpc) => Ok(grpc.update_action_result(&action.key, &encoded)?),
            Backend::None => Ok(()),
        }
    }

    /// The CAS part of UploadManifest.upload: HTTP PUTs every non-empty
    /// blob not yet uploaded in this invocation; gRPC asks
    /// FindMissingBlobs for all of them (empty ones included) and writes
    /// the missing non-empty blobs not yet uploaded.
    fn upload_blobs(&self, blobs: &[(Digest, &[u8])], key: &Digest) -> Result<(), CacheError> {
        let done = |digest: &Digest| self.uploaded.lock().expect("upload set").contains(digest);
        // Uploads `bytes` unless this invocation already did, waiting for a
        // concurrent upload of the same blob.
        let once = |digest: &Digest,
                    upload: &dyn Fn() -> Result<(), CacheError>|
         -> Result<(), CacheError> {
            if digest.size == 0 || done(digest) {
                return Ok(());
            }
            let lock = self
                .uploading
                .lock()
                .expect("in-flight uploads")
                .entry(digest.clone())
                .or_default()
                .clone();
            let _uploading = lock.lock().expect("in-flight upload");
            if done(digest) {
                return Ok(());
            }
            upload()?;
            self.uploaded
                .lock()
                .expect("upload set")
                .insert(digest.clone());
            Ok(())
        };
        match &self.backend {
            Backend::Http(http) => {
                for (digest, bytes) in blobs {
                    once(digest, &|| http.put(true, &digest.hash, bytes))?;
                }
            }
            Backend::Grpc(grpc) => {
                let mut by_digest: crate::fast_hash::FxHashMap<&Digest, &[u8]> =
                    HashMap::with_capacity_and_hasher(blobs.len(), Default::default());
                let mut unique: Vec<Digest> = Vec::with_capacity(blobs.len());
                for (digest, bytes) in blobs {
                    if by_digest.insert(digest, bytes).is_none() {
                        unique.push(digest.clone());
                    }
                }
                for digest in grpc.find_missing(&unique, &key.hash)? {
                    let Some(&bytes) = by_digest.get(&digest) else {
                        return Err(CacheError::Other(format!(
                            "FindMissingBlobs call returned an unknown digest: {digest}"
                        )));
                    };
                    once(&digest, &|| Ok(grpc.write_blob(&digest, bytes, &key.hash)?))?;
                }
            }
            Backend::None => {}
        }
        Ok(())
    }
}

/// Where the bytes of one input blob come from.
#[derive(Clone, Copy, Debug)]
pub enum BlobSource<'a> {
    Bytes(&'a [u8]),
    File(&'a Path),
}

/// What a declared output is (for downloads).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputKind {
    File,
    /// An unresolved symlink artifact.
    Symlink,
    /// A tree artifact.
    Directory,
}

/// A downloaded tree artifact: files `(path, bytes, is_executable)`,
/// symlinks `(path, target)` and every directory, by path below the tree.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DownloadedTree {
    pub files: Vec<(String, Vec<u8>, bool)>,
    pub symlinks: Vec<(String, String)>,
    pub directories: Vec<String>,
}

/// One declared output of a downloaded result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Downloaded {
    File(Vec<u8>),
    Symlink(String),
    Directory(DownloadedTree),
    /// Not in the result (a failed action's).
    Missing,
    /// A file left in the remote CAS (Build without the Bytes).
    Remote(Digest),
}

/// A downloaded ActionResult (RemoteExecutionService.downloadOutputs with
/// `--remote_download_outputs=all`).
#[derive(Clone, Debug)]
pub struct DownloadedResult {
    pub exit_code: i32,
    /// Per declared output, in declaration order.
    pub outputs: Vec<Downloaded>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl RemoteCache {
    /// The `--remote_executor` endpoint, if configured.
    pub fn executor(&self) -> Option<&crate::remote_grpc::GrpcCache> {
        self.executor.as_deref()
    }

    /// Spawns executed remotely so far.
    pub fn executions(&self) -> usize {
        self.executions.load(Ordering::Relaxed)
    }

    pub fn count_execution(&self) {
        self.executions.fetch_add(1, Ordering::Relaxed);
    }

    pub fn count_hit(&self) {
        self.hits.fetch_add(1, Ordering::Relaxed);
    }

    /// `bytestream://AUTHORITY/[INSTANCE/]` of a gRPC cache (the build
    /// event files' URIs of remote-only outputs); `None` for HTTP.
    pub fn bytestream_prefix(&self) -> Option<String> {
        match &self.backend {
            Backend::Grpc(grpc) => Some(grpc.bytestream_prefix()),
            Backend::Http(_) | Backend::None => None,
        }
    }

    /// Which of the `candidates` (output index, digest) stay remote-only
    /// (Build without the Bytes): all of them — with a gRPC cache once one
    /// FindMissingBlobs found every blob present (`None` when one is
    /// missing: the result is unusable, a cache miss, and the producer
    /// runs instead of leaving a consumer a lost input); an HTTP cache has
    /// no such query (HttpCacheClient.findMissingDigests reports every
    /// digest missing, which Bazel never asks for a hit), so its result is
    /// trusted like Bazel does, and a blob found missing later is a lost
    /// input (crate::action::materialize).
    fn remote_only(
        &self,
        candidates: impl Iterator<Item = (usize, Digest)>,
        key: &Digest,
    ) -> Result<Option<HashSet<usize>>, CacheError> {
        let candidates: Vec<(usize, Digest)> = candidates.collect();
        if candidates.is_empty() {
            return Ok(Some(HashSet::new()));
        }
        if candidates
            .iter()
            .any(|(_, digest)| crate::remote_outputs::known_missing(&digest.hash))
        {
            return Ok(None);
        }
        // Blobs the disk cache holds stay there (a disk-only cache with
        // Build without the Bytes); the others must be remote.
        let elsewhere: Vec<&Digest> = candidates
            .iter()
            .map(|(_, digest)| digest)
            .filter(|digest| !self.disk.as_ref().is_some_and(|disk| disk.contains(digest)))
            .collect();
        if elsewhere.is_empty() {
            return Ok(Some(
                candidates.into_iter().map(|(index, _)| index).collect(),
            ));
        }
        let grpc = match &self.backend {
            Backend::Grpc(grpc) => grpc,
            // Not in the disk cache and no remote cache: a miss.
            Backend::None => return Ok(None),
            Backend::Http(_) => {
                return Ok(Some(
                    candidates.into_iter().map(|(index, _)| index).collect(),
                ));
            }
        };
        let mut digests: Vec<Digest> = elsewhere.into_iter().cloned().collect();
        digests.sort_by(|a, b| a.hash.cmp(&b.hash));
        digests.dedup();
        if !grpc.find_missing(&digests, &key.hash)?.is_empty() {
            return Ok(None);
        }
        Ok(Some(
            candidates.into_iter().map(|(index, _)| index).collect(),
        ))
    }

    /// One blob by digest, verified (a remote-only output being
    /// materialized, crate::remote_outputs); `Ok(None)` when the CAS lacks
    /// it.
    pub fn fetch_blob(&self, digest: &Digest) -> Result<Option<Vec<u8>>, CacheError> {
        self.blob(digest, &[], &digest.to_string(), digest)
    }

    /// GetActionResult, decoded; `Ok(None)` on a miss.
    pub fn cached_result(&self, key: &Digest) -> Result<Option<reapi::ActionResult>, CacheError> {
        let Some(bytes) = self.action_result(key)? else {
            return Ok(None);
        };
        reapi::ActionResult::decode(&bytes)
            .map(Some)
            .map_err(|error| {
                CacheError::Other(format!("Failed to parse the ActionResult: {error}"))
            })
    }

    /// An Action Cache entry of the remote cache only (never the disk
    /// cache), undecoded; a gRPC server is asked to inline the output file
    /// `inline` (`bazel-rs affected`'s remote digests, crate::affected).
    pub fn remote_action_result(
        &self,
        key: &Digest,
        inline: &str,
    ) -> Result<Option<Vec<u8>>, CacheError> {
        match &self.backend {
            Backend::None => Ok(None),
            Backend::Http(http) => http.get(false, &key.hash),
            Backend::Grpc(grpc) => {
                grpc.capabilities().map_err(capability_failure)?;
                Ok(grpc
                    .get_action_result_inlining(key, &[inline])?
                    .map(|bytes| bytes.to_vec()))
            }
        }
    }

    /// A blob of the remote cache only, unverified (the caller verifies);
    /// `Ok(None)` when it lacks it.
    pub fn remote_blob(
        &self,
        digest: &Digest,
        key: &Digest,
    ) -> Result<Option<Vec<u8>>, CacheError> {
        match &self.backend {
            Backend::None => Ok(None),
            Backend::Http(http) => http.get(true, &digest.hash),
            Backend::Grpc(grpc) => Ok(grpc.read_blob(digest, &key.hash)?),
        }
    }

    /// The remote repository contents cache's read policy
    /// (RemoteRepoContentsCacheImpl.buildContext): `--remote_accept_cached`
    /// reads the disk cache, then the remote cache (`ANY_CACHE`).
    pub fn repo_contents_readable(&self) -> bool {
        self.accept_cached && (self.has_remote() || self.has_disk())
    }

    /// Its upload policy: `--remote_upload_local_results`, the remote cache
    /// only (`REMOTE_CACHE_ONLY`: the local repo contents cache is the
    /// better local cache, so nothing is uploaded to the disk cache).
    pub fn repo_contents_writable(&self) -> bool {
        self.upload_local_results && self.has_remote()
    }

    /// An Action Cache entry for the remote repository contents cache: the
    /// disk cache, then the remote cache, whose hit enters the disk cache
    /// (a download writes through, `ANY_CACHE`). Undecoded.
    pub fn repo_contents_result(&self, key: &Digest) -> Result<Option<Vec<u8>>, CacheError> {
        if !self.repo_contents_readable() {
            return Ok(None);
        }
        let policy = CachePolicy {
            remote: self.has_remote(),
            disk: self.has_disk(),
        };
        if let Backend::Grpc(grpc) = &self.backend {
            grpc.capabilities().map_err(capability_failure)?;
        }
        Ok(self
            .action_result_from(key, policy, policy)?
            .map(|(bytes, _)| bytes))
    }

    /// One CAS blob for the remote repository contents cache, verified
    /// against `digest`: the disk cache, then the remote cache (written
    /// through to the disk cache). `Ok(None)` when no cache has it; a blob
    /// whose contents do not match is an error.
    pub fn repo_contents_blob(
        &self,
        digest: &Digest,
        key: &Digest,
    ) -> Result<Option<Vec<u8>>, CacheError> {
        if digest.size == 0 {
            return Ok(Some(Vec::new()));
        }
        let Some(bytes) = self.read(digest, key)? else {
            return Ok(None);
        };
        let actual = Digest::of(&bytes);
        if actual != *digest {
            return Err(CacheError::Other(format!(
                "Expected digest '{digest}' does not match received digest '{actual}'."
            )));
        }
        Ok(Some(bytes))
    }

    /// Writes the blobs `sources` (bytes or files, each verified against
    /// its digest as it is read), then the Action Cache entry `result`
    /// under `key`, to the remote cache only. HTTP PUTs every non-empty
    /// blob not yet uploaded in this invocation; gRPC asks
    /// FindMissingBlobs first.
    pub fn repo_contents_store(
        &self,
        key: &Digest,
        sources: &[(Digest, BlobSource<'_>)],
        result: &[u8],
    ) -> Result<(), CacheError> {
        self.repo_contents_upload(key, sources)?;
        match &self.backend {
            Backend::Http(http) => http.put(false, &key.hash, result),
            Backend::Grpc(grpc) => Ok(grpc.update_action_result(key, result)?),
            Backend::None => Ok(()),
        }
    }

    /// The blob part of [`Self::repo_contents_store`].
    pub fn repo_contents_upload(
        &self,
        key: &Digest,
        sources: &[(Digest, BlobSource<'_>)],
    ) -> Result<(), CacheError> {
        if let Backend::Grpc(grpc) = &self.backend {
            grpc.capabilities().map_err(capability_failure)?;
        }
        let load = |digest: &Digest, source: &BlobSource<'_>| -> Result<Vec<u8>, CacheError> {
            let bytes = match source {
                BlobSource::Bytes(bytes) => bytes.to_vec(),
                BlobSource::File(path) => std::fs::read(path).map_err(|error| {
                    CacheError::Other(format!("cannot read {}: {error}", path.display()))
                })?,
            };
            if Digest::of(&bytes) != *digest {
                return Err(CacheError::Other(format!(
                    "{} changed while it was uploaded (expected digest {digest})",
                    match source {
                        BlobSource::Bytes(_) => "a blob".to_owned(),
                        BlobSource::File(path) => path.display().to_string(),
                    }
                )));
            }
            Ok(bytes)
        };
        let missing: Vec<&(Digest, BlobSource<'_>)> = match &self.backend {
            Backend::Grpc(grpc) => {
                let mut unique: Vec<Digest> = sources
                    .iter()
                    .map(|(digest, _)| digest.clone())
                    .filter(|digest| digest.size != 0)
                    .collect();
                unique.sort_by(|a, b| a.hash.cmp(&b.hash));
                unique.dedup();
                let missing: HashSet<Digest> =
                    grpc.find_missing(&unique, &key.hash)?.into_iter().collect();
                let mut seen = HashSet::new();
                sources
                    .iter()
                    .filter(|(digest, _)| missing.contains(digest) && seen.insert(digest.clone()))
                    .collect()
            }
            _ => sources.iter().collect(),
        };
        let upload_one = |(digest, source): &&(Digest, BlobSource<'_>)| -> Result<(), CacheError> {
            if digest.size == 0
                || self
                    .uploaded
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .contains(digest)
            {
                return Ok(());
            }
            let lock = self
                .uploading
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .entry(digest.clone())
                .or_default()
                .clone();
            let _uploading = lock.lock().unwrap_or_else(|e| e.into_inner());
            if self
                .uploaded
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(digest)
            {
                return Ok(());
            }
            let bytes = load(digest, source)?;
            match &self.backend {
                Backend::Http(http) => http.put(true, &digest.hash, &bytes)?,
                Backend::Grpc(grpc) => grpc.write_blob(digest, &bytes, &key.hash)?,
                Backend::None => return Ok(()),
            }
            self.uploaded
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(digest.clone());
            Ok(())
        };
        parallel(&missing, upload_one)?;
        Ok(())
    }

    /// Writes `blobs` and then the Action Cache entry `result` under `key`
    /// to the remote cache only (never the disk cache), whatever
    /// `--remote_upload_local_results` says (the caller decides).
    pub fn remote_store(
        &self,
        key: &Digest,
        blobs: &[(Digest, &[u8])],
        result: &[u8],
    ) -> Result<(), CacheError> {
        if let Backend::Grpc(grpc) = &self.backend {
            grpc.capabilities().map_err(capability_failure)?;
        }
        self.upload_blobs(blobs, key)?;
        match &self.backend {
            Backend::Http(http) => http.put(false, &key.hash, result),
            Backend::Grpc(grpc) => Ok(grpc.update_action_result(key, result)?),
            Backend::None => Ok(()),
        }
    }

    /// RemoteExecutionCache.ensureInputsPresent: one FindMissingBlobs over
    /// every blob not known present (all of them with `force`, after the
    /// server reported missing inputs), then a ByteStream.Write per missing
    /// blob (once per invocation unless forced).
    pub fn ensure_inputs_present(
        &self,
        blobs: &BTreeMap<Digest, BlobSource<'_>>,
        key: &Digest,
        force: bool,
    ) -> Result<(), CacheError> {
        let Backend::Grpc(grpc) = &self.backend else {
            return Err(CacheError::Other(
                "remote execution needs a gRPC cache".into(),
            ));
        };
        let query = {
            let present = self.present.lock().expect("present blobs");
            blobs
                .keys()
                .filter(|digest| force || !present.contains(*digest))
                .cloned()
                .collect::<Vec<_>>()
        };
        if query.is_empty() {
            return Ok(());
        }
        let missing = grpc.find_missing(&query, &key.hash)?;
        {
            let missing_set: crate::fast_hash::FxHashSet<&Digest> = missing.iter().collect();
            let mut present = self.present.lock().expect("present blobs");
            for digest in &query {
                if !missing_set.contains(digest) {
                    present.insert(digest.clone());
                }
            }
        }
        for digest in missing {
            let Some(source) = blobs.get(&digest) else {
                return Err(CacheError::Other(format!(
                    "findMissingDigests returned a missing digest that has not been requested: {digest}"
                )));
            };
            if digest.size != 0 {
                let lock = self
                    .uploading
                    .lock()
                    .expect("in-flight uploads")
                    .entry(digest.clone())
                    .or_default()
                    .clone();
                let _uploading = lock.lock().expect("in-flight upload");
                let done = self.uploaded.lock().expect("upload set").contains(&digest);
                if force || !done {
                    let bytes;
                    let data: &[u8] = match source {
                        BlobSource::Bytes(bytes) => bytes,
                        BlobSource::File(path) => {
                            bytes = match std::fs::read(path) {
                                Ok(bytes) => bytes,
                                // A remote-only input (Build without the
                                // Bytes) the remote CAS lost.
                                Err(_) if crate::remote_outputs::get(path).is_some() => {
                                    crate::action::lost_remote_output(path);
                                    return Err(CacheError::Other(format!(
                                        "Lost inputs no longer available remotely: {} ({digest})",
                                        path.display()
                                    )));
                                }
                                Err(error) => {
                                    return Err(CacheError::Other(format!(
                                        "cannot read input {}: {error}",
                                        path.display()
                                    )));
                                }
                            };
                            if Digest::of(&bytes) != digest {
                                return Err(CacheError::Other(format!(
                                    "input {} changed during the build (expected digest {digest})",
                                    path.display()
                                )));
                            }
                            &bytes
                        }
                    };
                    grpc.write_blob(&digest, data, &key.hash)?;
                    self.uploaded
                        .lock()
                        .expect("upload set")
                        .insert(digest.clone());
                }
            }
            self.present
                .lock()
                .expect("present blobs")
                .insert(digest.clone());
        }
        Ok(())
    }

    /// The tree artifact `path` of an ActionResult: its `Tree` and every
    /// file below it, verified; `Ok(None)` when a blob is missing.
    fn tree(
        &self,
        tree_digest: &Digest,
        path: &str,
        key: &Digest,
    ) -> Result<Option<DownloadedTree>, CacheError> {
        let Some(bytes) = self.verified(tree_digest, &[], path, key)? else {
            return Ok(None);
        };
        let tree = reapi::Tree::decode(&bytes).map_err(|error| {
            CacheError::Other(format!("Failed to parse the Tree of {path}: {error}"))
        })?;
        let entries = tree.entries().map_err(CacheError::Other)?;
        let mut downloaded = DownloadedTree {
            symlinks: entries.symlinks,
            directories: entries.directories,
            ..DownloadedTree::default()
        };
        // The files download concurrently (Bazel starts every download of
        // an action's outputs at once, RemoteExecutionService
        // .downloadOutputs), in up to TREE_FETCHES threads.
        let fetched = parallel(&entries.files, |(name, digest, _)| {
            self.verified(digest, &[], &format!("{path}/{name}"), key)
        })?;
        for ((name, _, executable), bytes) in entries.files.into_iter().zip(fetched) {
            match bytes {
                Some(bytes) => downloaded.files.push((name, bytes, executable)),
                None => return Ok(None),
            }
        }
        Ok(Some(downloaded))
    }

    /// One downloaded blob, verified (`--remote_verify_downloads`);
    /// `Ok(None)` when the CAS lacks it (CacheNotFoundException).
    fn verified(
        &self,
        digest: &Digest,
        inline: &[u8],
        what: &str,
        key: &Digest,
    ) -> Result<Option<Vec<u8>>, CacheError> {
        self.blob(digest, inline, what, key)
    }

    /// RemoteExecutionService.downloadOutputs (`all`): every declared
    /// output of `result` (files, symlinks, tree artifacts from their
    /// `Tree`), stdout and stderr. `Ok(None)` when a blob is missing.
    /// `stay_remote(index)`: whether a non-empty file output may stay in
    /// the remote CAS (crate::remote_outputs; a failed result's outputs are
    /// always downloaded); a cached result's are checked present first,
    /// a `fresh`ly executed one's are not.
    pub fn download(
        &self,
        result: &reapi::ActionResult,
        declared: &[(String, OutputKind)],
        key: &Digest,
        stay_remote: &dyn Fn(usize) -> bool,
        fresh: bool,
    ) -> Result<Option<DownloadedResult>, CacheError> {
        let remote_ok = if result.exit_code == 0 {
            let candidates = declared
                .iter()
                .enumerate()
                .filter_map(|(index, (path, kind))| {
                    let file = result.output_files.iter().find(|file| &file.path == path)?;
                    (*kind == OutputKind::File && file.digest.size != 0 && stay_remote(index))
                        .then(|| (index, file.digest.clone()))
                });
            if fresh {
                // Just executed: the executor's outputs are in its CAS.
                candidates.map(|(index, _)| index).collect()
            } else {
                match self.remote_only(candidates, key)? {
                    Some(remote_ok) => remote_ok,
                    None => return Ok(None),
                }
            }
        } else {
            HashSet::new()
        };
        let mut outputs = Vec::new();
        for (index, (path, kind)) in declared.iter().enumerate() {
            let file = result.output_files.iter().find(|file| &file.path == path);
            let link = result
                .output_symlinks
                .iter()
                .find(|link| &link.path == path);
            let directory = result
                .output_directories
                .iter()
                .find(|directory| &directory.path == path);
            let output = match (kind, file, link, directory) {
                (OutputKind::File, Some(file), _, _) if remote_ok.contains(&index) => {
                    Downloaded::Remote(file.digest.clone())
                }
                (OutputKind::File, Some(file), _, _) => {
                    match self.verified(&file.digest, &file.contents, path, key)? {
                        Some(bytes) => Downloaded::File(bytes),
                        None => return Ok(None),
                    }
                }
                (OutputKind::Symlink, None, Some(link), _) => {
                    Downloaded::Symlink(link.target.clone())
                }
                (OutputKind::Directory, None, None, Some(directory)) => {
                    match self.tree(&directory.tree_digest, path, key)? {
                        Some(tree) => Downloaded::Directory(tree),
                        None => return Ok(None),
                    }
                }
                (_, None, None, None) => Downloaded::Missing,
                (kind, ..) => {
                    return Err(CacheError::Other(format!(
                        "output {path} of the remote result is not a {}",
                        match kind {
                            OutputKind::File => "regular file",
                            OutputKind::Symlink => "symlink",
                            OutputKind::Directory => "directory",
                        }
                    )));
                }
            };
            outputs.push(output);
        }
        let stream = |raw: &[u8], digest: &Option<Digest>, what: &str| match digest {
            Some(digest) => self.verified(digest, raw, what, key),
            None => Ok(Some(raw.to_vec())),
        };
        let Some(stdout) = stream(&result.stdout_raw, &result.stdout_digest, "stdout")? else {
            return Ok(None);
        };
        let Some(stderr) = stream(&result.stderr_raw, &result.stderr_digest, "stderr")? else {
            return Ok(None);
        };
        Ok(Some(DownloadedResult {
            exit_code: result.exit_code,
            outputs,
            stdout,
            stderr,
        }))
    }
}

/// Concurrent blob fetches of one tree artifact, and of all trees at once
/// (Bazel's HTTP client allows `--remote_max_connections`, 100, and gRPC
/// multiplexes; latency, not bandwidth, bounds a tree of small files).
const TREE_FETCHES: usize = 32;
const ALL_TREE_FETCHES: usize = 512;
/// A tree that starts while others download still gets this many.
const MIN_TREE_FETCHES: usize = 8;
static TREE_FETCH_THREADS: AtomicUsize = AtomicUsize::new(0);

/// `fetch` over `items` in up to [`TREE_FETCHES`] threads (fewer, but at
/// least [`MIN_TREE_FETCHES`], while other trees download), results in
/// item order; the first error wins.
pub(crate) fn parallel<I: Sync, T: Send>(
    items: &[I],
    fetch: impl Fn(&I) -> Result<T, CacheError> + Sync,
) -> Result<Vec<T>, CacheError> {
    let busy = TREE_FETCH_THREADS.load(Ordering::Relaxed);
    let threads = TREE_FETCHES
        .min(ALL_TREE_FETCHES.saturating_sub(busy))
        .max(MIN_TREE_FETCHES)
        .min(items.len());
    if threads <= 1 {
        return items.iter().map(&fetch).collect();
    }
    TREE_FETCH_THREADS.fetch_add(threads, Ordering::Relaxed);
    struct Release(usize);
    impl Drop for Release {
        fn drop(&mut self) {
            TREE_FETCH_THREADS.fetch_sub(self.0, Ordering::Relaxed);
        }
    }
    let _release = Release(threads);
    let next = AtomicUsize::new(0);
    let failed = std::sync::atomic::AtomicBool::new(false);
    let mut slots: Vec<Option<Result<T, CacheError>>> = Vec::with_capacity(items.len());
    slots.resize_with(items.len(), || None);
    let slots = Mutex::new(slots);
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                loop {
                    if failed.load(Ordering::Relaxed) {
                        break;
                    }
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(item) = items.get(index) else {
                        break;
                    };
                    let result = fetch(item);
                    if result.is_err() {
                        failed.store(true, Ordering::Relaxed);
                    }
                    slots.lock().unwrap_or_else(|e| e.into_inner())[index] = Some(result);
                }
            });
        }
    });
    let mut slots = slots.into_inner().unwrap_or_else(|e| e.into_inner());
    if let Some(error) = slots.iter().position(|slot| matches!(slot, Some(Err(_))))
        && let Some(Err(error)) = slots.swap_remove(error)
    {
        return Err(error);
    }
    slots
        .into_iter()
        .map(|slot| slot.unwrap_or_else(|| Err(CacheError::Other("download skipped".into()))))
        .collect()
}

/// The `Remote Cache:` warning of a non-credential failure, once per
/// distinct message (RemoteExecutionService.report, :2158-2166).
pub fn warn(error: &CacheError) {
    static REPORTED: Mutex<Option<HashSet<String>>> = Mutex::new(None);
    let message = format!("Remote Cache: {error}");
    let mut reported = REPORTED.lock().expect("reported warnings");
    if reported
        .get_or_insert_with(HashSet::new)
        .insert(message.clone())
    {
        crate::note!("WARNING: {message}");
    }
}

/// Converts an execution path for the REAPI messages.
pub fn path_string(path: &Path) -> Result<String, String> {
    path.to_str().map(str::to_owned).ok_or_else(|| {
        format!(
            "non-UTF-8 path {} cannot enter a remote cache key",
            path.display()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_follow_bazel_converters() {
        let mut options = RemoteOptions::default();
        assert_eq!(
            options.parse("--remote_cache=http://h", None),
            Some(Ok(false))
        );
        assert_eq!(
            options.parse("--remote_http_cache", Some("https://x")),
            Some(Ok(true))
        );
        assert_eq!(options.cache, "https://x");
        assert_eq!(
            options.parse("--noremote_upload_local_results", None),
            Some(Ok(false))
        );
        assert!(!options.upload_local_results);
        assert_eq!(
            options.parse("--remote_accept_cached=no", None),
            Some(Ok(false))
        );
        assert!(!options.accept_cached);
        assert_eq!(options.parse("--remote_timeout=5", None), Some(Ok(false)));
        assert_eq!(options.timeout, Duration::from_secs(5));
        assert_eq!(options.parse("--remote_timeout=2m", None), Some(Ok(false)));
        assert_eq!(options.timeout, Duration::from_secs(120));
        assert_eq!(
            options.parse("--remote_timeout=x", None),
            Some(Err(
                "While parsing option --remote_timeout=x: Illegal duration 'x'.".into()
            ))
        );
        assert_eq!(
            options.parse("--remote_header=A=b=c", None),
            Some(Ok(false))
        );
        assert_eq!(options.headers, [("A".to_owned(), "b=c".to_owned())]);
        assert_eq!(
            options.parse("--remote_cache_header==x", None),
            Some(Err("While parsing option --remote_cache_header==x: Variable definitions must be in the form of a 'name=value' assignment".into()))
        );
        assert_eq!(
            options.parse("--remote_instance_name=dev", None),
            Some(Ok(false))
        );
        assert_eq!(
            options.parse("--remote_download_outputs=ALL", None),
            Some(Ok(false))
        );
        assert_eq!(options.download_outputs, DownloadOutputs::All);
        assert_eq!(
            options.parse("--remote_download_minimal", None),
            Some(Ok(false))
        );
        assert_eq!(options.download_outputs, DownloadOutputs::Minimal);
        assert_eq!(
            options.parse("--experimental_remote_retry_max_attempts", Some("0")),
            Some(Ok(true))
        );
        assert_eq!(options.retries, 0);
        assert_eq!(
            options.parse("--remote_retry_max_delay=250ms", None),
            Some(Ok(false))
        );
        assert_eq!(options.retry_max_delay, Duration::from_millis(250));
        assert_eq!(
            options.parse("--remote_max_connections=x", None),
            Some(Err(
                "While parsing option --remote_max_connections=x: 'x' is not an int".into()
            ))
        );
        assert_eq!(
            options.parse("--tls_certificate=/ca.pem", None),
            Some(Ok(false))
        );
        assert_eq!(
            options.tls.certificate.as_deref(),
            Some(Path::new("/ca.pem"))
        );
        assert_eq!(
            options.parse("--noremote_cache_compression", None),
            Some(Ok(false))
        );
        assert_eq!(
            options.parse("--remote_cache_compression", None),
            Some(Ok(false))
        );
        assert!(options.cache_compression);
        assert_eq!(
            options.parse("--experimental_remote_cache_compression_threshold=7", None),
            Some(Ok(false))
        );
        assert_eq!(options.cache_compression_threshold, 7);
        assert_eq!(
            options.parse("--remote_download_regex=.*\\.o", None),
            Some(Ok(false))
        );
        assert_eq!(options.download_regex, [".*\\.o"]);
        assert!(matches!(
            options.parse("--remote_download_regex=(", None),
            Some(Err(_))
        ));
        assert_eq!(
            options.parse("--experimental_remote_cache_ttl=10", None),
            Some(Ok(false))
        );
        assert_eq!(options.cache_ttl, Duration::from_secs(10));
    }

    #[test]
    fn connection_limit_caps_concurrent_requests() {
        let limit = ConnectionLimit::new(2);
        let active = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    let _permit = limit.acquire();
                    let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(5));
                    active.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        assert!(peak.load(Ordering::SeqCst) <= 2);
        assert!(ConnectionLimit::new(0).acquire().is_none());
    }

    #[test]
    fn uris_get_the_default_port_like_http_cache_client() {
        let uri = CacheUri::parse("https://cache.example.com").unwrap();
        assert_eq!(uri.port, 443);
        assert_eq!(
            uri.credential_uri("https://cache.example.com"),
            "https://cache.example.com:443"
        );
        assert_eq!(uri.request_path(false, "ab"), "/ac/ab");
        let uri = CacheUri::parse("http://u:p@127.0.0.1:8080/base/?q=1").unwrap();
        assert_eq!(uri.user_info.as_deref(), Some("u:p"));
        assert_eq!(uri.request_path(true, "cd"), "/base/cas/cd");
        assert_eq!(
            uri.credential_uri("http://u:p@127.0.0.1:8080/base/?q=1"),
            "http://u:p@127.0.0.1:8080/base/?q=1"
        );
        assert!(CacheUri::parse("http://:80").is_err());
        assert!(CacheUri::parse("http://h:x").is_err());
    }

    #[test]
    fn setup_accepts_grpc_and_remote_execution() {
        let options = RemoteOptions {
            cache: "grpc://127.0.0.1:1".into(),
            ..RemoteOptions::default()
        };
        let cache = setup(&options, None).unwrap().unwrap();
        assert!(cache.executor().is_none());
        let options = RemoteOptions {
            cache: "grpc://h:1/path".into(),
            ..RemoteOptions::default()
        };
        assert!(
            setup(&options, None)
                .unwrap_err()
                .exit
                .contains("invalid gRPC target")
        );
        // The executor doubles as the cache (RemoteModule.setup).
        let options = RemoteOptions {
            executor: "grpc://127.0.0.1:1".into(),
            ..RemoteOptions::default()
        };
        let remote = setup(&options, None).unwrap().unwrap();
        assert!(remote.executor().is_some());
        let options = RemoteOptions {
            executor: "grpc://127.0.0.1:1".into(),
            cache: "http://127.0.0.1:2".into(),
            ..RemoteOptions::default()
        };
        assert_eq!(
            setup(&options, None).unwrap_err().exit,
            "Cannot combine gRPC based remote execution with HTTP-based caching"
        );
        assert!(setup(&RemoteOptions::default(), None).unwrap().is_none());
    }
}
