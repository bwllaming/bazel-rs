//! Verified archive repositories. This is not repository-rule execution.
//!
//! Source archives stream from the network (or `file://`) into a temporary
//! file inside the content-addressed download cache while being hashed, are
//! verified, and are published by atomic rename (`downloads/<algo>/<hex>`).
//! Extraction then streams from that blob. There are no artificial download
//! or overlay size caps.
//!
//! Registry metadata is freshly fetched under the explicit lockfile-off profile.
//! Download blobs are reused only after checking their descriptor-provided SRI.
//! Extracted trees are private staged publications with a checked file manifest.
//! The cache and its ancestors must be trusted against concurrent hostile mutation,
//! as must local execution generally; this is not a filesystem security sandbox.
use crate::extension_download::{Algorithm, Hash};
use crate::patch_inputs::LocalPatchPlan;
use crate::registry::{self, Registry};
use base64::Engine;
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};

const FORMAT: &str = "native-repository-v2";

#[derive(Debug)]
struct Integrity {
    algorithm: String,
    digest: Vec<u8>,
}

impl Integrity {
    fn parse(value: &str) -> Result<Self, String> {
        let (algorithm, text) = value
            .split_once('-')
            .ok_or("invalid archive integrity: expected algorithm-base64")?;
        let length = match algorithm {
            "sha1" => 20,
            "sha256" | "blake3" => 32,
            "sha384" => 48,
            "sha512" => 64,
            _ => return Err(format!("unsupported integrity algorithm {algorithm:?}")),
        };
        let decoder = base64::engine::GeneralPurpose::new(
            &base64::alphabet::STANDARD,
            base64::engine::GeneralPurposeConfig::new()
                .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent),
        );
        let digest = decoder
            .decode(text)
            .map_err(|e| format!("invalid integrity base64: {e}"))?;
        if digest.len() != length {
            return Err(format!(
                "invalid {algorithm} integrity length: expected {length} bytes"
            ));
        }
        Ok(Self {
            algorithm: algorithm.into(),
            digest,
        })
    }

    fn kind(&self) -> Algorithm {
        match self.algorithm.as_str() {
            "sha1" => Algorithm::Sha1,
            "sha256" => Algorithm::Sha256,
            "sha384" => Algorithm::Sha384,
            "sha512" => Algorithm::Sha512,
            "blake3" => Algorithm::Blake3,
            _ => unreachable!("validated integrity algorithm"),
        }
    }

    #[cfg(test)]
    fn verify(&self, bytes: &[u8]) -> Result<(), String> {
        self.check(self.kind().hash(bytes))
    }

    /// Verify a file, hashing it incrementally (constant memory).
    fn verify_file(&self, path: &Path) -> Result<(), String> {
        let (digest, _) = self
            .kind()
            .hash_file(path)
            .map_err(|e| format!("cannot hash {}: {e}", path.display()))?;
        self.check(digest)
    }

    fn check(&self, actual: Vec<u8>) -> Result<(), String> {
        if actual != self.digest {
            return Err(format!(
                "{} integrity mismatch: expected {}, got {}",
                self.algorithm,
                hex(&self.digest),
                hex(&actual)
            ));
        }
        Ok(())
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn string<'a>(object: &'a Map<String, Value>, key: &str) -> Result<&'a str, String> {
    object
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("archive source requires nonempty string {key}"))
}

/// Materialize an archive without local override transformations.
pub fn materialize(
    registry: &Registry,
    name: &str,
    version: &str,
    module_file: &[u8],
    source: &Map<String, Value>,
    cache: &Path,
) -> Result<PathBuf, String> {
    materialize_with_patches(
        registry,
        name,
        version,
        module_file,
        source,
        cache,
        &LocalPatchPlan::default(),
    )
}

/// `module_file` is ORIGINAL registry content, not the patched discovery input.
pub fn materialize_with_patches(
    registry: &Registry,
    name: &str,
    version: &str,
    module_file: &[u8],
    source: &Map<String, Value>,
    cache: &Path,
    local_patches: &LocalPatchPlan,
) -> Result<PathBuf, String> {
    materialize_with_download_policy(
        registry,
        name,
        version,
        module_file,
        source,
        cache,
        local_patches,
        true,
    )
}

/// Apply repository download policy only to archive, overlay and patch acquisition.
/// Metadata/configuration reads and verified cache reuse are unaffected. Existing
/// library entrypoints retain enabled-by-default behavior.
#[allow(clippy::too_many_arguments)]
pub fn materialize_with_download_policy(
    registry: &Registry,
    name: &str,
    version: &str,
    module_file: &[u8],
    source: &Map<String, Value>,
    cache: &Path,
    local_patches: &LocalPatchPlan,
    downloads_enabled: bool,
) -> Result<PathBuf, String> {
    materialize_with_registry_config(
        registry,
        name,
        version,
        module_file,
        source,
        cache,
        local_patches,
        downloads_enabled,
        registry.read_object("bazel_registry.json")?,
    )
}

/// [`materialize_with_download_policy`] with a bazel_registry.json already
/// read through the invocation's registry session.
#[allow(clippy::too_many_arguments)]
pub fn materialize_with_registry_config(
    registry: &Registry,
    name: &str,
    version: &str,
    module_file: &[u8],
    source: &Map<String, Value>,
    cache: &Path,
    local_patches: &LocalPatchPlan,
    downloads_enabled: bool,
    config: Option<Map<String, Value>>,
) -> Result<PathBuf, String> {
    materialize_registry(
        registry,
        name,
        version,
        module_file,
        source,
        cache,
        local_patches,
        downloads_enabled,
        config,
        false,
        false,
    )
}

/// Trees this process published ahead of their sequential demand
/// (crate::module_root_warm), with what that cold materialization observed
/// for the analysis snapshot (the download, the taint): the demand finds
/// the tree its own materialization would have published and replays those
/// observations instead of the reuse check — so what it records does not
/// depend on whether a warm-up got there first. One entry per published
/// tree, consumed by the demand (under the tree's lock).
#[allow(clippy::type_complexity)]
static WARMED: std::sync::Mutex<
    BTreeMap<PathBuf, Option<std::sync::Arc<crate::observed_fs::Captured>>>,
> = std::sync::Mutex::new(BTreeMap::new());

