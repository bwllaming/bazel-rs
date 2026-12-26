//! Repository download transport shared by `repository_ctx`, `module_ctx` and
//! the registry archive materializer. Deliberately not registry metadata HTTP.
//!
//! Bodies are streamed: every caller writes through [`copy_hashed`] into a file
//! while hashing incrementally, so memory use is independent of the body size.
//! There are no artificial size, count or cumulative caps (genuine Bazel has
//! none). Timeouts follow Bazel's HttpConnector (HttpConnector.java:57-61,
//! 124, 155-157, 259-269): a connect timeout that starts at 1 s and doubles
//! after each timed-out attempt up to 10 s ([`ConnectSchedule`]), and a 20 s
//! read timeout that stays in effect for every subsequent body read, so a
//! slow but progressing transfer never times out. Redirects are bounded like Bazel's (`MAX_REDIRECTS = 40`,
//! "Redirect loop detected", HttpConnector.java:205-208).

use base64::Engine;
use reqwest::Url;
use reqwest::blocking::{Client, Response};
use sha2::{Digest, Sha256};
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;
use std::time::Duration;

/// Streaming copy buffer.
pub(crate) const BUFFER: usize = 64 * 1024;
/// HttpConnector.MAX_REDIRECTS (HttpConnector.java:57).
const MAX_REDIRECTS: usize = 40;
/// HttpConnector.MIN_CONNECT_TIMEOUT_MS (HttpConnector.java:59): the first
/// attempt's connect timeout, scaled by `--http_timeout_scaling`
/// (crate::download_options).
pub(crate) fn min_connect_timeout() -> Duration {
    crate::download_options::scaled(Duration::from_secs(1))
}
/// HttpConnector.MAX_CONNECT_TIMEOUT_MS (HttpConnector.java:60), scaled by
/// `--http_timeout_scaling` (crate::download_options).
pub(crate) fn max_connect_timeout() -> Duration {
    crate::download_options::scaled(Duration::from_secs(10))
}

/// HttpConnector.connect's connect timeout per attempt of one URL
/// (java:124, 155, 264-269): `MIN_CONNECT_TIMEOUT_MS` first; after an
/// attempt that timed out (SocketTimeoutException: the connect, or the
/// response head within the read timeout) doubled, at most
/// `MAX_CONNECT_TIMEOUT_MS`, and the next attempt follows without the retry
/// backoff ("we're already doing exponential backoff", a 1 ms sleep). Other
/// failures keep the timeout and sleep [`retry_delay`]. So a host that never
/// answers costs 1 + 2 + 4 + 8 + 10 + 10 + 10 + 10 = 55 s over the 8
/// attempts. Redirect hops of one attempt share its timeout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ConnectSchedule {
    timeout: Duration,
    max: Duration,
}

impl ConnectSchedule {
    pub(crate) fn new() -> Self {
        Self::between(min_connect_timeout(), max_connect_timeout())
    }
    fn between(min: Duration, max: Duration) -> Self {
        Self { timeout: min, max }
    }
    /// The connect timeout of the next attempt.
    pub(crate) fn timeout(&self) -> Duration {
        self.timeout
    }
    /// An attempt timed out: the next one waits twice as long to connect.
    pub(crate) fn timed_out(&mut self) {
        self.timeout = self.timeout.saturating_mul(2).min(self.max);
    }
    /// Wait before the attempt after failure number `retries` (0-based):
    /// [`wait_before_retry`], or HttpConnector's 1 ms after a timeout.
    /// `false` once this thread's speculation was cancelled.
    pub(crate) fn wait(&self, retries: u32, timed_out: bool) -> bool {
        if timed_out {
            wait_until(std::time::Instant::now() + Duration::from_millis(1))
        } else {
            wait_before_retry(retries)
        }
    }
}

/// One download configuration's clients, one per connect timeout of
/// [`ConnectSchedule`] (reqwest sets the connect timeout per client, not per
/// request). Built on first use; nearly every request uses the first
/// attempt's client and its keep-alive pool.
#[derive(Clone)]
pub(crate) struct Clients(std::sync::Arc<ClientsInner>);

type BuildClient = dyn Fn(Duration) -> Option<Client> + Send + Sync;

struct ClientsInner {
    build: Box<BuildClient>,
    by_timeout: std::sync::Mutex<Vec<(Duration, Client)>>,
}

impl fmt::Debug for Clients {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Clients")
    }
}

impl Clients {
    /// Clients made by `build(connect_timeout)` (`None`: cannot build).
    pub(crate) fn new(build: impl Fn(Duration) -> Option<Client> + Send + Sync + 'static) -> Self {
        Self(std::sync::Arc::new(ClientsInner {
            build: Box::new(build),
            by_timeout: std::sync::Mutex::new(Vec::new()),
        }))
    }
    /// The client whose connect timeout is `timeout`.
    pub(crate) fn connecting_within(&self, timeout: Duration) -> Option<Client> {
        let mut clients = self
            .0
            .by_timeout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((_, client)) = clients.iter().find(|(known, _)| *known == timeout) {
            return Some(client.clone());
        }
        let client = (self.0.build)(timeout)?;
        clients.push((timeout, client.clone()));
        Some(client)
    }
}
/// HttpConnector.READ_TIMEOUT_MS (HttpConnector.java:61): per read, not
/// total; scaled by `--http_timeout_scaling`.
pub(crate) fn read_timeout() -> Duration {
    crate::download_options::scaled(Duration::from_secs(20))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TypedIoError {
    Completion(String),
    Validation(&'static str),
    Unsupported(&'static str),
    Policy(&'static str),
    Interruption,
    Internal(&'static str),
}

impl fmt::Display for TypedIoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Completion(s) => write!(f, "module I/O completion: {s}"),
            Self::Validation(s) => write!(f, "module I/O validation: {s}"),
            Self::Unsupported(s) => write!(f, "unsupported module I/O profile: {s}"),
            Self::Policy(s) => write!(f, "module I/O policy: {s}"),
            Self::Interruption => f.write_str("module I/O interrupted"),
            Self::Internal(s) => write!(f, "module I/O internal: {s}"),
        }
    }
}
impl std::error::Error for TypedIoError {}
pub(crate) type IoResult<T> = Result<T, TypedIoError>;

pub(crate) fn io_error(error: io::Error) -> TypedIoError {
    if let Some(typed) = error
        .get_ref()
        .and_then(|e| e.downcast_ref::<TypedIoError>())
    {
        return typed.clone();
    }
    if error.kind() == io::ErrorKind::Interrupted {
        return TypedIoError::Interruption;
    }
    if let Some(code) = error.raw_os_error() {
        // A real local resource failure (ENOSPC, EDQUOT, EFBIG, EMFILE, ...):
        // the OS reason, as Java's IOException reports it. Filesystem errors
        // carry no URL/body text, so the reason is safe to show.
        let text = io::Error::from_raw_os_error(code).to_string();
        let reason = text
            .rsplit_once(" (os error ")
            .map_or(text.as_str(), |(reason, _)| reason)
            .to_owned();
        return TypedIoError::Completion(reason);
    }
    // Deliberately no URL/body/error-chain strings (which may contain secrets).
    TypedIoError::Completion(format!("filesystem or response stream {:?}", error.kind()))
}

/// HttpConnector.MAX_ATTEMPTS (HttpConnector.java:57, 274) or
/// `--http_connector_attempts`: connection failures and retryable statuses
/// are tried this often per URL.
pub(crate) fn connect_attempts() -> u32 {
    crate::download_options::connect_attempts()
}

/// DownloadManager's default `--experimental_repository_downloader_retries`
/// (RepositoryOptions.java:180-187; DownloadManager.shouldRetryDownload,
/// :372-393): a whole download whose transfer failed with a socket-level
/// error (a refused connection, a reset, a closed pooled keep-alive
/// connection, a truncated body) is tried again this many times
/// ([`next_round`]).
pub(crate) const DOWNLOAD_RETRIES: u32 = 5;

/// Whether DownloadManager starts round `round + 1` of a whole download
/// whose round `round` (from 0) failed with a socket-level error
/// ([`socket_failure_class`], [`socket_error`]): while `round` is below
/// `--experimental_repository_downloader_retries` (default
/// [`DOWNLOAD_RETRIES`]), at once — its loop (DownloadManager.java:339-358
/// for repository downloads, :467-480 for registry files) has no pause
/// between rounds; each round's mirrors make their own HttpConnector
/// attempts with its backoff. Not once the speculation this thread works
/// for was cancelled.
pub(crate) fn next_round(round: u32) -> bool {
    round < crate::download_options::download_retries()
        && !crate::repository_speculation::cancelled()
}

/// Whether a mirror failure of Bazel's class `class` makes DownloadManager
/// try the whole download again (isRetryableException, DownloadManager
/// .java:384-388: a SocketException — java.net.ConnectException is one —,
/// an UnknownHostException or a ContentLengthMismatchException, also as a
/// suppressed cause of the aggregated failure, :376-382). HttpConnector
/// wraps an unknown host into an UnrecoverableHttpException (java:181-187),
/// so only a refused connection reaches it here; a body cut is
/// [`socket_error`].
pub(crate) fn socket_failure_class(class: &str) -> bool {
    class == "java.net.ConnectException"
}

/// HttpConnector's wait before retry `retries` (java:256-263): 100 ms
/// doubled per retry, jittered by [0.75, 1.25). Microseconds instead of
/// milliseconds in unit tests.
pub(crate) fn retry_delay(retries: u32) -> Duration {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.subsec_nanos());
    let jitter = 0.75 + f64::from(nanos % 1000) / 2000.0;
    let raw = 100.0 * f64::from(2u32.saturating_pow(retries.min(16))) * jitter;
    if cfg!(test) {
        Duration::from_micros(raw as u64)
    } else {
        Duration::from_millis(raw as u64)
    }
}

/// Sleep before a retry; `false` once the speculation this thread works
/// for was cancelled (no retry then).
pub(crate) fn wait_before_retry(retries: u32) -> bool {
    wait_until(std::time::Instant::now() + retry_delay(retries))
}

fn wait_until(deadline: std::time::Instant) -> bool {
    loop {
        if crate::repository_speculation::cancelled() {
            return false;
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            return true;
        }
        std::thread::sleep((deadline - now).min(Duration::from_millis(20)));
    }
}

/// Whether a request error is worth retrying, like HttpConnector's
/// IOException handler: not an unknown host or a certificate failure
/// (UnrecoverableHttpException, java:166-190).
pub(crate) fn retryable_request_error(error: &reqwest::Error) -> bool {
    let mut source: Option<&dyn std::error::Error> = Some(error);
    while let Some(current) = source {
        let text = current.to_string();
        if text.starts_with("dns error")
            || text.contains("certificate")
            || text.contains("CertPathValidator")
        {
            return false;
        }
        source = current.source();
    }
    !error.is_builder() && !error.is_redirect()
}

/// Whether a body read failed at the socket (DownloadManager's
/// SocketException / ContentLengthMismatchException): a reset, an abort, a
/// broken pipe, a connection closed before the body completed. Not a read
/// timeout (SocketTimeoutException is not retried there).
pub(crate) fn socket_error(error: &io::Error) -> bool {
    use io::ErrorKind::*;
    if matches!(
        error.kind(),
        ConnectionReset | ConnectionAborted | BrokenPipe | UnexpectedEof | NotConnected
    ) {
        return true;
    }
    let mut source: Option<&(dyn std::error::Error + 'static)> = error.get_ref().map(|e| e as _);
    while let Some(current) = source {
        if let Some(io) = current.downcast_ref::<io::Error>()
            && matches!(
                io.kind(),
                ConnectionReset | ConnectionAborted | BrokenPipe | UnexpectedEof | NotConnected
            )
        {
            return true;
        }
        if let Some(request) = current.downcast_ref::<reqwest::Error>()
            && request.is_body()
            && !request.is_timeout()
        {
            return true;
        }
        if let Some(hyper) = current.downcast_ref::<hyper::Error>()
            && (hyper.is_incomplete_message() || hyper.is_closed())
        {
            return true;
        }
        source = current.source();
    }
    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Algorithm {
    Sha1,
    Sha256,
    Sha384,
    Sha512,
    Blake3,
}
impl Algorithm {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Sha1 => "sha1",
            Self::Sha256 => "sha256",
            Self::Sha384 => "sha384",
            Self::Sha512 => "sha512",
            Self::Blake3 => "blake3",
        }
    }
    fn size(self) -> usize {
        match self {
            Self::Sha1 => 20,
            Self::Sha256 | Self::Blake3 => 32,
            Self::Sha384 => 48,
            Self::Sha512 => 64,
        }
    }
    pub(crate) fn hash(self, bytes: &[u8]) -> Vec<u8> {
        match self {
            Self::Sha1 => sha1::Sha1::digest(bytes).to_vec(),
            Self::Sha256 => Sha256::digest(bytes).to_vec(),
            Self::Sha384 => sha2::Sha384::digest(bytes).to_vec(),
            Self::Sha512 => sha2::Sha512::digest(bytes).to_vec(),
            Self::Blake3 => blake3::hash(bytes).as_bytes().to_vec(),
        }
    }
    /// Hash a file incrementally (constant memory).
    pub(crate) fn hash_file(self, path: &Path) -> io::Result<(Vec<u8>, u64)> {
        let mut file = File::open(path)?;
        let mut hash = Hash::new(self);
        let size = copy_hashed(&mut file, &mut io::sink(), &mut hash)?;
        Ok((hash.finish(), size))
    }
}
pub(crate) fn hex(bytes: &[u8]) -> String {
    const HEX: &[u8] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 15) as usize] as char);
    }
    out
}
pub(crate) fn sha256(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

pub(crate) enum Hash {
    Sha1(sha1::Sha1),
    Sha256(Sha256),
    Sha384(sha2::Sha384),
    Sha512(sha2::Sha512),
    Blake3(Box<blake3::Hasher>),
}
impl Hash {
    pub(crate) fn new(algorithm: Algorithm) -> Self {
        match algorithm {
            Algorithm::Sha1 => Self::Sha1(sha1::Sha1::new()),
            Algorithm::Sha256 => Self::Sha256(Sha256::new()),
            Algorithm::Sha384 => Self::Sha384(sha2::Sha384::new()),
            Algorithm::Sha512 => Self::Sha512(sha2::Sha512::new()),
            Algorithm::Blake3 => Self::Blake3(Box::new(blake3::Hasher::new())),
        }
    }
    pub(crate) fn update(&mut self, bytes: &[u8]) {
        match self {
            Self::Sha1(h) => h.update(bytes),
            Self::Sha256(h) => h.update(bytes),
            Self::Sha384(h) => h.update(bytes),
            Self::Sha512(h) => h.update(bytes),
            Self::Blake3(h) => {
                h.update(bytes);
            }
        }
    }
    pub(crate) fn finish(self) -> Vec<u8> {
        match self {
            Self::Sha1(h) => h.finalize().to_vec(),
            Self::Sha256(h) => h.finalize().to_vec(),
            Self::Sha384(h) => h.finalize().to_vec(),
            Self::Sha512(h) => h.finalize().to_vec(),
            Self::Blake3(h) => blake3::Hasher::finalize(&h).as_bytes().to_vec(),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Checksum {
    pub(crate) algorithm: Algorithm,
    pub(crate) bytes: Vec<u8>,
}
impl Checksum {
    pub(crate) fn integrity(&self) -> String {
        format!(
            "{}-{}",
            self.algorithm.name(),
            base64::engine::general_purpose::STANDARD.encode(&self.bytes)
        )
    }
    #[cfg(test)]
    pub(crate) fn matches(&self, bytes: &[u8]) -> bool {
        self.algorithm.hash(bytes) == self.bytes
    }
}
pub(crate) struct Checksums {
    pub(crate) expected: Option<Checksum>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) deferred: Option<TypedIoError>,
}
pub(crate) fn checksums(sha: &str, integrity: &str) -> IoResult<Checksums> {
    if !sha.is_empty() && !integrity.is_empty() {
        return Err(TypedIoError::Validation(
            "sha256 and integrity are mutually exclusive",
        ));
    }
    let parsed = if !sha.is_empty() {
        if sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            let bytes = sha
                .as_bytes()
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| {
                    let digit = |b: u8| {
                        if b.is_ascii_digit() {
                            b - b'0'
                        } else {
                            b.to_ascii_lowercase() - b'a' + 10
                        }
                    };
                    (digit(pair[0]) << 4) | digit(pair[1])
                })
                .collect();
            Ok(Checksum {
                algorithm: Algorithm::Sha256,
                bytes,
            })
        } else {
            Err(TypedIoError::Validation("invalid SHA256 checksum"))
        }
    } else if !integrity.is_empty() {
        let (algorithm, data) = [
            Algorithm::Sha1,
            Algorithm::Sha256,
            Algorithm::Sha384,
            Algorithm::Sha512,
            Algorithm::Blake3,
        ]
        .into_iter()
        .find_map(|a| {
            integrity
                .strip_prefix(a.name())
                .and_then(|s| s.strip_prefix('-'))
                .map(|s| (a, s))
        })
        .ok_or(TypedIoError::Unsupported(
            "checksum algorithm (single sha1/sha256/sha384/sha512/blake3 SRI required)",
        ))?;
        // Java's basic Base64 decoder allows missing padding and nonzero unused
        // trailing bits, but rejects whitespace, extra padding and URL-safe chars.
        let engine = base64::engine::general_purpose::GeneralPurpose::new(
            &base64::alphabet::STANDARD,
            base64::engine::general_purpose::GeneralPurposeConfig::new()
                .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent)
                .with_decode_allow_trailing_bits(true),
        );
        let padding_valid = !data.contains('=') || data.len().is_multiple_of(4);
        engine
            .decode(data)
            .ok()
            .filter(|b| padding_valid && b.len() == algorithm.size())
            .map(|bytes| Checksum { algorithm, bytes })
            .ok_or(TypedIoError::Validation("invalid SRI checksum"))
    } else {
        return Ok(Checksums {
            expected: None,
            deferred: None,
        });
    };
    Ok(match parsed {
        Ok(expected) => Checksums {
            expected: Some(expected),
            deferred: None,
        },
        Err(error) => Checksums {
            expected: None,
            deferred: Some(error),
        },
    })
}