/// [`materialize_with_registry_config`] ahead of the sequential demand
/// (crate::module_root_warm): publishes the tree into the store when it is
/// missing and remembers that this process did ([`WARMED`]); reuses a
/// valid tree like the demand would. Observes nothing for the analysis
/// snapshot (the caller discards it).
#[allow(clippy::too_many_arguments)]
pub(crate) fn warm_with_registry_config(
    registry: &Registry,
    name: &str,
    version: &str,
    module_file: &[u8],
    source: &Map<String, Value>,
    cache: &Path,
    local_patches: &LocalPatchPlan,
    downloads_enabled: bool,
    config: Option<Map<String, Value>>,
) -> Result<PathBuf, String> {
    materialize_registry(
        registry,
        name,
        version,
        module_file,
        source,
        cache,
        local_patches,
        downloads_enabled,
        config,
        true,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
fn materialize_registry(
    registry: &Registry,
    name: &str,
    version: &str,
    module_file: &[u8],
    source: &Map<String, Value>,
    cache: &Path,
    local_patches: &LocalPatchPlan,
    downloads_enabled: bool,
    config: Option<Map<String, Value>>,
    warming: bool,
    proof: bool,
) -> Result<PathBuf, String> {
    local_patches.validate_materialization()?;
    for key in source.keys() {
        if !matches!(
            key.as_str(),
            "type"
                | "url"
                | "mirror_urls"
                | "integrity"
                | "strip_prefix"
                | "archive_type"
                | "overlay"
                | "patches"
                | "patch_strip"
                // BCR documentation metadata is ignored by Bazel's archive
                // deserializer for every JSON value, never parsed or fetched.
                | "docs_url"
        ) {
            return Err(format!("unsupported archive source field {key:?}"));
        }
    }
    let patches = match source.get("patches") {
        None => Map::new(),
        Some(Value::Object(value)) => value.clone(),
        _ => return Err("archive patches must be an object".into()),
    };
    let patch_strip = match source.get("patch_strip") {
        None => 0,
        Some(value) => usize::try_from(
            value
                .as_u64()
                .ok_or("archive patch_strip must be a nonnegative integer")?,
        )
        .map_err(|_| "archive patch_strip is too large")?,
    };
    let url = string(source, "url")?;
    let integrity = Integrity::parse(string(source, "integrity")?)?;
    let prefix = match source.get("strip_prefix") {
        None => "",
        Some(Value::String(s)) => s,
        _ => return Err("archive strip_prefix must be a string".into()),
    };
    let archive_type = archive_type(source, url)?;
    let overlays = match source.get("overlay") {
        None => Map::new(),
        Some(Value::Object(o)) => o.clone(),
        _ => return Err("archive overlay must be an object".into()),
    };
    // Validate all transformations before downloading or writing anything.
    for (path, value) in &overlays {
        relative_path(path)?;
        Integrity::parse(value.as_str().ok_or("overlay integrity must be a string")?)?;
    }
    for (path, value) in &patches {
        relative_path(path).map_err(|e| format!("unsafe registry patch path: {e}"))?;
        Integrity::parse(value.as_str().ok_or("patch integrity must be a string")?)?;
    }
    let mut urls = Vec::new();
    let mut registry_mirrors = Vec::new();
    if let Some(config) = &config
        && let Some(mirrors) = config.get("mirrors")
    {
        for mirror in mirrors
            .as_array()
            .ok_or("registry mirrors must be an array")?
        {
            registry_mirrors.push(
                mirror
                    .as_str()
                    .ok_or("registry mirror must be a string")?
                    .to_owned(),
            );
        }
    }
    // `--module_mirrors` first (IndexRegistry.java:463-470).
    let mirrors = crate::download_options::archive_mirrors(registry, &registry_mirrors);
    if !mirrors.is_empty() {
        let source_url = reqwest::Url::parse(url).map_err(|_| "invalid archive source URL")?;
        for mirror in &mirrors {
            let authority = source_url.host_str().unwrap_or("");
            let port = source_url.port().map_or(String::new(), |p| format!(":{p}"));
            let query = source_url
                .query()
                .map_or(String::new(), |q| format!("?{q}"));
            urls.push(format!(
                "{}/{authority}{port}{}{query}",
                mirror.trim_end_matches('/'),
                source_url.path()
            ));
        }
    }
    urls.push(url.to_owned());
    if let Some(mirrors) = source.get("mirror_urls") {
        for mirror in mirrors
            .as_array()
            .ok_or("archive mirror_urls must be an array")?
        {
            urls.push(
                mirror
                    .as_str()
                    .ok_or("archive mirror_urls entries must be strings")?
                    .to_owned(),
            );
        }
    }
    // URL policy is checked even when the verified blob is already cached.
    for url in &urls {
        registry::validate_download_url(url)?;
    }
    if proof {
        let cache = crate::observed_fs::canonicalize(cache).map_err(|e| e.to_string())?;
        let identity = registry_identity(
            registry,
            name,
            version,
            source,
            config.as_ref(),
            module_file,
            local_patches,
            !patches.is_empty(),
        )?;
        let key = hex(&Sha256::digest(identity));
        let destination = cache.join("trees").join(&key);
        let manifest_path = cache.join("trees").join(format!("{key}.json"));
        reject_symlink(&destination)?;
        reject_symlink(&manifest_path)?;
        let bytes = crate::observed_fs::read(&manifest_path).map_err(|e| e.to_string())?;
        let manifest: Manifest = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        if manifest.format != FORMAT || !tree_matches(&destination, &manifest.files) {
            return Err("current registry publication failed read-only integrity proof".into());
        }
        crate::observed_fs::proof_repository_tree(
            "registry",
            &format!("{name}@{version}"),
            &destination,
            &manifest_path,
        );
        return Ok(destination);
    }
    ensure_directory(cache)?;
    let cache = fs::canonicalize(cache).map_err(|e| e.to_string())?;
    let trees = cache.join("trees");
    let locks = cache.join("locks");
    ensure_directory(&trees)?;
    ensure_directory(&locks)?;
    let identity = registry_identity(
        registry,
        name,
        version,
        source,
        config.as_ref(),
        module_file,
        local_patches,
        !patches.is_empty(),
    )?;
    let key = hex(&Sha256::digest(identity));
    let lock_path = locks.join(&key);
    reject_symlink(&lock_path)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .map_err(|e| format!("cannot open repository cache lock: {e}"))?;
    #[cfg(test)]
    crate::module_root_warm::tests::schedule(warming, None);
    if warming {
        loop {
            crate::module_root_warm::check()?;
            match FileExt::try_lock_exclusive(&lock) {
                Ok(()) => break,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(error) => return Err(format!("cannot lock repository cache: {error}")),
            }
        }
    } else {
        lock.lock_exclusive()
            .map_err(|e| format!("cannot lock repository cache: {e}"))?;
    }
    // Unlocked explicitly on every path (crate::file_lock).
    let _lock = crate::file_lock::Held::new(lock);
    let destination = trees.join(&key);
    let manifest_path = trees.join(format!("{key}.json"));
    reject_symlink(&destination)?;
    reject_symlink(&manifest_path)?;
    if !warming {
        let warmed = WARMED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&destination);
        if let Some(captured) = warmed
            && destination.is_dir()
        {
            // Published by this process's warm-up (under this lock): what
            // that cold materialization observed is what the demand's own
            // would have.
            crate::observed_fs::replay_some(captured.as_ref());
            return Ok(destination);
        }
    }
    let materialize = || -> Result<(PathBuf, bool), String> {
        crate::module_root_warm::check()?;
        if destination.is_dir()
            && let Ok(bytes) = fs::read(&manifest_path)
            && let Ok(manifest) = serde_json::from_slice::<Manifest>(&bytes)
            && manifest.format == FORMAT
            && tree_matches(&destination, &manifest.files)
        {
            // REPO + INTEGRITY records of the analysis snapshot.
            crate::observed_fs::repository_tree(
                "registry",
                &format!("{name}@{version}"),
                &destination,
                Some(&manifest_path),
            );
            return Ok((destination.clone(), false));
        }
        // Settled by the warm check run again after the publication below.
        let materialized = crate::observed_fs::HeldTaint::new(
            crate::observed_fs::Taint::RepositoryMaterialized,
            || format!("registry archive {name}@{version}"),
        );
        let sink = materialized.sink();
        let cached_download = |cache: &Path,
                               urls: &[String],
                               integrity: &Integrity,
                               downloads_enabled: bool,
                               canonical_id: &str| {
            crate::observed_fs::with_registry_sink(sink.clone(), || {
                cached_download(cache, urls, integrity, downloads_enabled, canonical_id)
            })
        };
        let blob = cached_download(
            &cache,
            &urls,
            &integrity,
            downloads_enabled,
            &crate::repository_cache::default_canonical_id(&urls),
        )?;
        crate::module_root_warm::check()?;
        let staging = tempfile::Builder::new()
            .prefix(".stage-")
            .tempdir_in(&trees)
            .map(crate::repository_store::Scratch::new)
            .map_err(|e| format!("cannot stage repository: {e}"))?;
        #[cfg(test)]
        crate::module_root_warm::tests::schedule(warming, Some(staging.path()));
        crate::module_root_warm::check()?;
        // Bazel names the archive by its downloaded file, the URL's last path
        // segment (e.g. in the zip link-escape error).
        let archive_name = reqwest::Url::parse(url)
            .ok()
            .and_then(|parsed| {
                parsed
                    .path_segments()
                    .and_then(|mut segments| segments.next_back().map(str::to_owned))
            })
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| url.to_owned());
        crate::archive::extract_file(
            &blob,
            &archive_type,
            prefix,
            staging.path(),
            &archive_name,
            &[],
        )
        .map_err(|failure| match failure {
            crate::archive::Failure::PrefixNotFound(_) => {
                format!("archive strip_prefix {prefix:?} did not match")
            }
            crate::archive::Failure::Io(message) | crate::archive::Failure::Other(message) => {
                message
            }
        })?;
        for (path, value) in &overlays {
            crate::module_root_warm::check()?;
            let relative = relative_path(path)?;
            let integrity = Integrity::parse(value.as_str().expect("validated overlay integrity"))?;
            let location =
                registry.download_location(&format!("modules/{name}/{version}/overlay/{path}"))?;
            let blob = cached_download(&cache, &[location], &integrity, downloads_enabled, "")?;
            copy_source_file(staging.path(), &relative, &blob, true)?;
        }
        // Preserve descriptor insertion order, not lexical patch-name order.
        for (path, value) in &patches {
            crate::module_root_warm::check()?;
            let integrity = Integrity::parse(value.as_str().expect("validated patch integrity"))?;
            let location =
                registry.download_location(&format!("modules/{name}/{version}/patches/{path}"))?;
            let blob = cached_download(&cache, &[location], &integrity, downloads_enabled, "")?;
            // PatchUtil reads the patch text into memory; that is inherent.
            let bytes = fs::read(&blob).map_err(|e| format!("cannot read registry patch: {e}"))?;
            crate::patching::parse(&bytes, patch_strip)
                .and_then(|patch| patch.apply_tree(staging.path()))
                .map_err(|e| format!("cannot apply registry patch {path:?}: {e}"))?;
        }
        // Remote patches see archive/overlay MODULE; replace it with original
        // registry bytes before local overrides, so MODULE changes apply only once.
        write_source_file(
            staging.path(),
            Path::new("MODULE.bazel"),
            module_file,
            false,
        )?;
        local_patches.apply_tree(staging.path())?;
        // Published sealed (crate::repository_store::seal_tree; staged in
        // `trees`, so the root may be sealed before the rename).
        crate::repository_store::seal_tree(staging.path())?;
        let manifest = Manifest {
            format: FORMAT.into(),
            files: snapshot(staging.path())?,
        };
        let encoded = serde_json::to_vec(&manifest).map_err(|e| e.to_string())?;
        crate::module_root_warm::check()?;
        if destination.exists() {
            // Directories may have been made read-only (tampering): they are
            // made writable first, and symlinks are never followed.
            crate::repository_ctx::remove_tree(&destination)
                .map_err(|e| format!("cannot remove corrupt repository cache: {e}"))?;
        }
        // Lock serializes publishers. A crash between these two publications leaves
        // no valid tree+manifest pair and is repaired on the next invocation.
        crate::repository_store::rename_sealed(staging.path(), &destination)
            .map_err(|e| format!("cannot publish repository: {e}"))?;
        atomic_write(&manifest_path, &encoded)?;
        // The warm check again, exactly as the next run's reuse runs it
        // (above): when it reuses this publication, the materialization
        // stands as that reuse (its REPO + INTEGRITY records) and its
        // download only shaped the tree the records validate (the tree's
        // key names the source and its integrity). A verify shadow keeps
        // the taint (the hit materialized nothing).
        // Still under the exclusive lock after sealing, hashing, renaming and
        // writing the manifest: the published tree and manifest match what was
        // just hashed, so record REPO + INTEGRITY directly without re-hashing
        // the whole tree.
        if crate::observed_fs::reprobes_executions() {
            crate::observed_fs::repository_tree(
                "registry",
                &format!("{name}@{version}"),
                &destination,
                Some(&manifest_path),
            );
            drop(sink);
            materialized.settle();
        }
        Ok((destination.clone(), true))
    };
    if !warming {
        return materialize().map(|(root, _)| root);
    }
    let (result, captured) = crate::observed_fs::capture_detached(materialize);
    let (root, published) = result?;
    if published {
        WARMED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(root.clone(), captured);
    }
    Ok(root)
}

/// An `archive_override` (ModuleFileGlobals.archiveOverride: an
/// http_archive repo spec for a nonregistry module), the attributes the
/// native fetch implements.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchiveOverride {
    /// The canonical repository name (`name+`), for messages.
    pub canonical: String,
    /// `url` then `urls`.
    pub urls: Vec<String>,
    /// `integrity`, or `sha256` as an SRI; empty when neither is given.
    pub integrity: String,
    pub strip_prefix: String,
    /// http_archive `type`; empty to infer it from the first URL.
    pub archive_type: String,
    pub build_file_content: String,
}

impl ArchiveOverride {
    fn identity(&self, patches: &LocalPatchPlan) -> Result<String, String> {
        let identity = serde_json::to_vec(&(
            "native-archive-override-v1",
            &self.urls,
            &self.integrity,
            &self.strip_prefix,
            &self.archive_type,
            &self.build_file_content,
            patches.cache_identity(),
        ))
        .map_err(|e| e.to_string())?;
        Ok(hex(&Sha256::digest(identity)))
    }

    fn validate(&self) -> Result<Option<Integrity>, String> {
        if self.urls.is_empty() {
            return Err("At least one of url and urls must be provided".into());
        }
        for url in &self.urls {
            registry::validate_download_url(url)?;
        }
        let mut source = Map::new();
        if !self.archive_type.is_empty() {
            source.insert(
                "archive_type".into(),
                Value::String(self.archive_type.clone()),
            );
        }
        archive_type(&source, &self.urls[0])?;
        if self.integrity.is_empty() {
            Ok(None)
        } else {
            Integrity::parse(&self.integrity).map(Some)
        }
    }
}

/// `sha256` (64 hex digits) as an SRI string.
pub fn sha256_integrity(sha256: &str) -> Result<String, String> {
    let digest = (0..sha256.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(sha256.get(i..i + 2).unwrap_or("zz"), 16))
        .collect::<Result<Vec<u8>, _>>()
        .map_err(|_| "sha256 must contain 64 hexadecimal digits".to_owned())?;
    if digest.len() != 32 {
        return Err("sha256 must contain 64 hexadecimal digits".into());
    }
    Ok(format!(
        "sha256-{}",
        base64::engine::general_purpose::STANDARD.encode(digest)
    ))
}

/// The tree of an `archive_override` module, materialized during module
/// discovery like a Git override (the module file is read from it): the
/// archive (verified against its integrity when one is given), extracted
/// with `strip_prefix`, `build_file_content` written, then the local
/// patches and patch commands (http.bzl _http_archive_impl order). The
/// published tree is keyed by the attributes and patch inputs; a warm
/// tree is reused after its manifest check, like Bazel's marker-file reuse
/// of a fetched repository. `validate` sees the final MODULE.bazel bytes
/// before publication and on every reuse. In `proof` mode nothing is
/// written: only a verified publication is accepted.
pub fn materialize_override<T>(
    spec: &ArchiveOverride,
    patches: &LocalPatchPlan,
    cache: &Path,
    downloads_enabled: bool,
    proof: bool,
    validate: impl Fn(&Path, &[u8]) -> Result<T, String>,
) -> Result<(PathBuf, Vec<u8>, T), String> {
    let integrity = spec.validate()?;
    patches.validate_override_materialization()?;
    let key = spec.identity(patches)?;
    let read_module = |root: &Path| -> Result<Vec<u8>, String> {
        match fs::read(root.join("MODULE.bazel")) {
            Ok(bytes) => Ok(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(format!(
                "cannot read MODULE.bazel of @@{}: {error}",
                spec.canonical
            )),
        }
    };
    if proof {
        let cache = crate::observed_fs::canonicalize(cache).map_err(|e| e.to_string())?;
        let destination = cache.join("overrides").join(&key);
        let manifest_path = cache.join("overrides").join(format!("{key}.json"));
        reject_symlink(&destination)?;
        reject_symlink(&manifest_path)?;
        let bytes = crate::observed_fs::read(&manifest_path).map_err(|e| e.to_string())?;
        let manifest: Manifest = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        if manifest.format != FORMAT || !tree_matches(&destination, &manifest.files) {
            return Err(
                "current archive override publication failed read-only integrity proof".into(),
            );
        }
        crate::observed_fs::proof_repository_tree(
            "archive",
            &spec.canonical,
            &destination,
            &manifest_path,
        );
        let module_file = read_module(&destination)?;
        let value = validate(&destination, &module_file)?;
        return Ok((destination, module_file, value));
    }
    ensure_directory(cache)?;
    let cache = fs::canonicalize(cache).map_err(|e| e.to_string())?;
    let trees = cache.join("overrides");
    let locks = cache.join("locks");
    ensure_directory(&trees)?;
    ensure_directory(&locks)?;
    let lock_path = locks.join(format!("override-{key}"));
    reject_symlink(&lock_path)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .map_err(|e| format!("cannot open repository cache lock: {e}"))?;
    lock.lock_exclusive()
        .map_err(|e| format!("cannot lock repository cache: {e}"))?;
    // Unlocked explicitly on every path (crate::file_lock).
    let _lock = crate::file_lock::Held::new(lock);
    let destination = trees.join(&key);
    let manifest_path = trees.join(format!("{key}.json"));
    reject_symlink(&destination)?;
    reject_symlink(&manifest_path)?;
    let warm = || {
        let reused = destination.is_dir()
            && fs::read(&manifest_path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Manifest>(&bytes).ok())
                .is_some_and(|manifest| {
                    manifest.format == FORMAT && tree_matches(&destination, &manifest.files)
                });
        if reused {
            crate::observed_fs::repository_tree(
                "archive",
                &spec.canonical,
                &destination,
                Some(&manifest_path),
            );
        }
        reused
    };
    if warm() {
        let module_file = read_module(&destination)?;
        let value = validate(&destination, &module_file)?;
        return Ok((destination, module_file, value));
    }
    let materialized = crate::observed_fs::HeldTaint::new(
        crate::observed_fs::Taint::RepositoryMaterialized,
        || format!("archive override @@{}", spec.canonical),
    );
    let canonical_id = crate::repository_cache::default_canonical_id(&spec.urls);
    let (blob, computed) = match &integrity {
        Some(integrity) => (
            cached_download(
                &cache,
                &spec.urls,
                integrity,
                downloads_enabled,
                &canonical_id,
            )?,
            None,
        ),
        None => {
            let (blob, digest) = unverified_download(&cache, &spec.urls, downloads_enabled)?;
            (blob, Some(digest))
        }
    };
    let staging = tempfile::Builder::new()
        .prefix(".stage-")
        .tempdir_in(&trees)
        .map(crate::repository_store::Scratch::new)
        .map_err(|e| format!("cannot stage repository: {e}"))?;
    let url = &spec.urls[0];
    let mut source = Map::new();
    if !spec.archive_type.is_empty() {
        source.insert(
            "archive_type".into(),
            Value::String(spec.archive_type.clone()),
        );
    }
    let kind = archive_type(&source, url)?;
    let archive_name = reqwest::Url::parse(url)
        .ok()
        .and_then(|parsed| {
            parsed
                .path_segments()
                .and_then(|mut segments| segments.next_back().map(str::to_owned))
        })
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| url.to_owned());
    let prefix = spec.strip_prefix.trim_end_matches('/');
    crate::archive::extract_file(&blob, &kind, prefix, staging.path(), &archive_name, &[])
        .map_err(|failure| match failure {
            crate::archive::Failure::PrefixNotFound(_) => {
                format!("Prefix \"{prefix}\" was given, but not found in the archive.")
            }
            crate::archive::Failure::Io(message) | crate::archive::Failure::Other(message) => {
                message
            }
        })?;
    if !spec.build_file_content.is_empty() {
        write_source_file(
            staging.path(),
            Path::new("BUILD.bazel"),
            spec.build_file_content.as_bytes(),
            false,
        )?;
    }
    patches.apply_override_tree(staging.path())?;
    let module_file = read_module(staging.path())?;
    let value = validate(staging.path(), &module_file)?;
    crate::repository_store::seal_tree(staging.path())?;
    let manifest = Manifest {
        format: FORMAT.into(),
        files: snapshot(staging.path())?,
    };
    let encoded = serde_json::to_vec(&manifest).map_err(|e| e.to_string())?;
    if destination.exists() {
        crate::repository_ctx::remove_tree(&destination)
            .map_err(|e| format!("cannot remove corrupt repository cache: {e}"))?;
    }
    crate::repository_store::rename_sealed(staging.path(), &destination)
        .map_err(|e| format!("cannot publish repository: {e}"))?;
    atomic_write(&manifest_path, &encoded)?;
    if let Some(digest) = computed {
        // _update_http_archive_integrity_attrs: the reproducible form
        // (RepositoryResolvedEvent, printed once per fetch).
        crate::ui::note(&format!(
            "DEBUG: Repo '{}' indicated that a canonical reproducible form can be obtained by modifying arguments integrity = \"sha256-{}\"",
            spec.canonical,
            base64::engine::general_purpose::STANDARD.encode(digest)
        ));
        crate::ui::note(&format!(
            "DEBUG: Repo {} defined by rule http_archive in @@bazel_tools//tools/build_defs/repo:http.bzl",
            spec.canonical
        ));
        // Printed by this fetch only: no analysis snapshot replays it.
        crate::observed_fs::taint(crate::observed_fs::Taint::RepositoryRuleExecuted, || {
            format!("{} printed its reproducible form", spec.canonical)
        });
    }
    if crate::observed_fs::reprobes_executions() {
        crate::observed_fs::repository_tree(
            "archive",
            &spec.canonical,
            &destination,
            Some(&manifest_path),
        );
        materialized.settle();
    }
    Ok((destination, module_file, value))
}

/// A download without a declared checksum (http_archive without `sha256`
/// or `integrity`): the first URL that succeeds, published into the
/// content-addressed download cache under its computed SHA-256.
fn unverified_download(
    cache: &Path,
    urls: &[String],
    downloads_enabled: bool,
) -> Result<(PathBuf, Vec<u8>), String> {
    if !downloads_enabled {
        return Err("repository downloads are disabled by --repository_disable_download; the archive has no checksum to find in a cache".into());
    }
    let directory = download_cache_dir(cache, "sha256");
    ensure_directory(&directory)?;
    let mut failures = Vec::new();
    // DownloadManager's rounds (crate::extension_download::next_round).
    for round in 0.. {
        failures.clear();
        let mut socket = false;
        for url in urls {
            let mut temp = tempfile::NamedTempFile::new_in(&directory)
                .map_err(|e| format!("cannot create download file: {e}"))?;
            let mut hash = Hash::new(Algorithm::Sha256);
            match registry::download_to_once(
                url,
                &mut HashingWriter {
                    inner: temp.as_file_mut(),
                    hash: &mut hash,
                },
            ) {
                Ok(_) => {
                    let digest = hash.finish();
                    let path = directory.join(hex(&digest));
                    reject_symlink(&path)?;
                    temp.persist(&path)
                        .map_err(|e| format!("cannot publish cache file: {e}"))?;
                    return Ok((path, digest));
                }
                Err(failure) => {
                    socket |= failure.socket;
                    failures.push(failure.message);
                }
            }
        }
        if !socket || !crate::extension_download::next_round(round) {
            break;
        }
    }
    Err(format!(
        "all source downloads failed: {}",
        failures.join("; ")
    ))
}