pub(crate) fn validate_url(text: &str) -> IoResult<Url> {
    if !text.is_ascii()
        || text.bytes().any(|b| {
            b <= 32
                || b == 127
                || matches!(
                    b,
                    b'\\' | b'"' | b'<' | b'>' | b'^' | b'`' | b'{' | b'|' | b'}'
                )
        })
    {
        return Err(TypedIoError::Validation("malformed URL"));
    }
    // url::Url is deliberately forgiving about percent escapes and absent //;
    // reject these rather than silently turning invalid URI text into a request.
    for (i, b) in text.bytes().enumerate() {
        if b == b'%'
            && !text
                .as_bytes()
                .get(i + 1..i + 3)
                .is_some_and(|s| s.iter().all(u8::is_ascii_hexdigit))
        {
            return Err(TypedIoError::Validation("malformed URL escape"));
        }
    }
    let url = Url::parse(text).map_err(|_| TypedIoError::Validation("malformed URL"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(TypedIoError::Unsupported("only HTTP(S) URLs are supported"));
    }
    if !text
        .split_once(':')
        .is_some_and(|(_, rest)| rest.starts_with("//"))
        || url.host_str().is_none()
    {
        return Err(TypedIoError::Validation("URL requires a host"));
    }
    let authority_has_user = text.split_once("//").is_some_and(|(_, rest)| {
        rest.split(['/', '?', '#'])
            .next()
            .is_some_and(|a| a.contains('@'))
    });
    if authority_has_user
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(TypedIoError::Unsupported("URL credentials and fragments"));
    }
    Ok(url)
}

/// The process's repository download client: one connection pool for every
/// repository rule and module extension (Bazel's HttpURLConnection keeps
/// connections alive per host the same way), so the thousands of small
/// registry tarballs of a cold fetch reuse their TLS connections instead of
/// connecting (and loading the root certificates) once per repository.
/// Built after the command's proxy environment is installed
/// (crate::download_proxy::install, once per process); a client built
/// before it is never handed out after it.
pub(crate) fn client() -> IoResult<Clients> {
    static CLIENTS: [std::sync::OnceLock<Clients>; 2] =
        [std::sync::OnceLock::new(), std::sync::OnceLock::new()];
    let slot = &CLIENTS[usize::from(crate::download_proxy::is_installed())];
    Ok(slot
        .get_or_init(|| Clients::new(|timeout| client_builder(timeout).build().ok()))
        .clone())
}
fn client_builder(connect_timeout: Duration) -> reqwest::blocking::ClientBuilder {
    // The blocking client applies `timeout` to sending the request and to
    // every individual body read: Bazel's per-read socket timeout, not a
    // whole-transfer deadline. ProxyHelper over the command's repository
    // environment (crate::download_proxy; StarlarkBaseExternalContext.java:864-873).
    crate::download_proxy::configure(Client::builder().no_proxy())
        // Truthful native identity, not the Bazel compatibility version.
        // A caller/helper User-Agent overrides this client default.
        .user_agent(concat!("bazel-rs/", env!("CARGO_PKG_VERSION")))
        .referer(false)
        .redirect(reqwest::redirect::Policy::none())
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .no_zstd()
        .connect_timeout(connect_timeout)
        .timeout(read_timeout())
        // Idle keep-alive connections are reused for a while, then closed.
        .pool_idle_timeout(POOL_IDLE_TIMEOUT)
}

/// How long an idle pooled connection stays open.
const POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

struct Encoded {
    response: Response,
}
impl Read for Encoded {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // flate2's header parser retries raw Interrupted errors. Preserve a
        // native interruption as a typed cause instead of silently retrying it.
        self.response.read(buf).map_err(|error| {
            if error.kind() == io::ErrorKind::Interrupted {
                io::Error::other(TypedIoError::Interruption)
            } else {
                error
            }
        })
    }
}

// flate2 1.1.10 stores constructor header errors until Read. An empty read
// surfaces that error (or completes a pending header) without decoding body
// bytes or checking a trailer. Do this BEFORE transfer opens the destination.
fn checked_gzip<R: Read>(reader: R) -> IoResult<flate2::read::MultiGzDecoder<R>> {
    let mut decoder = flate2::read::MultiGzDecoder::new(reader);
    decoder.read(&mut []).map_err(io_error)?;
    Ok(decoder)
}

/// Bazel's view of one failed mirror: the Java exception class and message
/// HttpDownloader reports (`Download from URL failed: class C MSG`,
/// HttpDownloader.java:217-240) and puts last in `Error downloading [...]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BazelFailure {
    pub(crate) class: &'static str,
    pub(crate) message: String,
}

pub(crate) const UNRECOVERABLE: &str =
    "com.google.devtools.build.lib.bazel.repository.downloader.UnrecoverableHttpException";
pub(crate) const IO_EXCEPTION: &str = "java.io.IOException";

impl BazelFailure {
    fn new(class: &'static str, message: impl Into<String>) -> Self {
        Self {
            class,
            message: message.into(),
        }
    }
}

/// A typed failure with Bazel's description of it.
pub(crate) struct OpenFailure {
    pub(crate) error: TypedIoError,
    pub(crate) bazel: BazelFailure,
}

impl From<TypedIoError> for OpenFailure {
    fn from(error: TypedIoError) -> Self {
        let message = match &error {
            TypedIoError::Completion(message) => message.clone(),
            other => other.to_string(),
        };
        Self {
            error,
            bazel: BazelFailure::new(IO_EXCEPTION, message),
        }
    }
}

/// HttpConnector's exception for a connection that never produced a
/// response (java:160-190, 254-290): refused connections are
/// `java.net.ConnectException`, unresolvable hosts `Unknown host: HOST`
/// (unrecoverable) and connect timeouts an IOException `Connect timed out`.
/// The native completion text keeps its stable prefix.
pub(crate) fn connection_failure(error: &reqwest::Error, url: &Url) -> OpenFailure {
    let mut refused = false;
    let mut dns = false;
    let mut source: Option<&dyn std::error::Error> = Some(error);
    while let Some(current) = source {
        if let Some(io) = current.downcast_ref::<io::Error>()
            && io.kind() == io::ErrorKind::ConnectionRefused
        {
            refused = true;
        }
        if current.to_string().starts_with("dns error") {
            dns = true;
        }
        source = current.source();
    }
    let bazel = if dns {
        BazelFailure::new(
            UNRECOVERABLE,
            format!("Unknown host: {}", url.host_str().unwrap_or("")),
        )
    } else if refused {
        BazelFailure::new("java.net.ConnectException", "Connection refused")
    } else if error.is_timeout() {
        BazelFailure::new(IO_EXCEPTION, "Connect timed out")
    } else {
        BazelFailure::new(IO_EXCEPTION, "HTTP connection failed")
    };
    let detail = if bazel.message == "HTTP connection failed" {
        String::new()
    } else {
        format!(": {}", bazel.message)
    };
    OpenFailure {
        error: TypedIoError::Completion(format!("HTTP connection failed{detail}")),
        bazel,
    }
}

#[cfg(test)]
pub(crate) fn open(client: &Clients, original: &Url) -> IoResult<Box<dyn Read>> {
    open_detailed(client, original).map_err(|failure| failure.error)
}

/// Extra request headers of `download(headers=, auth=)`
/// (StarlarkBaseExternalContext.getHeaderContents/getAuthHeaders, java:350-441).
/// `common` headers go on every request (HttpConnector.java:139-150 applies
/// the header function to each connection, redirects included); `auth`
/// headers only on a request whose URI equals the auth key (StaticCredentials
/// keyed by URI), so they are not forwarded to a redirect target.
/// Header names with their Latin-1 byte values.
pub(crate) type Headers = Vec<(String, Vec<u8>)>;

#[derive(Debug, Clone, Default)]
pub(crate) struct RequestHeaders {
    /// Names and Latin-1 byte values, in call order.
    pub(crate) common: Headers,
    pub(crate) auth: Vec<(Url, Headers)>,
}

impl RequestHeaders {
    /// HttpConnectorMultiplexer.getHeaderFunction (:133-151): the base
    /// headers, then the credentials' request metadata, built keeping the
    /// last value of a repeated name. The credentials are
    /// CredentialHelperCredentials with the static `auth` headers as fallback
    /// (BazelRepositoryModule.java:463-472): a helper that applies to `url`
    /// replaces them entirely.
    fn apply(
        &self,
        mut request: reqwest::blocking::RequestBuilder,
        url: &Url,
    ) -> reqwest::blocking::RequestBuilder {
        // Both sides are Map<String, List<String>>: a credential header name
        // replaces every base value of that name (buildKeepingLast).
        let credentials: Headers = match crate::credentials::download_credentials(url.as_str()) {
            Some(helper) => helper
                .into_iter()
                .map(|(name, value)| (name, value.into_bytes()))
                .collect(),
            None => self
                .auth
                .iter()
                .filter(|(key, _)| key == url)
                .flat_map(|(_, headers)| headers.iter().cloned())
                .collect(),
        };
        let merged = self
            .common
            .iter()
            .filter(|(name, _)| !credentials.iter().any(|(other, _)| other == name))
            .cloned()
            .chain(credentials.iter().cloned())
            .collect::<Headers>();
        for (name, value) in merged {
            // The transport owns Accept-Encoding (gzip, decoded per Bazel's
            // suffix rules); a user value would change what it must decode.
            if name.eq_ignore_ascii_case("Accept-Encoding") {
                continue;
            }
            request = request.header(name.as_str(), value.as_slice());
        }
        request
    }
}

/// [`open`] with Bazel's description of a failure.
#[cfg(test)]
pub(crate) fn open_detailed(
    client: &Clients,
    original: &Url,
) -> Result<Box<dyn Read>, OpenFailure> {
    open_with_headers(client, original, &RequestHeaders::default())
}

/// [`open_detailed`] sending `headers`.
pub(crate) fn open_with_headers(
    clients: &Clients,
    original: &Url,
    headers: &RequestHeaders,
) -> Result<Box<dyn Read>, OpenFailure> {
    open_scheduled(
        clients,
        original,
        headers,
        ConnectSchedule::new(),
        connect_attempts(),
    )
}

/// [`open_with_headers`] with `attempts` attempts on `schedule`.
fn open_scheduled(
    clients: &Clients,
    original: &Url,
    headers: &RequestHeaders,
    mut schedule: ConnectSchedule,
    attempts: u32,
) -> Result<Box<dyn Read>, OpenFailure> {
    crate::observed_fs::network_taint(|| original.to_string());
    // Only a validated 301 updates the next attempt's origin. The immutable
    // original URL still controls original-path gzip suffix suppression.
    let mut retry_origin: Option<Url> = None;
    for attempt in 0..attempts {
        let last = attempt + 1 == attempts;
        let client = clients
            .connecting_within(schedule.timeout())
            .ok_or(TypedIoError::Internal("HTTP client initialization"))?;
        let start = retry_origin.as_ref().unwrap_or(original);
        let mut current = start.clone();
        let mut redirects = 0;
        loop {
            // HttpConnector asks ProxyHelper for every connection
            // (HttpConnector.java:125-136).
            crate::download_proxy::check(&current).map_err(TypedIoError::Completion)?;
            let request = client
                .get(current.clone())
                .header("Accept-Encoding", "gzip");
            // Per URL, redirect hops included (HttpConnectorMultiplexer
            // .getHeaderFunction, :133-151): base headers, then a credential
            // helper's headers (N41) or else the static `auth` ones.
            let response = headers.apply(request, &current).send();
            let response = match response {
                Ok(response) => response,
                Err(error) => {
                    // A connection that failed or closed before any
                    // response byte (also a pooled keep-alive connection
                    // the server closed meanwhile) is tried again, on a
                    // new connection, after HttpConnector's backoff; a
                    // timeout doubles the next connect timeout instead.
                    let timed_out = error.is_timeout();
                    if timed_out {
                        schedule.timed_out();
                    }
                    if !last && retryable_request_error(&error) && schedule.wait(attempt, timed_out)
                    {
                        break;
                    }
                    return Err(connection_failure(&error, &current));
                }
            };
            let status = response.status().as_u16();
            if matches!(status, 301 | 302 | 303 | 307) {
                redirects += 1;
                if redirects == MAX_REDIRECTS {
                    // UnrecoverableHttpException (HttpConnector.java:205-208).
                    return Err(OpenFailure {
                        error: TypedIoError::Completion("Redirect loop detected".into()),
                        bazel: BazelFailure::new(UNRECOVERABLE, "Redirect loop detected"),
                    });
                }
                let location = response
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|s| s.to_str().ok())
                    .ok_or_else(|| TypedIoError::Completion("redirect without Location".into()))?;
                if !location.is_ascii()
                    || location.bytes().any(|b| b <= 32 || b == 127 || b == b'\\')
                {
                    return Err(TypedIoError::Validation("invalid redirect Location").into());
                }
                let next = current
                    .join(location)
                    .map_err(|_| TypedIoError::Validation("invalid redirect Location"))?;
                let next = validate_url(next.as_str())?;
                if current.scheme() == "https" && next.scheme() == "http" {
                    return Err(TypedIoError::Policy("HTTPS downgrade redirect").into());
                }
                if status == 301 {
                    retry_origin = Some(next.clone());
                }
                current = next;
                continue;
            }
            if !matches!(status, 200 | 206) {
                // Pinned HttpConnector: 403/408/429 and 5xx except 501/505.
                let retry = matches!(status, 403 | 408 | 429)
                    || (status >= 500 && !matches!(status, 501 | 505));
                if retry && !last && wait_before_retry(attempt) {
                    break;
                }
                // describeHttpResponse (HttpConnector.java:309-315): the
                // server's reason phrase; 404/410 are FileNotFoundException,
                // retryable codes plain IOException, others unrecoverable.
                let reason = response
                    .extensions()
                    .get::<hyper::ext::ReasonPhrase>()
                    .map(|reason| String::from_utf8_lossy(reason.as_bytes()).into_owned())
                    .or_else(|| response.status().canonical_reason().map(str::to_owned))
                    .unwrap_or_default();
                let class = if matches!(status, 404 | 410) {
                    "java.io.FileNotFoundException"
                } else if retry {
                    IO_EXCEPTION
                } else {
                    UNRECOVERABLE
                };
                return Err(OpenFailure {
                    error: TypedIoError::Completion(format!("HTTP status {status}")),
                    bazel: BazelFailure::new(class, format!("GET returned {status} {reason}")),
                });
            }
            let encoding = response
                .headers()
                .get(reqwest::header::CONTENT_ENCODING)
                .map(|s| {
                    s.to_str()
                        .map_err(|_| TypedIoError::Unsupported("content encoding"))
                })
                .transpose()?
                .unwrap_or("identity");
            if !matches!(encoding, "identity" | "gzip" | "x-gzip") {
                return Err(TypedIoError::Unsupported("content encoding").into());
            }
            let suffix = |url: &Url| {
                url.path().rsplit_once('.').is_some_and(|(_, extension)| {
                    extension.eq_ignore_ascii_case("gz") || extension.eq_ignore_ascii_case("tgz")
                })
            };
            let decompress =
                matches!(encoding, "gzip" | "x-gzip") && !suffix(original) && !suffix(&current);
            let stream = Encoded { response };
            return Ok(if decompress {
                Box::new(checked_gzip(stream)?)
            } else {
                Box::new(stream)
            });
        }
    }
    Err(TypedIoError::Internal("attempt loop exhausted").into())
}

/// Stream `reader` into `writer`, hashing every byte, in constant memory.
/// Read and write failures surface as `io::Error`s (see [`io_error`]).
pub(crate) fn copy_hashed(
    reader: &mut dyn Read,
    writer: &mut dyn Write,
    hash: &mut Hash,
) -> io::Result<u64> {
    let mut buffer = vec![0u8; BUFFER];
    let mut total = 0u64;
    loop {
        // A speculative fetch the pool stopped (crate::repository_speculation).
        if crate::repository_speculation::cancelled() {
            return Err(io::Error::other(crate::repository_speculation::CANCELLED));
        }
        let n = match reader.read(&mut buffer) {
            Ok(0) => return Ok(total),
            Ok(n) => n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                return Err(io::Error::other(TypedIoError::Interruption));
            }
            Err(error) => return Err(error),
        };
        hash.update(&buffer[..n]);
        writer.write_all(&buffer[..n])?;
        crate::progress::downloaded(n);
        total += n as u64;
    }
}

/// HashOutputStream's mismatch text (HashOutputStream.java:84-90): "Checksum
/// was %s but wanted %s", hex unless the checksum came from `integrity`.
pub(crate) fn checksum_mismatch(actual: &Checksum, expected: &Checksum, sri: bool) -> String {
    let shown = |checksum: &Checksum| {
        if sri {
            checksum.integrity()
        } else {
            hex(&checksum.bytes)
        }
    };
    format!(
        "Checksum was {} but wanted {}",
        shown(actual),
        shown(expected)
    )
}

/// Concurrent transfers of the downloader per host
/// (`--http_max_parallel_downloads`, default 8, CommonCommandOptions.java;
/// the option itself is accepted and ignored). Genuine's HttpDownloader
/// holds one process-wide semaphore of 8 (java:60-69) for one mirror
/// attempt; here the 8 are per host, under a total of
/// [`MAX_TOTAL_DOWNLOADS`]: a slow host (snapshot.debian.org answering in
/// 10–40 s) no longer holds every permit while thousands of small registry
/// tarballs from other hosts wait. Repository fetches and module extensions
/// run concurrently (crate::repository_speculation, non-blocking downloads);
/// their transfers share these permits. Scheduling only: what is
/// downloaded, and every result, is unchanged.
pub(crate) const MAX_PARALLEL_DOWNLOADS: usize = 8;

/// Concurrent transfers of all hosts together.
pub(crate) const MAX_TOTAL_DOWNLOADS: usize = 16;

/// Permits beyond the bounds only demanded transfers may take: what the
/// coordinator (or a module extension it evaluates, or a speculation it
/// waits for) needs right now never queues behind the speculative fetches
/// of repositories the build needs later (on ~/code's cold build the Go SDK
/// waited 16 s behind 3,000 speculative npm tarballs). Speculative
/// transfers stay within the bounds, and yield to a waiting demanded one.
pub(crate) const DEMANDED_RESERVE: usize = 4;

struct Permits {
    taken: usize,
    per_host: std::collections::BTreeMap<String, usize>,
    /// Demanded transfers waiting for a permit: speculative ones yield.
    demanded_waiting: usize,
}

impl Permits {
    fn available(&self, host: &str, demanded: bool) -> bool {
        let on_host = self.per_host.get(host).copied().unwrap_or(0);
        if demanded {
            self.taken < MAX_TOTAL_DOWNLOADS + DEMANDED_RESERVE
                && on_host < MAX_PARALLEL_DOWNLOADS + DEMANDED_RESERVE
        } else {
            self.taken < MAX_TOTAL_DOWNLOADS
                && on_host < MAX_PARALLEL_DOWNLOADS
                && self.demanded_waiting == 0
        }
    }
}

static PERMITS: (std::sync::Mutex<Permits>, std::sync::Condvar) = (
    std::sync::Mutex::new(Permits {
        taken: 0,
        per_host: std::collections::BTreeMap::new(),
        demanded_waiting: 0,
    }),
    std::sync::Condvar::new(),
);

/// One transfer permit of a host, released on drop.
struct DownloadPermit {
    host: String,
}