/// Existing-root proof using exactly the normal source/patch/overlay key and
/// validation prelude. The proof arm returns before any mkdir, lock creation,
/// warmed-result consumption, download, extraction, patch command or repair.
#[allow(clippy::too_many_arguments)]
pub(crate) fn probe_with_registry_config(
    registry: &Registry,
    name: &str,
    version: &str,
    module_file: &[u8],
    source: &Map<String, Value>,
    cache: &Path,
    local_patches: &LocalPatchPlan,
    config: Option<Map<String, Value>>,
) -> Result<PathBuf, String> {
    materialize_registry(
        registry,
        name,
        version,
        module_file,
        source,
        cache,
        local_patches,
        false,
        config,
        false,
        true,
    )
}

fn archive_type(source: &Map<String, Value>, url: &str) -> Result<String, String> {
    // ArchiveRepoSpecBuilder passes `type`; http_archive infers it from the
    // URL with DecompressorValue's suffix search (DecompressorValue.java:76-93).
    let kind = match source.get("archive_type") {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        None | Some(Value::Null) => {
            let url = reqwest::Url::parse(url).map_err(|_| "invalid archive source URL")?;
            let path = url.path();
            const SEARCH: &[&str] = &[
                "zip", "jar", "war", "aar", "nupkg", "whl", "tar", "tar.gz", "tgz", "gz", "tar.xz",
                "txz", "xz", "tar.zst", "tzst", "zst", "tar.bz2", "tbz", "bz2", "ar", "deb", "7z",
            ];
            match SEARCH
                .iter()
                .find(|kind| path.ends_with(&format!(".{kind}")))
            {
                Some(kind) => (*kind).to_owned(),
                None => {
                    return Err(format!(
                        "cannot infer supported archive type; set archive_type to one of {}",
                        crate::archive::NATIVE_TYPES.join(", ")
                    ));
                }
            }
        }
        Some(Value::String(_)) => {
            let mut inferred = source.clone();
            inferred.remove("archive_type");
            return archive_type(&inferred, url);
        }
        _ => return Err("archive_type must be a string".into()),
    };
    match kind.as_str() {
        "zip" | "jar" | "war" | "aar" | "nupkg" | "whl" => Ok("zip".into()),
        kind if crate::archive::NATIVE_TYPES.contains(&kind) => Ok(kind.to_owned()),
        _ => Err(format!("unsupported archive type {kind:?}")),
    }
}

/// The repository download cache's blob directory for one checksum
/// algorithm, `<repository cache>/downloads/<algorithm>` (DownloadCache.java):
/// shared by module/registry archives (this module), hashed registry
/// files (crate::registry_session) and repository_ctx/module_ctx downloads
/// (crate::repository_ctx). Blobs are named by their lowercase hex digest.
pub(crate) fn download_cache_dir(repository_cache: &Path, algorithm: &str) -> PathBuf {
    repository_cache.join("downloads").join(algorithm)
}

/// `<repository cache>/downloads/<algorithm>/<hex>` ([`download_cache_dir`]).
pub(crate) fn download_cache_blob(repository_cache: &Path, algorithm: &str, hex: &str) -> PathBuf {
    download_cache_dir(repository_cache, algorithm).join(hex)
}

/// The verified content-addressed blob for `integrity`, downloading it when
/// absent or corrupt. The body streams into a temporary file in the cache
/// directory while being hashed; only a verified file is published, by an
/// atomic rename, so readers never observe a partial blob.
fn cached_download(
    cache: &Path,
    urls: &[String],
    integrity: &Integrity,
    downloads_enabled: bool,
    canonical_id: &str,
) -> Result<PathBuf, String> {
    crate::module_root_warm::check()?;
    let directory = download_cache_dir(cache, &integrity.algorithm);
    ensure_directory(&directory)?;
    let path = directory.join(hex(&integrity.digest));
    reject_symlink(&path)?;
    if let Ok(metadata) = fs::metadata(&path)
        && metadata.is_file()
        && integrity.verify_file(&path).is_ok()
    {
        // The download's last use (DownloadCache.get touches it;
        // docs/CACHE_GC.md).
        crate::cache_gc::note_used_path(&path);
        crate::repository_cache::offer(integrity.kind(), &integrity.digest, canonical_id, &path);
        return Ok(path);
    }
    // The shared `--repository_cache` (genuine's layout) before the network.
    if crate::repository_cache::fetch_into(integrity.kind(), &integrity.digest, canonical_id, &path)
        && integrity.verify_file(&path).is_ok()
    {
        crate::cache_gc::note_used_path(&path);
        return Ok(path);
    }
    // --downloader_config, then --distdir (DownloadManager.downloadInExecutor,
    // java:206-215, 291-329; crate::download_options), before the network.
    let urls = crate::download_options::rewrite_urls(urls)
        .map_err(|blocked| format!("Cache miss and no url specified - {blocked}"))?;
    if crate::download_options::has_distdir() {
        let main = urls.first().map(String::as_str);
        let destination = crate::download_options::fs_safe(
            &main
                .and_then(crate::download_options::url_base_name)
                .unwrap_or_else(|| "temp".to_owned()),
        );
        let names = crate::download_options::candidate_names(main, &destination);
        if let Some(found) = crate::download_options::distdir_lookup(&names, &|candidate| {
            integrity.verify_file(candidate).is_ok()
        }) {
            let temp = tempfile::NamedTempFile::new_in(&directory)
                .map_err(|e| format!("cannot create download file: {e}"))?;
            fs::copy(&found, temp.path())
                .map_err(|e| format!("cannot copy {}: {e}", found.display()))?;
            if integrity.verify_file(temp.path()).is_ok() {
                reject_symlink(&path)?;
                temp.persist(&path)
                    .map_err(|e| format!("cannot publish cache file: {e}"))?;
                // DownloadManager.java:310-315: a failing cache store warns.
                if let Err(error) = crate::repository_cache::put(
                    integrity.kind(),
                    &integrity.digest,
                    canonical_id,
                    &path,
                ) {
                    crate::ui::note(&format!(
                        "WARNING: Failed to copy {} to repository cache: {error}",
                        found.display()
                    ));
                }
                return Ok(path);
            }
        }
    }
    if !downloads_enabled {
        return Err("repository downloads are disabled by --repository_disable_download; no verified cached blob is available".into());
    }
    let mut failures = Vec::new();
    // DownloadManager's rounds (crate::extension_download::next_round).
    for round in 0.. {
        failures.clear();
        let mut socket = false;
        for url in &urls {
            crate::module_root_warm::check()?;
            let mut temp = tempfile::NamedTempFile::new_in(&directory)
                .map_err(|e| format!("cannot create download file: {e}"))?;
            let mut hash = Hash::new(integrity.kind());
            let fetched = registry::download_to_once(
                url,
                &mut HashingWriter {
                    inner: temp.as_file_mut(),
                    hash: &mut hash,
                },
            )
            .and_then(|_| integrity.check(hash.finish()).map_err(Into::into));
            match fetched {
                Ok(()) => {
                    crate::module_root_warm::check()?;
                    reject_symlink(&path)?;
                    temp.persist(&path)
                        .map_err(|e| format!("cannot publish cache file: {e}"))?;
                    crate::repository_cache::put(
                        integrity.kind(),
                        &integrity.digest,
                        canonical_id,
                        &path,
                    )
                    .map_err(|e| format!("cannot store the download in --repository_cache: {e}"))?;
                    return Ok(path);
                }
                Err(failure) => {
                    socket |= failure.socket;
                    failures.push(failure.message);
                }
            }
        }
        if !socket || !crate::extension_download::next_round(round) {
            break;
        }
    }
    Err(format!(
        "all source downloads failed: {}",
        failures.join("; ")
    ))
}

/// A writer that hashes every byte it forwards.
struct HashingWriter<'a> {
    inner: &'a mut File,
    hash: &'a mut Hash,
}

impl std::io::Write for HashingWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(bytes)?;
        self.hash.update(&bytes[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Bazel/Linux filename profile (see repository_store::safe_relative):
/// `# % ? : \\` are ordinary filename bytes; only empty/`.`/`..`
/// components, NUL, 4096 bytes total and 255 bytes per component reject.
fn relative_path(path: &str) -> Result<PathBuf, String> {
    if path.is_empty()
        || path.len() > 4096
        || path.contains('\0')
        || path
            .split('/')
            .any(|c| c.is_empty() || c == "." || c == ".." || c.len() > 255)
        || Path::new(path)
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err(format!("unsafe overlay path {path:?}"));
    }
    Ok(PathBuf::from(path))
}

fn reject_symlink(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(format!(
            "symlink repository cache path is unsupported: {}",
            path.display()
        )),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "cannot inspect repository cache {}: {error}",
            path.display()
        )),
    }
}

fn ensure_directory(path: &Path) -> Result<(), String> {
    let mut current = PathBuf::new();
    for component in path.components() {
        if matches!(component, Component::ParentDir) {
            return Err("repository cache paths containing '..' are unsupported".into());
        }
        current.push(component);
        reject_symlink(&current)?;
        match fs::create_dir(&current) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && current.is_dir() => {
            }
            Err(error) => {
                return Err(format!(
                    "cannot create repository directory {}: {error}",
                    current.display()
                ));
            }
        }
    }
    Ok(())
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    reject_symlink(path)?;
    let parent = path.parent().ok_or("cache file has no parent")?;
    let mut temp = tempfile::NamedTempFile::new_in(parent).map_err(|e| e.to_string())?;
    temp.write_all(bytes).map_err(|e| e.to_string())?;
    temp.persist(path)
        .map_err(|e| format!("cannot publish cache file: {e}"))?;
    Ok(())
}

fn write_source_file(
    root: &Path,
    relative: &Path,
    bytes: &[u8],
    executable: bool,
) -> Result<(), String> {
    let path = replaceable_source_path(root, relative)?;
    // Executables under the exclusive spawn lock (crate::spawn_lock).
    crate::spawn_lock::exclusive(executable, || fs::write(&path, bytes))
        .map_err(|e| format!("cannot write source file {}: {e}", relative.display()))?;
    source_file_mode(&path, executable)
}

/// [`write_source_file`] streaming from a verified cache blob.
fn copy_source_file(
    root: &Path,
    relative: &Path,
    blob: &Path,
    executable: bool,
) -> Result<(), String> {
    let path = replaceable_source_path(root, relative)?;
    let mut input = File::open(blob).map_err(|e| format!("cannot read cached blob: {e}"))?;
    crate::spawn_lock::exclusive(executable, || {
        let mut output = File::create(&path)?;
        std::io::copy(&mut input, &mut output).map(|_| ())
    })
    .map_err(|e| format!("cannot write source file {}: {e}", relative.display()))?;
    source_file_mode(&path, executable)
}