impl DownloadPermit {
    /// Wait for a permit of `url`'s host; `None` once the speculation this
    /// thread works for is cancelled while waiting.
    fn acquire(url: &Url) -> Option<Self> {
        Self::acquire_while(permit_host(url), &|| {
            !crate::repository_speculation::speculative()
        })
    }

    /// [`Self::acquire`] for a demanded (`true`) or speculative transfer.
    #[cfg(test)]
    fn acquire_as(host: &str, demanded: bool) -> Option<Self> {
        Self::acquire_while(host.to_owned(), &|| demanded)
    }

    /// Wait for a permit, `demanded()` re-checked while waiting (the
    /// coordinator may begin to wait for a speculation meanwhile).
    fn acquire_while(host: String, demanded: &dyn Fn() -> bool) -> Option<Self> {
        let (permits, freed) = &PERMITS;
        let mut state = permits
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut counted = false;
        let granted = loop {
            let demanded = demanded();
            if state.available(&host, demanded) {
                break true;
            }
            if crate::repository_speculation::cancelled() {
                break false;
            }
            if demanded && !counted {
                state.demanded_waiting += 1;
                counted = true;
            }
            state = freed
                .wait_timeout(state, std::time::Duration::from_millis(50))
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        };
        if counted {
            state.demanded_waiting -= 1;
        }
        if !granted {
            return None;
        }
        state.taken += 1;
        *state.per_host.entry(host.clone()).or_insert(0) += 1;
        Some(Self { host })
    }
}

/// The host a transfer's permit counts against (scheme and port included:
/// distinct servers).
fn permit_host(url: &Url) -> String {
    format!(
        "{}://{}:{}",
        url.scheme(),
        url.host_str().unwrap_or(""),
        url.port_or_known_default().unwrap_or(0)
    )
}

impl Drop for DownloadPermit {
    fn drop(&mut self) {
        let (permits, freed) = &PERMITS;
        let mut state = permits
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.taken -= 1;
        if let Some(count) = state.per_host.get_mut(&self.host) {
            *count -= 1;
            if *count == 0 {
                state.per_host.remove(&self.host);
            }
        }
        drop(state);
        freed.notify_all();
    }
}

/// A completed streaming download.
#[derive(Debug)]
pub(crate) struct Fetched {
    /// Bytes written.
    pub(crate) size: u64,
    /// Digest of the written bytes, in the expected checksum's algorithm, or
    /// SHA-256 when no checksum was given.
    pub(crate) checksum: Checksum,
}

/// Download the first mirror that completes into the file chosen by
/// `destination(url)` (created or truncated), hashing while writing, and
/// verify the expected checksum. A failed mirror's file is removed before the
/// next is tried; only completion failures (connection, status, stream,
/// filesystem, checksum mismatch) move on to the next mirror.
///
/// `keep_failed` leaves a failed mirror's bytes in place, as Bazel's
/// HttpDownloader does for `repository_ctx.download` (it streams into the
/// destination with `getOutputStream`, and HashInputStream reports a
/// mismatch only at end of stream, HttpDownloader.java:90-109,
/// HashInputStream.java:61-91). `on_failure` sees each failed mirror with
/// Bazel's exception class and message.
#[allow(clippy::too_many_arguments)]
pub(crate) fn fetch_to_file(
    client: &Clients,
    urls: &[Url],
    expected: Option<&Checksum>,
    sri: bool,
    headers: &RequestHeaders,
    destination: &mut dyn FnMut(&Url) -> std::path::PathBuf,
    keep_failed: bool,
    on_failure: &mut dyn FnMut(&Url, &BazelFailure),
) -> IoResult<Fetched> {
    if urls.is_empty() {
        return Err(TypedIoError::Completion("no download URLs".into()));
    }
    let algorithm = expected.map_or(Algorithm::Sha256, |checksum| checksum.algorithm);
    let mut last = TypedIoError::Completion("no mirror succeeded".into());
    // DownloadManager's rounds ([`next_round`]): every mirror again, each
    // failure reported again (HttpDownloader's warning per mirror and round).
    for round in 0.. {
        // Whether a mirror failed at the socket this round (a refused
        // connection, a body cut).
        let mut socket_failure = false;
        for url in urls {
            // HttpDownloader.downloadFromUrls (java:184-209): one of
            // `--http_max_parallel_downloads` permits per mirror attempt.
            let Some(_permit) = DownloadPermit::acquire(url) else {
                return Err(TypedIoError::Completion(
                    crate::repository_speculation::CANCELLED.into(),
                ));
            };
            // The transfer itself, permit held (BAZEL_RS_TIMING_TIMELINE).
            let _transfer = crate::timeline::span("transfer", || url.as_str().to_owned());
            let path = destination(url);
            let mut opened = false;
            let attempt = (|| -> Result<Fetched, OpenFailure> {
                let mut reader = open_with_headers(client, url, headers)?;
                opened = true;
                // Like ctx.file, replace (never write through) an existing
                // non-directory destination - a symlink or a hard-linked file -
                // only once a mirror has responded, as Bazel opens its output
                // stream only then (HttpDownloader.java:102-106).
                if std::fs::symlink_metadata(&path).is_ok_and(|metadata| !metadata.is_dir()) {
                    std::fs::remove_file(&path).map_err(io_error)?;
                }
                let mut file = OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .open(&path)
                    .map_err(|error| {
                        if error.kind() == io::ErrorKind::IsADirectory {
                            // HttpDownloader opens the output after connecting:
                            // FileOutputStream's FileNotFoundException.
                            let message = format!("{} (Is a directory)", path.display());
                            OpenFailure {
                                error: TypedIoError::Completion(message.clone()),
                                bazel: BazelFailure::new("java.io.FileNotFoundException", message),
                            }
                        } else {
                            io_error(error).into()
                        }
                    })?;
                let mut hash = Hash::new(algorithm);
                // The download's bytes in the progress display (when on).
                let _downloading = crate::progress::downloading(url.as_str());
                let size = copy_hashed(&mut *reader, &mut file, &mut hash).map_err(|error| {
                    if socket_error(&error) {
                        socket_failure = true;
                    }
                    io_error(error)
                })?;
                file.flush().map_err(io_error)?;
                let actual = Checksum {
                    algorithm,
                    bytes: hash.finish(),
                };
                if let Some(expected) = expected
                    && actual.bytes != expected.bytes
                {
                    let message = checksum_mismatch(&actual, expected, sri);
                    return Err(OpenFailure {
                        error: TypedIoError::Completion(message.clone()),
                        bazel: BazelFailure::new(UNRECOVERABLE, message),
                    });
                }
                Ok(Fetched {
                    size,
                    checksum: actual,
                })
            })();
            match attempt {
                Ok(fetched) => return Ok(fetched),
                Err(failure) => {
                    if opened && !keep_failed {
                        let _ = std::fs::remove_file(&path);
                    }
                    match failure.error {
                        TypedIoError::Completion(_) => {
                            if socket_failure_class(failure.bazel.class) {
                                socket_failure = true;
                            }
                            on_failure(url, &failure.bazel);
                            last = failure.error;
                        }
                        other => return Err(other),
                    }
                }
            }
        }
        if !socket_failure || !next_round(round) {
            break;
        }
    }
    Err(last)
}