fn replaceable_source_path(root: &Path, relative: &Path) -> Result<PathBuf, String> {
    let path = root.join(relative);
    ensure_directory(path.parent().ok_or("source file has no parent")?)?;
    // Archive symlinks and hard links may occupy an overlay or MODULE.bazel
    // path. Replace that path itself, as Bazel's repository-cache copy does
    // (FileSystemUtils.copyFile: Files.copy REPLACE_EXISTING), rather than
    // writing through a link to another tree entry or outside the tree.
    if let Ok(metadata) = fs::symlink_metadata(&path)
        && (metadata.file_type().is_symlink() || multiply_linked(&metadata))
    {
        fs::remove_file(&path).map_err(|e| {
            format!(
                "cannot replace linked source file {}: {e}",
                relative.display()
            )
        })?;
    }
    Ok(path)
}

fn source_file_mode(path: &Path, executable: bool) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(
            path,
            fs::Permissions::from_mode(if executable { 0o755 } else { 0o644 }),
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(unix)]
fn multiply_linked(metadata: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    metadata.is_file() && metadata.nlink() > 1
}

#[cfg(not(unix))]
fn multiply_linked(_metadata: &fs::Metadata) -> bool {
    false
}

#[derive(Debug, Serialize, Deserialize)]
struct Manifest {
    format: String,
    files: BTreeMap<String, Entry>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Entry {
    directory: bool,
    mode: u32,
    sha256: String,
    /// Literal target of a symbolic link, never followed for hashing or
    /// recursion. Omitted for files/directories so link-free manifests keep
    /// their exact pre-link bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    symlink: Option<String>,
}

/// The warm check of a published tree: whether `root` still holds exactly
/// the snapshot `expected`. Every entry is inspected as by [`snapshot`]; a
/// regular file's digest is taken from the digest memo when it records the
/// file's path in exactly its current state (dev, inode, size, mtime,
/// ctime; recorded only when settled: repository_store's Stat-mode trust)
/// and read otherwise, so a warm run reads no unchanged file. Under
/// `--verify_repo_tampering` / `BAZEL_RS_VERIFY_REPOS=full` every file is
/// read (crate::digest_memo::repository_table).
fn tree_matches(root: &Path, expected: &BTreeMap<String, Entry>) -> bool {
    let start = std::time::Instant::now();
    let matched = snapshot_with(root, &|path, metadata| {
        crate::digest_memo::file_sha256(path, metadata, crate::digest_memo::Use::Registry, |file| {
            crate::digest_memo::sha256_reader(file, metadata.len()).map(|(sha256, _)| sha256)
        })
        .map(|sha256| crate::digest_memo::hex(&sha256))
        .map_err(|e| e.to_string())
    })
    .is_ok_and(|actual| actual == *expected);
    crate::digest_memo::count_verified(crate::digest_memo::Use::Registry, start.elapsed());
    matched
}

/// The warm check of a published registry tree, as [`materialize`]'s reuse
/// check runs it (L2-W5g: a failed analysis-snapshot hit's healing,
/// crate::repository_store::verify_as_reused): the manifest parses with
/// this format and the tree matches it. Reads only.
pub(crate) fn published_tree_matches(root: &Path, manifest: &Path) -> bool {
    // Never through a link (the reuse check rejects them).
    fs::symlink_metadata(root).is_ok_and(|metadata| metadata.is_dir())
        && fs::symlink_metadata(manifest).is_ok_and(|metadata| metadata.is_file())
        && fs::read(manifest)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Manifest>(&bytes).ok())
            .is_some_and(|manifest| {
                manifest.format == FORMAT && tree_matches(root, &manifest.files)
            })
}

/// A regular file's SHA-256 (hex) from its path and lstat.
type FileDigest<'a> = &'a (dyn Fn(&Path, &fs::Metadata) -> Result<String, String> + Sync);

fn snapshot(root: &Path) -> Result<BTreeMap<String, Entry>, String> {
    snapshot_with(root, &|path, _| {
        let mut digest = Sha256::new();
        let mut file = File::open(path).map_err(|e| e.to_string())?;
        crate::repository_store::copy_buffered(&mut file, &mut digest)
            .map_err(|e| e.to_string())?;
        Ok(hex(&digest.finalize()))
    })
}

fn snapshot_with(
    root: &Path,
    file_digest: FileDigest<'_>,
) -> Result<BTreeMap<String, Entry>, String> {
    struct RegularFile {
        name: String,
        path: PathBuf,
        metadata: fs::Metadata,
        mode: u32,
    }
    fn walk(
        root: &Path,
        dir: &Path,
        result: &mut BTreeMap<String, Entry>,
        regular: &mut Vec<RegularFile>,
    ) -> Result<(), String> {
        for entry in fs::read_dir(dir).map_err(|e| e.to_string())? {
            let path = entry.map_err(|e| e.to_string())?.path();
            let metadata = fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
            let name = path
                .strip_prefix(root)
                .map_err(|e| e.to_string())?
                .to_str()
                .ok_or("non-UTF-8 repository paths unsupported")?
                .to_owned();
            if metadata.file_type().is_symlink() {
                // Record the literal target only: no hashing, mode or recursion
                // through the link, whether it is internal, dangling or external.
                let target = fs::read_link(&path)
                    .map_err(|e| e.to_string())?
                    .into_os_string()
                    .into_string()
                    .map_err(|_| "non-UTF-8 repository symlink targets unsupported")?;
                result.insert(
                    name,
                    Entry {
                        directory: false,
                        mode: 0,
                        sha256: String::new(),
                        symlink: Some(target),
                    },
                );
                continue;
            }
            if !metadata.is_file() && !metadata.is_dir() {
                return Err("unsupported file type in repository tree".into());
            }
            #[cfg(unix)]
            let mode = {
                use std::os::unix::fs::PermissionsExt;
                metadata.permissions().mode() & 0o7777
            };
            #[cfg(not(unix))]
            let mode = u32::from(metadata.permissions().readonly());
            if metadata.is_file() {
                regular.push(RegularFile {
                    name,
                    path,
                    metadata,
                    mode,
                });
            } else {
                result.insert(
                    name,
                    Entry {
                        directory: true,
                        mode,
                        sha256: String::new(),
                        symlink: None,
                    },
                );
                walk(root, &path, result, regular)?;
            }
        }
        Ok(())
    }
    let mut result = BTreeMap::new();
    let mut regular = Vec::new();
    walk(root, root, &mut result, &mut regular)?;
    let hashes = crate::repository_store::parallel_map(&regular, |file| {
        file_digest(&file.path, &file.metadata)
    });
    for (file, sha256) in regular.into_iter().zip(hashes) {
        result.insert(
            file.name,
            Entry {
                directory: false,
                mode: file.mode,
                sha256: sha256?,
                symlink: None,
            },
        );
    }
    Ok(result)
}