#[cfg(test)]
pub(crate) fn trusted_client(pem: &[u8]) -> Clients {
    let certificate = reqwest::Certificate::from_pem(pem).unwrap();
    Clients::new(move |timeout| {
        client_builder(timeout)
            .tls_built_in_root_certs(false)
            .add_root_certificate(certificate.clone())
            .build()
            .ok()
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// HttpDownloader's semaphore: at most MAX_PARALLEL_DOWNLOADS transfers
    /// at once, process-wide; a waiting one proceeds when one ends.
    #[test]
    fn transfers_share_a_bounded_number_of_permits() {
        // Other tests transfer concurrently (to 127.0.0.1): this one uses
        // hosts of its own, and holds every permit it may.
        let (one, two) = ("test://permits-one:1", "test://permits-two:1");
        let mut held: Vec<DownloadPermit> = (0..MAX_PARALLEL_DOWNLOADS)
            .map(|_| DownloadPermit::acquire_as(one, false).unwrap())
            .collect();
        let waiter = |host: &'static str, demanded: bool| {
            let (sender, receiver) = std::sync::mpsc::channel();
            let thread = std::thread::spawn(move || {
                let permit = DownloadPermit::acquire_as(host, demanded);
                sender.send(()).unwrap();
                permit
            });
            (receiver, thread)
        };
        let short = std::time::Duration::from_millis(300);
        let long = std::time::Duration::from_secs(10);
        // A host's speculative transfers are bounded; another host's are not
        // held back by them.
        let (speculative, speculative_thread) = waiter(one, false);
        assert!(
            speculative.recv_timeout(short).is_err(),
            "a permit beyond the host's bound was granted"
        );
        let (other, other_thread) = waiter(two, false);
        other
            .recv_timeout(long)
            .expect("another host's transfer proceeds");
        drop(other_thread.join().unwrap());
        // A demanded transfer takes a reserve permit of the busy host.
        let (demanded, demanded_thread) = waiter(one, true);
        demanded
            .recv_timeout(long)
            .expect("a demanded transfer takes a reserve permit");
        assert!(
            speculative.recv_timeout(short).is_err(),
            "a speculative transfer took a reserve permit"
        );
        drop(demanded_thread.join().unwrap());
        held.pop();
        speculative
            .recv_timeout(long)
            .expect("a released permit is granted");
        drop(speculative_thread.join().unwrap());
    }
    /// A loopback server misbehaving on its first connection: `idle_close`
    /// answers the first request keep-alive and then closes the connection
    /// when the next request arrives on it (the reuse race of a pooled
    /// connection); otherwise it resets the first connection before
    /// answering. Every later connection answers `body` and closes. Returns
    /// the base URL and the number of connections accepted.
    pub(crate) fn flaky_keepalive_server(
        idle_close: bool,
        body: &'static [u8],
    ) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::BufRead;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let accepted = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = accepted.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let index = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::thread::spawn(move || {
                    let mut writer = stream.try_clone().unwrap();
                    let mut reader = std::io::BufReader::new(stream);
                    let read_request = |reader: &mut std::io::BufReader<std::net::TcpStream>| {
                        let mut any = false;
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                                return any;
                            }
                            any = true;
                            if line == "\r\n" {
                                return true;
                            }
                        }
                    };
                    if index == 0 && !idle_close {
                        // Reset: close with the request unread.
                        std::thread::sleep(Duration::from_millis(20));
                        drop(writer);
                        return;
                    }
                    if !read_request(&mut reader) {
                        return;
                    }
                    let close = if index == 0 {
                        ""
                    } else {
                        "Connection: close\r\n"
                    };
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n{close}\r\n",
                        body.len()
                    );
                    let _ = writer.write_all(head.as_bytes());
                    let _ = writer.write_all(body);
                    let _ = writer.flush();
                    if index == 0 {
                        // The next request on this kept-alive connection is
                        // never answered: the server closed it meanwhile.
                        read_request(&mut reader);
                    }
                });
            }
        });
        (url, accepted)
    }

    /// Bazel's HttpConnector retries a connection failure: a request on a
    /// pooled keep-alive connection the server closed meanwhile, and a
    /// connection reset before any response byte, succeed on a new
    /// connection.
    #[test]
    fn a_closed_pooled_connection_or_a_reset_is_retried_on_a_new_connection() {
        let client = client().unwrap();
        let (url, accepted) = flaky_keepalive_server(true, b"body");
        for _ in 0..2 {
            let mut reader = open(&client, &Url::parse(&format!("{url}/f")).unwrap()).unwrap();
            let mut bytes = Vec::new();
            reader.read_to_end(&mut bytes).unwrap();
            assert_eq!(bytes, b"body");
        }
        assert_eq!(accepted.load(std::sync::atomic::Ordering::SeqCst), 2);
        let (url, accepted) = flaky_keepalive_server(false, b"body");
        let mut reader = open(&client, &Url::parse(&format!("{url}/f")).unwrap()).unwrap();
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"body");
        assert!(accepted.load(std::sync::atomic::Ordering::SeqCst) >= 2);
    }

    /// HttpConnector's connect timeouts over its 8 attempts on a host that
    /// never answers (java:59-60, 124, 264-269): 1 s doubling to 10 s, 55 s.
    #[test]
    fn the_connect_timeout_starts_at_one_second_and_doubles_to_ten() {
        let mut schedule = ConnectSchedule::new();
        let mut timeouts = Vec::new();
        for _ in 0..connect_attempts() {
            timeouts.push(schedule.timeout().as_secs());
            schedule.timed_out();
        }
        assert_eq!(timeouts, [1, 2, 4, 8, 10, 10, 10, 10]);
        assert_eq!(timeouts.iter().sum::<u64>(), 55);
    }

    /// A loopback listener whose accept queue is full: the kernel drops
    /// every further SYN, so a connect neither succeeds nor is refused
    /// until the client's timeout (a host that never answers, without the
    /// network). Keep the returned sockets alive while connecting. Linux
    /// only: macOS's TCP stack answers or resets past a full accept queue.
    #[cfg(target_os = "linux")]
    pub(crate) fn blackhole() -> (Url, std::net::TcpListener, Vec<std::net::TcpStream>) {
        use std::os::fd::AsRawFd;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        // std listens with a large backlog; listening again with backlog 0
        // (Linux adjusts it) queues one connection, which is never accepted.
        #[allow(unsafe_code)]
        // SAFETY: `listen` on a socket this function owns.
        let relisten = unsafe { libc::listen(listener.as_raw_fd(), 0) };
        assert_eq!(relisten, 0);
        let address = listener.local_addr().unwrap();
        let mut fillers = Vec::new();
        while fillers.len() < 16 {
            match std::net::TcpStream::connect_timeout(&address, Duration::from_millis(200)) {
                Ok(stream) => fillers.push(stream),
                Err(error) if error.kind() == io::ErrorKind::TimedOut => break,
                Err(error) => panic!("{error}"),
            }
        }
        assert!(fillers.len() < 16, "the accept queue never filled");
        (
            Url::parse(&format!("http://{address}/f")).unwrap(),
            listener,
            fillers,
        )
    }

    /// Against a host that never answers, each attempt waits its scheduled
    /// connect timeout (doubling, capped) and the next follows at once:
    /// 100 + 200 + 400 + 800 + 800 ms here, where a fixed maximum would
    /// take 4 s; the failure is Bazel's "Connect timed out".
    #[cfg(target_os = "linux")]
    #[test]
    fn a_host_that_never_answers_is_given_up_on_after_the_doubling_timeouts() {
        let (url, _listener, _fillers) = blackhole();
        let started = std::time::Instant::now();
        let failure = open_scheduled(
            &client().unwrap(),
            &url,
            &RequestHeaders::default(),
            ConnectSchedule::between(Duration::from_millis(100), Duration::from_millis(800)),
            5,
        )
        .err()
        .expect("a connect timeout");
        let elapsed = started.elapsed();
        assert_eq!(
            failure.bazel,
            BazelFailure::new(IO_EXCEPTION, "Connect timed out")
        );
        assert!(
            elapsed >= Duration::from_millis(2300) && elapsed < Duration::from_millis(3800),
            "{elapsed:?}"
        );
    }

    use crate::extension_io::tests::{Server, header_values, response};
    use std::cell::RefCell;
    use std::rc::Rc;

    #[test]
    fn user_agent_default_and_case_insensitive_overrides_are_single_wire_values() {
        for name in [
            None,
            Some("User-Agent"),
            Some("user-agent"),
            Some("uSeR-aGeNt"),
        ] {
            let server = Server::new(vec![response(200, b"body", "")]);
            let headers = RequestHeaders {
                common: name
                    .map(|name| vec![(name.to_owned(), b"fixture-client/1".to_vec())])
                    .unwrap_or_default(),
                ..Default::default()
            };
            let mut reader = open_with_headers(
                &client().unwrap(),
                &Url::parse(&server.url).unwrap(),
                &headers,
            )
            .map_err(|failure| failure.error)
            .unwrap();
            let mut body = Vec::new();
            reader.read_to_end(&mut body).unwrap();
            assert_eq!(body, b"body");
            // Reqwest inserts client defaults when sending, not building a Request.
            let requests = server.requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            assert_eq!(
                header_values(&requests[0], "User-Agent"),
                [if name.is_some() {
                    "fixture-client/1"
                } else {
                    concat!("bazel-rs/", env!("CARGO_PKG_VERSION"))
                }]
            );
        }
    }

    #[test]
    fn user_agent_survives_mirror_redirect_and_retry_without_leaking_url_auth() {
        for custom in [false, true] {
            let target = Server::new(vec![
                response(503, b"", ""),
                response(200, b"mirror body", ""),
            ]);
            let location = format!("Location: {}/final\r\n", target.url);
            let origin = Server::new(vec![
                response(404, b"", ""),
                response(302, b"", &location),
                response(302, b"", &location),
            ]);
            let urls = [
                Url::parse(&format!("{}/missing", origin.url)).unwrap(),
                Url::parse(&format!("{}/redirect", origin.url)).unwrap(),
            ];
            let headers = RequestHeaders {
                common: if custom {
                    vec![("uSeR-aGeNt".to_owned(), b"fixture-client/1".to_vec())]
                } else {
                    Vec::new()
                },
                auth: urls
                    .iter()
                    .map(|url| {
                        (
                            url.clone(),
                            vec![
                                ("Authorization".to_owned(), b"Bearer scoped".to_vec()),
                                ("X-Token".to_owned(), b"scoped".to_vec()),
                            ],
                        )
                    })
                    .collect(),
            };
            let directory = tempfile::tempdir().unwrap();
            let output = directory.path().join("download");
            let mut failures = Vec::new();
            let fetched = fetch_to_file(
                &client().unwrap(),
                &urls,
                None,
                false,
                &headers,
                &mut |_| output.clone(),
                false,
                &mut |url, _| failures.push(url.clone()),
            )
            .unwrap();
            assert_eq!(failures, [urls[0].clone()]);
            assert_eq!(fetched.size, 11);
            assert_eq!(std::fs::read(output).unwrap(), b"mirror body");
            let origins = origin.requests.lock().unwrap();
            let targets = target.requests.lock().unwrap();
            assert_eq!(
                origins
                    .iter()
                    .map(|r| r.split_whitespace().nth(1).unwrap())
                    .collect::<Vec<_>>(),
                ["/missing", "/redirect", "/redirect"]
            );
            assert_eq!(targets.len(), 2);
            for request in origins.iter().chain(targets.iter()) {
                assert_eq!(
                    header_values(request, "User-Agent"),
                    [if custom {
                        "fixture-client/1"
                    } else {
                        concat!("bazel-rs/", env!("CARGO_PKG_VERSION"))
                    }]
                );
            }
            for request in origins.iter() {
                assert_eq!(header_values(request, "Authorization"), ["Bearer scoped"]);
                assert_eq!(header_values(request, "X-Token"), ["scoped"]);
            }
            for request in targets.iter() {
                assert!(request.starts_with("GET /final HTTP/1.1\r\n"));
                assert!(header_values(request, "Authorization").is_empty());
                assert!(header_values(request, "X-Token").is_empty());
            }
        }
    }

    #[derive(Default, Debug)]
    pub(crate) struct ReadTrace {
        pub requests: Vec<usize>,
        pub returned: usize,
    }

    #[derive(Debug)]
    pub(crate) struct Metered<R> {
        inner: R,
        trace: Rc<RefCell<ReadTrace>>,
        max_chunk: usize,
        fault: Option<(usize, TypedIoError)>,
    }
    impl<R> Metered<R> {
        pub(crate) fn new(inner: R) -> (Self, Rc<RefCell<ReadTrace>>) {
            let trace = Rc::new(RefCell::new(ReadTrace::default()));
            (
                Self {
                    inner,
                    trace: trace.clone(),
                    max_chunk: usize::MAX,
                    fault: None,
                },
                trace,
            )
        }
        fn with_chunks(mut self, size: usize) -> Self {
            self.max_chunk = size;
            self
        }
        fn with_fault(mut self, after: usize, error: TypedIoError) -> Self {
            self.fault = Some((after, error));
            self
        }
    }
    impl<R: Read> Read for Metered<R> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.trace.borrow_mut().requests.push(buffer.len());
            if let Some((after, error)) = &self.fault
                && self.trace.borrow().returned >= *after
            {
                return Err(io::Error::other(error.clone()));
            }
            let bound = buffer.len().min(self.max_chunk);
            let n = self.inner.read(&mut buffer[..bound])?;
            self.trace.borrow_mut().returned += n;
            Ok(n)
        }
    }
    pub(crate) fn gzip_bytes(body: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(body).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn first_gzip_header_validation_never_requests_decoded_body_and_preserves_typed_errors() {
        let header = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 255];
        for error in [
            TypedIoError::Validation("header budget"),
            TypedIoError::Policy("header policy"),
            TypedIoError::Interruption,
        ] {
            let (reader, trace) = Metered::new(std::io::Cursor::new(header.clone()));
            let reader = reader.with_chunks(10).with_fault(10, error.clone());
            let mut decoder = checked_gzip(reader).unwrap();
            assert!(decoder.header().is_some());
            assert_eq!(trace.borrow().returned, 10);
            assert_eq!(
                trace.borrow().requests.len(),
                1,
                "body requested during admission"
            );
            assert_eq!(io_error(decoder.read(&mut [0; 1]).unwrap_err()), error);

            let (reader, trace) = Metered::new(std::io::Cursor::new(header.clone()));
            let returned = checked_gzip(reader.with_fault(0, error.clone())).unwrap_err();
            assert_eq!(returned, error);
            assert_eq!(trace.borrow().returned, 0);
        }
    }

    #[test]
    fn malformed_gzip_headers_fail_admission_but_valid_header_with_bad_body_does_not() {
        let header = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 255];
        let mut bad = vec![vec![], b"invalid header".to_vec(), header[..9].to_vec()];
        for (index, byte) in [(2, 7), (3, 0x80)] {
            let mut bytes = header.clone();
            bytes[index] = byte;
            bad.push(bytes);
        }
        for flag in [4, 8, 16, 2] {
            let mut bytes = header.clone();
            bytes[3] = flag;
            bytes.extend_from_slice(if flag == 4 { &[5, 0, 1, 2] } else { &[1] });
            bad.push(bytes);
        }
        let mut bad_crc = header.clone();
        bad_crc[3] = 2;
        bad_crc.extend_from_slice(&[0, 0]);
        bad.push(bad_crc);
        for bytes in bad {
            assert!(matches!(
                checked_gzip(std::io::Cursor::new(bytes)),
                Err(TypedIoError::Completion(_))
            ));
        }
        let mut valid_header_bad_body = header;
        valid_header_bad_body.push(7); // Reserved deflate block type, AFTER a valid gzip header.
        let mut decoder = checked_gzip(std::io::Cursor::new(valid_header_bad_body)).unwrap();
        assert!(matches!(
            io_error(decoder.read(&mut [0; 1]).unwrap_err()),
            TypedIoError::Completion(_)
        ));
    }

    #[test]
    fn permanent_redirect_retry_origin_is_distinct_from_initial_gzip_url() {
        for status in [301, 302, 303, 307] {
            let body = b"redirect bytes";
            let gzip = gzip_bytes(body);
            let mut responses = vec![
                response(status, b"", "Location: /final?y=2\r\n"),
                response(503, b"", ""),
            ];
            if status != 301 {
                responses.push(response(status, b"", "Location: /final?y=2\r\n"));
            }
            responses.push(response(200, &gzip, "Content-Encoding: gzip\r\n"));
            let server = Server::new(responses);
            let initial = Url::parse(&format!("{}/start.GZ?x=1", server.url)).unwrap();
            let mut reader = open(&client().unwrap(), &initial).unwrap();
            let mut result = Vec::new();
            reader.read_to_end(&mut result).unwrap();
            assert_eq!(
                result, gzip,
                "immutable original suffix was lost, status {status}"
            );
            let requests = server.requests.lock().unwrap();
            let paths: Vec<_> = requests
                .iter()
                .map(|r| r.split_whitespace().nth(1).unwrap())
                .collect();
            assert_eq!(
                paths,
                if status == 301 {
                    vec!["/start.GZ?x=1", "/final?y=2", "/final?y=2"]
                } else {
                    vec!["/start.GZ?x=1", "/final?y=2", "/start.GZ?x=1", "/final?y=2"]
                }
            );
        }
        let server = Server::new(vec![
            response(301, b"", "Location: /stable\r\n"),
            response(302, b"", "Location: /temporary\r\n"),
            response(503, b"", ""),
            response(302, b"", "Location: /temporary\r\n"),
            response(200, b"body", ""),
        ]);
        let mut reader = open(
            &client().unwrap(),
            &Url::parse(&format!("{}/start", server.url)).unwrap(),
        )
        .unwrap();
        let mut result = Vec::new();
        reader.read_to_end(&mut result).unwrap();
        assert_eq!(result, b"body");
        let requests = server.requests.lock().unwrap();
        assert_eq!(
            requests
                .iter()
                .map(|r| r.split_whitespace().nth(1).unwrap())
                .collect::<Vec<_>>(),
            ["/start", "/stable", "/temporary", "/stable", "/temporary"]
        );
    }

    #[test]
    fn checksum_grammar_five_algorithms_padding_case_and_delayed_invalid() {
        for algorithm in [
            Algorithm::Sha1,
            Algorithm::Sha256,
            Algorithm::Sha384,
            Algorithm::Sha512,
            Algorithm::Blake3,
        ] {
            let checksum = Checksum {
                algorithm,
                bytes: algorithm.hash(b"fixture"),
            };
            for text in [
                checksum.integrity(),
                checksum.integrity().trim_end_matches('=').to_owned(),
            ] {
                let parsed = checksums("", &text).unwrap();
                assert!(parsed.deferred.is_none());
                assert!(parsed.expected.unwrap().matches(b"fixture"));
            }
            for bad in [
                format!("{} ", checksum.integrity()),
                format!("{}=", checksum.integrity()),
                format!("{} {}", checksum.integrity(), checksum.integrity()),
                format!("{}-AAAA", algorithm.name()),
            ] {
                assert!(checksums("", &bad).unwrap().deferred.is_some(), "{bad}");
            }
        }
        let sha = sha256(b"fixture");
        assert!(
            checksums(&sha.to_uppercase(), "")
                .unwrap()
                .expected
                .unwrap()
                .matches(b"fixture")
        );
        assert!(checksums("bad", "").unwrap().deferred.is_some());
        assert!(matches!(
            checksums(&sha, "sha256-AAAA"),
            Err(TypedIoError::Validation(_))
        ));
        for text in ["SHA256-AAAA", "sha-256-AAAA", "md5-AAAA", " sha256-AAAA"] {
            assert!(matches!(
                checksums("", text),
                Err(TypedIoError::Unsupported(_))
            ));
        }
    }

    #[test]
    fn typed_error_boundary_maps_os_resource_failures_to_completion() {
        assert_eq!(
            io_error(io::Error::new(io::ErrorKind::Interrupted, "fixture")),
            TypedIoError::Interruption
        );
        assert_eq!(
            io_error(io::Error::other(TypedIoError::Policy("fixture"))),
            TypedIoError::Policy("fixture")
        );
        assert!(matches!(
            io_error(io::Error::other("Resource is not a classification")),
            TypedIoError::Completion(_)
        ));
        // ENOSPC is a real resource failure: Bazel's IOException reason text,
        // a completion failure like any other download I/O error.
        assert_eq!(
            io_error(io::Error::from_raw_os_error(28)),
            TypedIoError::Completion("No space left on device".into())
        );
    }

    #[test]
    fn redirect_loop_is_bazels_forty_redirect_completion_and_no_implicit_decode() {
        for status in [301, 302] {
            let server = Server::new(
                (0..41)
                    .map(|_| response(status, b"", "Location: /loop\r\n"))
                    .collect(),
            );
            let result = open(&client().unwrap(), &Url::parse(&server.url).unwrap());
            assert_eq!(
                result.err(),
                Some(TypedIoError::Completion("Redirect loop detected".into()))
            );
            // `++redirects == MAX_REDIRECTS` throws on the 40th redirect.
            assert_eq!(server.count(), 40);
        }
        let server = Server::new(vec![response(200, b"raw", "Content-Encoding: br\r\n")]);
        let result = open(&client().unwrap(), &Url::parse(&server.url).unwrap());
        assert!(matches!(result, Err(TypedIoError::Unsupported(_))));
    }

    /// DownloadManager retries a download whose body was cut at the socket
    /// (ContentLengthMismatchException / SocketException); a checksum
    /// mismatch is not retried.
    #[test]
    fn a_body_cut_at_the_socket_is_downloaded_again() {
        let server = Server::new(vec![
            b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nshort".to_vec(),
            response(200, b"0123456789", ""),
        ]);
        let directory = tempfile::tempdir().unwrap();
        let urls = [Url::parse(&format!("{}/file", server.url)).unwrap()];
        let mut failures = Vec::new();
        let fetched = fetch_to_file(
            &client().unwrap(),
            &urls,
            None,
            false,
            &RequestHeaders::default(),
            &mut |_| directory.path().join("file"),
            false,
            &mut |url, failure| failures.push((url.clone(), failure.clone())),
        )
        .unwrap();
        assert_eq!(fetched.size, 10);
        assert_eq!(
            std::fs::read(directory.path().join("file")).unwrap(),
            b"0123456789"
        );
        assert_eq!(failures.len(), 1, "the cut transfer is reported once");
    }

    #[test]
    fn streaming_fetch_hashes_while_writing_and_has_no_size_cap() {
        // 40 MiB: above every former module/repository I/O cap (8, 16, 32 MiB).
        let body: Vec<u8> = (0..40 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
        let digest = Algorithm::Sha256.hash(&body);
        let server = Server::new(vec![response(200, b"wrong", ""), response(200, &body, "")]);
        let directory = tempfile::tempdir().unwrap();
        let expected = Checksum {
            algorithm: Algorithm::Sha256,
            bytes: digest.clone(),
        };
        let urls = [
            Url::parse(&format!("{}/first", server.url)).unwrap(),
            Url::parse(&format!("{}/second", server.url)).unwrap(),
        ];
        let mut targets = Vec::new();
        let mut failures = Vec::new();
        let fetched = fetch_to_file(
            &client().unwrap(),
            &urls,
            Some(&expected),
            false,
            &RequestHeaders::default(),
            &mut |url| {
                let path = directory.path().join(url.path().trim_start_matches('/'));
                targets.push(path.clone());
                path
            },
            false,
            &mut |url, failure| failures.push((url.clone(), failure.clone())),
        )
        .unwrap();
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].0, urls[0]);
        assert_eq!(failures[0].1.class, UNRECOVERABLE);
        assert!(failures[0].1.message.starts_with("Checksum was "));
        // The second mirror produced the bytes (its file holds them below).
        assert_eq!(fetched.size, body.len() as u64);
        assert_eq!(fetched.checksum.bytes, digest);
        assert!(!targets[0].exists(), "failed mirror file must be removed");
        assert_eq!(
            Algorithm::Sha256.hash_file(&targets[1]).unwrap(),
            (digest, body.len() as u64)
        );
        let server = Server::new(vec![response(200, b"other", "")]);
        let error = fetch_to_file(
            &client().unwrap(),
            &[Url::parse(&server.url).unwrap()],
            Some(&expected),
            true,
            &RequestHeaders::default(),
            &mut |_| directory.path().join("mismatch"),
            false,
            &mut |_, _| {},
        )
        .unwrap_err();
        assert_eq!(
            error,
            TypedIoError::Completion(format!(
                "Checksum was {} but wanted {}",
                Checksum {
                    algorithm: Algorithm::Sha256,
                    bytes: Algorithm::Sha256.hash(b"other")
                }
                .integrity(),
                expected.integrity()
            ))
        );
        assert!(!directory.path().join("mismatch").exists());
        // keep_failed (repository_ctx.download): the mismatching bytes stay,
        // like Bazel's HttpDownloader writing straight to the destination.
        let server = Server::new(vec![response(200, b"other", "")]);
        fetch_to_file(
            &client().unwrap(),
            &[Url::parse(&server.url).unwrap()],
            Some(&expected),
            false,
            &RequestHeaders::default(),
            &mut |_| directory.path().join("kept"),
            true,
            &mut |_, _| {},
        )
        .unwrap_err();
        assert_eq!(
            std::fs::read(directory.path().join("kept")).unwrap(),
            b"other"
        );
    }

    /// A loopback port nothing listens on and nothing CAN listen on while
    /// the returned sockets live. Binding port 0 and dropping the listener
    /// (the old recipe) freed the port at once: any other test server binding
    /// port 0 could get it, and the "refused" request then reached that
    /// server, failed this test (a status instead of a refusal, or a reset)
    /// and consumed a response the other test expected. Here the port is the
    /// local end of an established connection: its socket has no
    /// SO_REUSEADDR, so the kernel refuses every bind of the port (explicit or
    /// port 0) while it lives, and a SYN to it finds no listener (RST, i.e.
    /// ECONNREFUSED). The peer listener must stay open too, or it would reset
    /// the connection and release the port.
    #[cfg(target_os = "linux")]
    fn refused_port() -> ((std::net::TcpListener, std::net::TcpStream), u16) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let stream = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let port = stream.local_addr().unwrap().port();
        assert_eq!(
            std::net::TcpListener::bind(("127.0.0.1", port))
                .unwrap_err()
                .kind(),
            io::ErrorKind::AddrInUse
        );
        ((listener, stream), port)
    }

    /// B100: a refused connection (java.net.ConnectException) makes
    /// DownloadManager try the whole download again
    /// `--experimental_repository_downloader_retries` (5) more times, every
    /// mirror in every round, each failure reported; so does a round in
    /// which one mirror was refused and another answered 404 (the
    /// aggregated failure's suppressed causes count); a 404 alone is final.
    /// (Linux only: refused_port.)
    #[cfg(target_os = "linux")]
    #[test]
    fn refused_connections_make_the_whole_download_try_again() {
        let (_held, port) = refused_port();
        let refused = Url::parse(&format!("http://127.0.0.1:{port}/f")).unwrap();
        let rounds = DOWNLOAD_RETRIES as usize + 1;
        for (missing_mirror, refused_mirror, reports) in [
            (false, true, rounds),
            (true, true, 2 * rounds),
            (true, false, 1),
        ] {
            let server = Server::new((0..rounds).map(|_| response(404, b"", "")).collect());
            let mut urls = Vec::new();
            if refused_mirror {
                urls.push(refused.clone());
            }
            if missing_mirror {
                urls.push(Url::parse(&format!("{}/missing", server.url)).unwrap());
            }
            let directory = tempfile::tempdir().unwrap();
            let mut failures = Vec::new();
            let error = fetch_to_file(
                &client().unwrap(),
                &urls,
                None,
                false,
                &RequestHeaders::default(),
                &mut |_| directory.path().join("f"),
                false,
                &mut |url, failure| failures.push((url.clone(), failure.class)),
            )
            .unwrap_err();
            assert_eq!(failures.len(), reports, "{urls:?}");
            // Every round tries the mirrors in order.
            for (index, (url, class)) in failures.iter().enumerate() {
                assert_eq!(*url, urls[index % urls.len()]);
                assert_eq!(
                    *class,
                    if *url == refused {
                        "java.net.ConnectException"
                    } else {
                        "java.io.FileNotFoundException"
                    }
                );
            }
            // The last round's last mirror's failure is the error.
            let last = if missing_mirror {
                "HTTP status 404"
            } else {
                "HTTP connection failed: Connection refused"
            };
            assert_eq!(error, TypedIoError::Completion(last.into()));
        }
    }

    // Linux only: Linux's refusal to bind a port held by a connected socket.
    #[cfg(target_os = "linux")]
    #[test]
    fn bazel_failure_classes_and_messages_for_status_and_connection_errors() {
        let server = Server::new(
            vec![
                b"HTTP/1.1 404 File not found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_vec(),
            ]
            .into_iter()
            // HttpConnector tries a 500 MAX_ATTEMPTS times.
            .chain((0..connect_attempts()).map(|_| response(500, b"", "")))
            .chain([response(418, b"", "")])
            .collect(),
        );
        let failure = |path: &str| {
            open_detailed(
                &client().unwrap(),
                &Url::parse(&format!("{}{path}", server.url)).unwrap(),
            )
            .err()
            .unwrap()
        };
        let missing = failure("/missing");
        assert_eq!(
            missing.error,
            TypedIoError::Completion("HTTP status 404".into())
        );
        assert_eq!(
            missing.bazel,
            BazelFailure::new(
                "java.io.FileNotFoundException",
                "GET returned 404 File not found"
            )
        );
        assert_eq!(
            failure("/flaky").bazel,
            BazelFailure::new(IO_EXCEPTION, "GET returned 500 Fixture")
        );
        assert_eq!(
            failure("/teapot").bazel,
            BazelFailure::new(UNRECOVERABLE, "GET returned 418 Fixture")
        );
        // A closed port: java.net.ConnectException "Connection refused".
        let (_held, port) = refused_port();
        let refused = open_detailed(
            &client().unwrap(),
            &Url::parse(&format!("http://127.0.0.1:{port}/x")).unwrap(),
        )
        .err()
        .unwrap();
        assert_eq!(
            refused.error,
            TypedIoError::Completion("HTTP connection failed: Connection refused".into())
        );
        assert_eq!(
            refused.bazel,
            BazelFailure::new("java.net.ConnectException", "Connection refused")
        );
    }
}