/// The repository cache identity. Registry patches add the patch-engine marker
/// (`patching::ENGINE`); an unpatched module keeps its exact earlier identity.
#[allow(clippy::too_many_arguments)]
fn registry_identity(
    registry: &Registry,
    name: &str,
    version: &str,
    source: &Map<String, Value>,
    config: Option<&Map<String, Value>>,
    module_file: &[u8],
    local_patches: &LocalPatchPlan,
    registry_patches: bool,
) -> Result<Vec<u8>, String> {
    let base = (
        FORMAT,
        registry.to_string(),
        name,
        version,
        source,
        config,
        module_file,
        local_patches.cache_identity(),
    );
    if registry_patches {
        serde_json::to_vec(&(base, crate::patching::ENGINE))
    } else {
        serde_json::to_vec(&base)
    }
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use sha2::{Sha384, Sha512};

    fn sri(bytes: &[u8]) -> String {
        format!(
            "sha256-{}",
            base64::engine::general_purpose::STANDARD.encode(Sha256::digest(bytes))
        )
    }

    fn fixture(root: &Path) -> (Registry, Map<String, Value>) {
        let registry = root.join("registry");
        fs::create_dir(&registry).unwrap();
        let mut archive = tar::Builder::new(Vec::new());
        for (name, bytes) in [
            ("pkg/BUILD.bazel", b"exports_files([\"data\"])".as_slice()),
            ("pkg/data", b"original"),
            ("pkg/MODULE.bazel", b"wrong archive module"),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_size(bytes.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            archive.append_data(&mut header, name, bytes).unwrap();
        }
        let archive = archive.into_inner().unwrap();
        let path = root.join("source.tar");
        fs::write(&path, &archive).unwrap();
        let source = json!({ "url": reqwest::Url::from_file_path(path).unwrap().as_str(), "integrity": sri(&archive), "strip_prefix": "pkg" }).as_object().unwrap().clone();
        (Registry::LocalPath(registry), source)
    }

    #[test]
    fn readonly_registry_probe_uses_normal_key_and_never_repairs_or_stages() {
        let temp = tempfile::tempdir_in(crate::test_temp::root()).unwrap();
        let (registry, source) = fixture(temp.path());
        let cache = temp.path().join("cache");
        let patches = LocalPatchPlan::default();
        let module = b"module(name='defs',version='1.0')";
        let probe = |source: &Map<String, Value>| {
            probe_with_registry_config(
                &registry, "defs", "1.0", module, source, &cache, &patches, None,
            )
        };
        assert!(probe(&source).is_err());
        assert!(!cache.exists());
        let root = materialize_with_registry_config(
            &registry, "defs", "1.0", module, &source, &cache, &patches, true, None,
        )
        .unwrap();
        assert_eq!(probe(&source).unwrap(), root);
        let mut changed = source.clone();
        changed.insert("strip_prefix".into(), json!("different-current-source"));
        assert!(probe(&changed).is_err());
        crate::repository_store::tampering(&root.join("data"), || {
            fs::write(root.join("data"), "tampered").unwrap()
        });
        assert!(probe(&source).is_err());
        assert_eq!(fs::read(root.join("data")).unwrap(), b"tampered");
        assert_eq!(
            fs::read_dir(cache.join("trees")).unwrap().count(),
            2,
            "one retained tree and its manifest, no repair/stage"
        );
    }

    #[test]
    fn disabled_download_policy_reuses_genuine_tree_and_blob_with_exact_legacy_identity() {
        let temp = tempfile::tempdir_in(crate::test_temp::root()).unwrap();
        let registry = Registry::LocalPath(temp.path().join("registry"));
        fs::create_dir(registry.local_path().unwrap()).unwrap();
        let archive = include_bytes!("../tests/fixtures/build_settings/bazel-skylib-1.8.2.tar.gz");
        let module = include_bytes!(
            "../tests/fixtures/builtin_modules/registry/modules/bazel_skylib/1.8.2/MODULE.bazel"
        );
        let mut source: Map<String, Value> = serde_json::from_slice(include_bytes!(
            "../tests/fixtures/builtin_modules/registry/modules/bazel_skylib/1.8.2/source.json"
        ))
        .unwrap();
        let archive_path = temp.path().join("source.tar.gz");
        fs::write(&archive_path, archive).unwrap();
        source.insert(
            "url".into(),
            json!(
                reqwest::Url::from_file_path(&archive_path)
                    .unwrap()
                    .as_str()
            ),
        );
        let cache = temp.path().join("cache");
        let patches = LocalPatchPlan::default();
        let disabled = || {
            materialize_with_download_policy(
                &registry,
                "bazel_skylib",
                "1.8.2",
                module,
                &source,
                &cache,
                &patches,
                false,
            )
        };
        assert!(
            disabled()
                .unwrap_err()
                .contains("--repository_disable_download")
        );
        let first =
            materialize(&registry, "bazel_skylib", "1.8.2", module, &source, &cache).unwrap();
        let identity = serde_json::to_vec(&(
            FORMAT,
            registry.to_string(),
            "bazel_skylib",
            "1.8.2",
            &source,
            Option::<Value>::None,
            module.as_slice(),
            patches.cache_identity(),
        ))
        .unwrap();
        assert_eq!(
            first,
            cache.join("trees").join(hex(&Sha256::digest(identity)))
        );
        let manifest = first.with_extension("json");
        let before = fs::read(&manifest).unwrap();
        // Link-free manifests keep their pre-link serialization exactly.
        assert!(!String::from_utf8_lossy(&before).contains("symlink"));
        let blob = cache
            .join("downloads/sha256")
            .join(hex(&Sha256::digest(archive)));
        fs::remove_file(&blob).unwrap();
        assert_eq!(
            disabled().unwrap(),
            first,
            "valid tree does not need its blob"
        );
        assert_eq!(fs::read(&manifest).unwrap(), before);
        crate::repository_ctx::remove_tree(&first).unwrap();
        fs::write(&blob, archive).unwrap();
        fs::remove_file(&archive_path).unwrap();
        assert_eq!(
            disabled().unwrap(),
            first,
            "verified blob can rebuild without file acquisition"
        );
        assert_eq!(fs::read(first.join("MODULE.bazel")).unwrap(), module);
        assert_eq!(fs::read(&manifest).unwrap(), before);
        fs::write(&blob, b"corrupt").unwrap();
        crate::repository_ctx::remove_tree(&first).unwrap();
        assert!(
            disabled()
                .unwrap_err()
                .contains("--repository_disable_download")
        );
        assert_eq!(fs::read(blob).unwrap(), b"corrupt");
        assert!(!first.exists());
    }

    #[test]
    #[cfg(unix)]
    fn archive_links_are_recorded_literally_and_authoritative_writes_replace_links() {
        use std::os::unix::fs::{MetadataExt, symlink};
        let temp = tempfile::tempdir().unwrap();
        let registry = root_registry(temp.path());
        let mut archive = tar::Builder::new(Vec::new());
        for (name, kind, link, bytes) in [
            ("pkg/data", b'0', "", b"original".as_slice()),
            ("pkg/link", b'2', "data", b""),
            ("pkg/dangling", b'2', "missing", b""),
            ("pkg/external", b'2', "../../outside", b""),
            ("pkg/MODULE.bazel", b'2', "data", b""),
            ("pkg/hard", b'1', "pkg/data", b""),
            ("pkg/overlaid", b'1', "pkg/data", b""),
        ] {
            let mut header = tar::Header::new_ustar();
            header.set_mode(0o644);
            header.set_size(bytes.len() as u64);
            header.set_entry_type(tar::EntryType::new(kind));
            header.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
            header.as_mut_bytes()[157..157 + link.len()].copy_from_slice(link.as_bytes());
            header.set_cksum();
            archive.append(&header, bytes).unwrap();
        }
        let archive = archive.into_inner().unwrap();
        fs::write(temp.path().join("source.tar"), &archive).unwrap();
        let overlay = registry.local_path().unwrap().join("modules/dep/1/overlay");
        fs::create_dir_all(&overlay).unwrap();
        fs::write(overlay.join("overlaid"), b"overlay").unwrap();
        let source = json!({
            "url": reqwest::Url::from_file_path(temp.path().join("source.tar")).unwrap().as_str(),
            "integrity": sri(&archive),
            "strip_prefix": "pkg",
            "overlay": {"overlaid": sri(b"overlay")},
        })
        .as_object()
        .unwrap()
        .clone();
        let cache = temp.path().join("cache");
        let module = b"module(name='dep',version='1')\n";
        let root = materialize(&registry, "dep", "1", module, &source, &cache).unwrap();
        assert_eq!(fs::read_link(root.join("link")).unwrap(), Path::new("data"));
        assert_eq!(
            fs::read_link(root.join("external")).unwrap(),
            Path::new("../../outside")
        );
        // Authoritative MODULE and overlay writes replace links, never write through.
        assert!(
            fs::symlink_metadata(root.join("MODULE.bazel"))
                .unwrap()
                .is_file()
        );
        assert_eq!(fs::read(root.join("MODULE.bazel")).unwrap(), module);
        assert_eq!(fs::read(root.join("overlaid")).unwrap(), b"overlay");
        assert_eq!(fs::read(root.join("data")).unwrap(), b"original");
        assert_eq!(fs::metadata(root.join("data")).unwrap().nlink(), 2);
        assert_eq!(
            fs::metadata(root.join("hard")).unwrap().ino(),
            fs::metadata(root.join("data")).unwrap().ino()
        );
        let manifest_path = root.with_extension("json");
        let manifest: Value = serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
        assert_eq!(
            manifest["files"]["link"],
            json!({"directory": false, "mode": 0, "sha256": "", "symlink": "data"})
        );
        assert_eq!(manifest["files"]["dangling"]["symlink"], "missing");
        assert_eq!(manifest["files"]["external"]["symlink"], "../../outside");
        assert!(manifest["files"]["data"].get("symlink").is_none());
        let before = fs::read(&manifest_path).unwrap();
        // Warm reuse does not follow dangling or external links.
        fs::remove_file(temp.path().join("source.tar")).unwrap();
        assert_eq!(
            materialize(&registry, "dep", "1", module, &source, &cache).unwrap(),
            root
        );
        // Retargeting to identical content, or replacing a link with a regular
        // copy of its referent, is a cache mismatch repaired from the blob.
        for tamper in [0, 1] {
            crate::repository_store::tampering(&root.join("link"), || {
                fs::remove_file(root.join("link")).unwrap();
                if tamper == 0 {
                    symlink("hard", root.join("link")).unwrap();
                } else {
                    fs::write(root.join("link"), b"original").unwrap();
                }
            });
            assert_eq!(
                materialize(&registry, "dep", "1", module, &source, &cache).unwrap(),
                root
            );
            assert_eq!(fs::read_link(root.join("link")).unwrap(), Path::new("data"));
            assert_eq!(fs::read(&manifest_path).unwrap(), before);
        }
    }

    fn root_registry(root: &Path) -> Registry {
        let registry = root.join("registry");
        fs::create_dir(&registry).unwrap();
        Registry::LocalPath(registry)
    }

    /// A registry tree is a link anchor in any order (crate::source_links
    /// StoreTrees): a crossing into one the invocation did not materialize
    /// verifies it against its manifest (`<store>/trees/<id>.json`,
    /// repository_store::verify_published_tree) — the kind, digest and link
    /// target of exactly the recorded entries, never modes.
    #[test]
    #[cfg(unix)]
    fn published_registry_trees_verify_against_their_manifest() {
        use crate::repository_store::{
            check_published_tree, published_tree, verify_as_reused, verify_published_tree,
        };
        use std::os::unix::fs::{PermissionsExt, symlink};
        let temp = tempfile::tempdir_in(crate::test_temp::root()).unwrap();
        let registry = root_registry(temp.path());
        let mut archive = tar::Builder::new(Vec::new());
        for (name, kind, link, bytes) in [
            (
                "pkg/BUILD.bazel",
                b'0',
                "",
                b"exports_files(['data'])\n".as_slice(),
            ),
            ("pkg/data", b'0', "", b"original"),
            ("pkg/sub/inner", b'0', "", b"inner"),
            ("pkg/link", b'2', "data", b""),
            ("pkg/sublink", b'2', "sub", b""),
        ] {
            let mut header = tar::Header::new_ustar();
            header.set_mode(0o644);
            header.set_size(bytes.len() as u64);
            header.set_entry_type(tar::EntryType::new(kind));
            header.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
            header.as_mut_bytes()[157..157 + link.len()].copy_from_slice(link.as_bytes());
            header.set_cksum();
            archive.append(&header, bytes).unwrap();
        }
        let archive = archive.into_inner().unwrap();
        fs::write(temp.path().join("source.tar"), &archive).unwrap();
        let source = json!({
            "url": reqwest::Url::from_file_path(temp.path().join("source.tar")).unwrap().as_str(),
            "integrity": sri(&archive),
            "strip_prefix": "pkg",
        })
        .as_object()
        .unwrap()
        .clone();
        let cache = temp.path().join("cache");
        let module = b"module(name='dep',version='1')\n";
        let materialize = || materialize(&registry, "dep", "1", module, &source, &cache).unwrap();
        let root = materialize();
        let store = fs::canonicalize(&cache).unwrap();
        let tree = published_tree(&store, &root.join("sub/inner")).unwrap();
        assert_eq!(tree.kind, "registry");
        assert_eq!(tree.root, root);
        assert_eq!(tree.manifest, root.with_extension("json"));
        verify_published_tree(&tree).unwrap();
        // Modes are no content: still the manifest's tree. The warm check a
        // failed snapshot hit runs (L2-W5h) names the mode; a warm
        // materialization repairs it.
        fs::set_permissions(root.join("data"), fs::Permissions::from_mode(0o600)).unwrap();
        verify_published_tree(&tree).unwrap();
        let mismatch = verify_as_reused(&tree).unwrap_err();
        assert_eq!((mismatch.class, mismatch.path), ("mode", root.join("data")));
        assert_eq!(materialize(), root);
        verify_as_reused(&tree).unwrap();
        // What each tamper does to the tree, and the first differing entry
        // each check names (L2-W5h).
        type Tamper = (&'static str, fn(&Path), &'static str, &'static str);
        let tampers: [Tamper; 6] = [
            (
                "edited file",
                |root| fs::write(root.join("data"), b"tampered").unwrap(),
                "content",
                "data",
            ),
            (
                "retargeted link",
                |root| {
                    fs::remove_file(root.join("link")).unwrap();
                    symlink("BUILD.bazel", root.join("link")).unwrap();
                },
                "link",
                "link",
            ),
            (
                "link replaced by its referent",
                |root| {
                    fs::remove_file(root.join("link")).unwrap();
                    fs::write(root.join("link"), b"original").unwrap();
                },
                "kind",
                "link",
            ),
            (
                "extra file",
                |root| fs::write(root.join("sub/extra"), b"").unwrap(),
                "extra",
                "sub/extra",
            ),
            (
                "missing file",
                |root| fs::remove_file(root.join("sub/inner")).unwrap(),
                "missing",
                "sub/inner",
            ),
            (
                "file replaced by a directory",
                |root| {
                    fs::remove_file(root.join("data")).unwrap();
                    fs::create_dir(root.join("data")).unwrap();
                },
                "kind",
                "data",
            ),
        ];
        for (name, tamper, class, entry) in tampers {
            // The tree is sealed: the tamper gets the owner's write
            // permission on the entry and its directory (restored after).
            crate::repository_store::tampering(&root.join(entry), || tamper(&root));
            let error = verify_published_tree(&tree).unwrap_err();
            assert!(
                error.contains("does not match its manifest"),
                "{name}: {error}"
            );
            for mismatch in [
                check_published_tree(&tree).unwrap_err(),
                verify_as_reused(&tree).unwrap_err(),
            ] {
                assert_eq!(
                    (mismatch.class, mismatch.path.clone()),
                    (class, root.join(entry)),
                    "{name}: {mismatch}"
                );
            }
            // A warm materialization repairs the tree from the verified blob.
            assert_eq!(materialize(), root);
            verify_published_tree(&tree).unwrap();
        }
        // Without its manifest the tree is no publication (no anchor).
        fs::remove_file(&tree.manifest).unwrap();
        assert!(published_tree(&store, &root.join("data")).is_none());
    }

    #[test]
    fn documentary_source_metadata_is_inert_but_retained_in_tree_identity() {
        let temp = tempfile::Builder::new()
            .prefix("archive-docs-")
            .tempdir_in(crate::test_temp::root())
            .unwrap();
        let (registry, mut source) = fixture(temp.path());
        let cache = temp.path().join("cache");
        let module = b"module(name='dep',version='1')\n";
        let first = materialize(&registry, "dep", "1", module, &source, &cache).unwrap();
        let expected = snapshot(&first).unwrap();
        let mut trees = std::collections::BTreeSet::from([first]);
        // Later metadata-only identities must reuse the already verified blob.
        fs::remove_file(temp.path().join("source.tar")).unwrap();
        for value in [
            json!("http://127.0.0.1:9/documentation"),
            json!("not a URL"),
            json!("https://synthetic-user:synthetic-password@invalid.test/docs"),
            Value::Null,
            json!(17),
            json!(true),
            json!(["file:///must-not-read", 42]),
            json!({"url": "http://127.0.0.1:9/must-not-fetch"}),
        ] {
            source.insert("docs_url".into(), value);
            let path = materialize(&registry, "dep", "1", module, &source, &cache).unwrap();
            assert_eq!(snapshot(&path).unwrap(), expected);
            assert!(
                trees.insert(path.clone()),
                "parsed metadata must remain in tree identity"
            );
            assert_eq!(
                materialize(&registry, "dep", "1", module, &source, &cache).unwrap(),
                path
            );
        }
        assert_eq!(
            fs::read_dir(cache.join("downloads/sha256"))
                .unwrap()
                .count(),
            1
        );
    }

    #[test]
    fn documentary_metadata_does_not_admit_other_source_fields_or_skip_integrity() {
        let temp = tempfile::Builder::new()
            .prefix("archive-docs-errors-")
            .tempdir_in(crate::test_temp::root())
            .unwrap();
        let (registry, mut source) = fixture(temp.path());
        let cache = temp.path().join("cache");
        source.insert("docs_url".into(), json!({"anything": [false, null]}));
        source.insert("patch_cmds".into(), json!(["must not execute"]));
        let error = materialize(
            &registry,
            "dep",
            "1",
            b"module(name='dep')",
            &source,
            &cache,
        )
        .unwrap_err();
        assert!(
            error.contains("unsupported archive source field \"patch_cmds\""),
            "{error}"
        );
        assert!(!cache.exists());
        source.remove("patch_cmds");
        source.insert("integrity".into(), json!(sri(b"not the archive")));
        let error = materialize(
            &registry,
            "dep",
            "1",
            b"module(name='dep')",
            &source,
            &cache,
        )
        .unwrap_err();
        assert!(error.contains("integrity"), "{error}");
        assert_eq!(fs::read_dir(cache.join("trees")).unwrap().count(), 0);
    }

    #[test]
    fn sri_algorithms_lengths_padding_and_mismatch() {
        let bytes = b"binary\0\xff";
        for (algorithm, digest) in [
            ("sha1", sha1::Sha1::digest(bytes).to_vec()),
            ("sha256", Sha256::digest(bytes).to_vec()),
            ("sha384", Sha384::digest(bytes).to_vec()),
            ("sha512", Sha512::digest(bytes).to_vec()),
            ("blake3", blake3::hash(bytes).as_bytes().to_vec()),
        ] {
            let sri = format!(
                "{algorithm}-{}",
                base64::engine::general_purpose::STANDARD.encode(digest)
            );
            Integrity::parse(&sri).unwrap().verify(bytes).unwrap();
            Integrity::parse(sri.trim_end_matches('='))
                .unwrap()
                .verify(bytes)
                .unwrap();
            assert!(Integrity::parse(&sri).unwrap().verify(b"wrong").is_err());
        }
        for invalid in [
            "",
            "sha256-YQ==",
            "SHA256-YQ==",
            "sha256-?",
            "sha1-",
            "md5-YQ==",
        ] {
            assert!(Integrity::parse(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn materializes_authoritative_module_and_repairs_tree_and_blob() {
        let temp = tempfile::tempdir().unwrap();
        let (registry, source) = fixture(temp.path());
        let cache = temp.path().join("cache");
        let module = b"module(name=\"dep\",version=\"1\")\n";
        let first = materialize(&registry, "dep", "1", module, &source, &cache).unwrap();
        assert_eq!(fs::read(first.join("MODULE.bazel")).unwrap(), module);
        crate::repository_store::tampering(&first.join("data"), || {
            fs::write(first.join("data"), b"corrupt").unwrap();
            fs::write(first.join("extra"), b"unexpected").unwrap();
        });
        let integrity = Integrity::parse(source["integrity"].as_str().unwrap()).unwrap();
        let blob = cache.join("downloads/sha256").join(hex(&integrity.digest));
        fs::write(&blob, b"bad blob").unwrap();
        let second = materialize(&registry, "dep", "1", module, &source, &cache).unwrap();
        assert_eq!(first, second);
        assert_eq!(fs::read(second.join("data")).unwrap(), b"original");
        assert!(!second.join("extra").exists());
        integrity.verify(&fs::read(blob).unwrap()).unwrap();
        fs::remove_file(temp.path().join("source.tar")).unwrap();
        assert_eq!(
            materialize(&registry, "dep", "1", module, &source, &cache).unwrap(),
            first
        );
        crate::repository_store::tampering(&first.join("data"), || {
            fs::write(first.join("data"), b"corrupt again").unwrap()
        });
        materialize(&registry, "dep", "1", module, &source, &cache).unwrap();
        assert_eq!(fs::read(first.join("data")).unwrap(), b"original");
        assert!(fs::read_dir(cache.join("trees")).unwrap().all(|e| {
            !e.unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".stage-")
        }));
    }

    #[test]
    fn overlay_verified_executable_and_module_replaced_last() {
        let temp = tempfile::tempdir().unwrap();
        let (registry, mut source) = fixture(temp.path());
        let overlays = registry.local_path().unwrap().join("modules/dep/1/overlay");
        fs::create_dir_all(overlays.join("sub")).unwrap();
        fs::write(overlays.join("sub/new"), b"overlay\0").unwrap();
        fs::write(overlays.join("MODULE.bazel"), b"not authoritative").unwrap();
        source.insert(
            "overlay".into(),
            json!({"sub/new": sri(b"overlay\0"), "MODULE.bazel": sri(b"not authoritative")}),
        );
        let root = materialize(
            &registry,
            "dep",
            "1",
            b"authoritative",
            &source,
            &temp.path().join("cache"),
        )
        .unwrap();
        assert_eq!(fs::read(root.join("sub/new")).unwrap(), b"overlay\0");
        assert_eq!(
            fs::read(root.join("MODULE.bazel")).unwrap(),
            b"authoritative"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(root.join("sub/new"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o555
            );
        }
    }

    #[test]
    fn rejects_integrity_and_unsafe_transforms_without_publication() {
        let temp = tempfile::tempdir().unwrap();
        let (registry, source) = fixture(temp.path());
        let cache = temp.path().join("cache");
        for (key, value, expected) in [
            ("integrity", json!(sri(b"wrong")), "integrity mismatch"),
            (
                "patches",
                json!({"../fix.patch": sri(b"patch")}),
                "unsafe registry patch path",
            ),
            (
                "overlay",
                json!({"../outside": sri(b"bad")}),
                "unsafe overlay path",
            ),
        ] {
            let mut invalid = source.clone();
            invalid.insert(key.into(), value);
            assert!(
                materialize(&registry, "dep", "1", b"module", &invalid, &cache)
                    .unwrap_err()
                    .contains(expected)
            );
        }
        assert!(!temp.path().join("outside").exists());
        assert!(fs::read_dir(cache.join("trees")).unwrap().next().is_none());
    }

    #[test]
    fn concurrent_publishers_share_verified_tree() {
        let temp = tempfile::tempdir().unwrap();
        let (registry, source) = fixture(temp.path());
        let cache = temp.path().join("cache");
        std::thread::scope(|scope| {
            let handles: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        materialize(&registry, "dep", "1", b"module", &source, &cache).unwrap()
                    })
                })
                .collect();
            let paths: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
            assert!(paths.windows(2).all(|p| p[0] == p[1]));
        });
        assert_eq!(fs::read_dir(cache.join("trees")).unwrap().count(), 2);
    }

    fn change(path: &str, before: &str, after: &str) -> Vec<u8> {
        format!("diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -1 +1 @@\n-{before}\n+{after}\n").into_bytes()
    }

    #[test]
    fn remote_patches_follow_descriptor_order_after_overlays_before_module() {
        let temp = tempfile::tempdir().unwrap();
        let (registry, mut source) = fixture(temp.path());
        let entry = registry.local_path().unwrap().join("modules/dep/1");
        fs::create_dir_all(entry.join("overlay")).unwrap();
        fs::create_dir_all(entry.join("patches")).unwrap();
        fs::write(entry.join("overlay/data"), b"overlay\n").unwrap();
        source.insert("overlay".into(), json!({"data": sri(b"overlay\n")}));
        let mut first = change("data", "overlay", "first");
        first.extend(change(
            "MODULE.bazel",
            "wrong archive module",
            "remote module",
        ));
        let second = change("data", "first", "second");
        fs::write(entry.join("patches/z-first.patch"), &first).unwrap();
        fs::write(entry.join("patches/a-second.patch"), &second).unwrap();
        // Identity of the earlier engine: the same tuple without the marker.
        let config = registry.read_object("bazel_registry.json").unwrap();
        let legacy = |source: &Map<String, Value>| {
            hex(&Sha256::digest(
                serde_json::to_vec(&(
                    FORMAT,
                    registry.to_string(),
                    "dep",
                    "1",
                    source,
                    &config,
                    b"authoritative\n".as_slice(),
                    LocalPatchPlan::default().cache_identity(),
                ))
                .unwrap(),
            ))
        };
        let cache = temp.path().join("cache");
        // An unpatched module keeps its exact earlier identity.
        let unpatched = source.clone();
        let plain = materialize(
            &registry,
            "dep",
            "1",
            b"authoritative\n",
            &unpatched,
            &cache,
        )
        .unwrap();
        assert_eq!(
            plain.file_name().unwrap().to_str().unwrap(),
            legacy(&unpatched)
        );
        let mut patches = Map::new();
        patches.insert("z-first.patch".into(), json!(sri(&first)));
        patches.insert("a-second.patch".into(), json!(sri(&second)));
        source.insert("patches".into(), Value::Object(patches));
        source.insert("patch_strip".into(), json!(1));
        let root = materialize(&registry, "dep", "1", b"authoritative\n", &source, &cache).unwrap();
        // A patched module never reuses a tree published by the old engine.
        let key = root.file_name().unwrap().to_str().unwrap().to_owned();
        assert_ne!(key, legacy(&source));
        let marked = serde_json::to_vec(&(
            (
                FORMAT,
                registry.to_string(),
                "dep",
                "1",
                &source,
                &config,
                b"authoritative\n".as_slice(),
                LocalPatchPlan::default().cache_identity(),
            ),
            crate::patching::ENGINE,
        ))
        .unwrap();
        assert_eq!(key, hex(&Sha256::digest(marked)));
        assert_eq!(fs::read(root.join("data")).unwrap(), b"second\n");
        assert_eq!(
            fs::read(root.join("MODULE.bazel")).unwrap(),
            b"authoritative\n"
        );
    }

    #[test]
    fn local_patch_snapshot_applies_once_and_changes_cache_identity() {
        use crate::bzlmod::{ModuleFile, PatchOptions};
        let temp = tempfile::tempdir().unwrap();
        let (registry, source) = fixture(temp.path());
        fs::write(temp.path().join("BUILD.bazel"), "").unwrap();
        let mut first_bytes = change("MODULE.bazel", "authoritative", "patched module");
        first_bytes.extend(change("data", "original", "first local"));
        fs::write(temp.path().join("fix.patch"), &first_bytes).unwrap();
        let options = PatchOptions {
            patches: vec!["//:fix.patch".into()],
            patch_strip: 1,
            ..Default::default()
        };
        let first_plan =
            crate::patch_inputs::snapshot(temp.path(), &ModuleFile::default(), &options).unwrap();
        let mut second_bytes = change("MODULE.bazel", "authoritative", "patched module");
        second_bytes.extend(change("data", "original", "second local"));
        fs::write(temp.path().join("fix.patch"), &second_bytes).unwrap();
        let second_plan =
            crate::patch_inputs::snapshot(temp.path(), &ModuleFile::default(), &options).unwrap();
        let cache = temp.path().join("cache");
        let first = materialize_with_patches(
            &registry,
            "dep",
            "1",
            b"authoritative\n",
            &source,
            &cache,
            &first_plan,
        )
        .unwrap();
        assert_eq!(fs::read(first.join("data")).unwrap(), b"first local\n");
        assert_eq!(
            fs::read(first.join("MODULE.bazel")).unwrap(),
            first_plan.apply_module(b"authoritative\n").unwrap()
        );
        fs::remove_file(temp.path().join("source.tar")).unwrap();
        let second = materialize_with_patches(
            &registry,
            "dep",
            "1",
            b"authoritative\n",
            &source,
            &cache,
            &second_plan,
        )
        .unwrap();
        assert_ne!(first, second);
        assert_eq!(fs::read(second.join("data")).unwrap(), b"second local\n");
        assert_eq!(
            fs::read(second.join("MODULE.bazel")).unwrap(),
            b"patched module\n"
        );
        assert_eq!(
            materialize_with_patches(
                &registry,
                "dep",
                "1",
                b"authoritative\n",
                &source,
                &cache,
                &second_plan
            )
            .unwrap(),
            second
        );
    }

    #[test]
    fn patch_failures_discard_stage_and_never_publish_a_repository() {
        let temp = tempfile::tempdir().unwrap();
        let (registry, mut source) = fixture(temp.path());
        let patches = registry.local_path().unwrap().join("modules/dep/1/patches");
        fs::create_dir_all(&patches).unwrap();
        let invalid = change("data", "context not present", "incorrect success");
        fs::write(patches.join("bad.patch"), &invalid).unwrap();
        source.insert("patches".into(), json!({"bad.patch": sri(&invalid)}));
        source.insert("patch_strip".into(), json!(1));
        let cache = temp.path().join("cache");
        assert!(
            materialize(&registry, "dep", "1", b"module", &source, &cache)
                .unwrap_err()
                .contains("cannot apply registry patch")
        );
        assert!(fs::read_dir(cache.join("trees")).unwrap().next().is_none());
        source.insert(
            "patches".into(),
            json!({"bad.patch": sri(b"different bytes")}),
        );
        assert!(
            materialize(&registry, "dep", "1", b"module", &source, &cache)
                .unwrap_err()
                .contains("integrity mismatch")
        );
        assert!(fs::read_dir(cache.join("trees")).unwrap().next().is_none());
    }

    #[test]
    fn local_commands_are_rejected_before_archive_or_cache_access() {
        use crate::bzlmod::{ModuleFile, PatchOptions};
        let temp = tempfile::tempdir().unwrap();
        let (registry, source) = fixture(temp.path());
        let marker = temp.path().join("command-ran");
        let options = PatchOptions {
            patch_cmds: vec![format!("touch {}", marker.display())],
            ..Default::default()
        };
        let plan =
            crate::patch_inputs::snapshot(temp.path(), &ModuleFile::default(), &options).unwrap();
        assert_eq!(plan.apply_module(b"module").unwrap(), b"module");
        fs::remove_file(temp.path().join("source.tar")).unwrap();
        let cache = temp.path().join("cache");
        assert!(
            materialize_with_patches(&registry, "dep", "1", b"module", &source, &cache, &plan)
                .unwrap_err()
                .contains("patch_cmds")
        );
        assert!(!cache.exists());
        assert!(!marker.exists());
    }

    #[test]
    fn reviewer_invalid_urls_rejected_identically_with_cached_blobs() {
        let temp = tempfile::tempdir().unwrap();
        let (registry, source) = fixture(temp.path());
        let warm = temp.path().join("warm");
        materialize(&registry, "dep", "1", b"module", &source, &warm).unwrap();
        for invalid_url in [
            "http://@127.0.0.1:9/source.tar",
            "http://127.0.0.1:9\\source.tar",
        ] {
            let mut invalid = source.clone();
            invalid.insert("url".into(), json!(invalid_url));
            let cold = temp.path().join("cold");
            let warm_error =
                materialize(&registry, "dep", "1", b"module", &invalid, &warm).unwrap_err();
            let cold_error =
                materialize(&registry, "dep", "1", b"module", &invalid, &cold).unwrap_err();
            assert_eq!(warm_error, cold_error);
            assert!(
                !cold.exists(),
                "URL validation must precede cache writes and downloads"
            );
        }
    }

    #[test]
    #[cfg(unix)]
    fn repairs_read_only_directory_tampering() {
        // A read-only tree root (every published tree's: trees are sealed,
        // crate::repository_store::seal_tree; here also a tampered one) does
        // not stop the replacement of a corrupt tree: removal makes
        // directories writable first.
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let (registry, source) = fixture(temp.path());
        let cache = temp.path().join("cache");
        let root = materialize(&registry, "dep", "1", b"module", &source, &cache).unwrap();
        fs::set_permissions(root.join("data"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o500)).unwrap();
        let again = materialize(&registry, "dep", "1", b"module", &source, &cache).unwrap();
        assert_eq!(again, root);
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&root), mode(&root.join("data"))), (0o555, 0o444));
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlink_cache_and_repairs_mode_tampering() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let temp = tempfile::tempdir().unwrap();
        let (registry, source) = fixture(temp.path());
        let cache = temp.path().join("cache");
        fs::create_dir(&cache).unwrap();
        symlink(&cache, temp.path().join("link")).unwrap();
        assert!(
            materialize(
                &registry,
                "dep",
                "1",
                b"module",
                &source,
                &temp.path().join("link")
            )
            .unwrap_err()
            .contains("symlink")
        );
        let root = materialize(&registry, "dep", "1", b"module", &source, &cache).unwrap();
        fs::set_permissions(root.join("data"), fs::Permissions::from_mode(0o755)).unwrap();
        materialize(&registry, "dep", "1", b"module", &source, &cache).unwrap();
        assert_eq!(
            fs::metadata(root.join("data"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o444
        );
    }
}
