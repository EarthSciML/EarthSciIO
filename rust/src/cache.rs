//! The cache fetcher — the seam that ties transport + store + offline + auth +
//! validation together. This is the entry point a Provider (component (b)) or
//! the ESS opener calls: given a resolved URL, it returns a cached blob,
//! fetching + caching it first when necessary.
//!
//! Fetch flow (`spec/cache-format.md` §6):
//! 1. Compute `key = sha256(resolved_url)`.
//! 2. If present **and valid** → return it (a hit takes **no lock**).
//! 3. Otherwise take the per-blob advisory lock, **re-check** (another process
//!    may have just filled it), download to a `tmp/<uuid>.part` staging file,
//!    verify, **atomically rename** into `blobs/`, then write the manifest.
//!
//! Step 2's "valid" has one rung the pure ladder cannot supply: a `file://`
//! entry is rechecked against the file it was ingested from
//! ([`validate::SourceRevalidator`], `spec/cache-format.md` §4 rung 0), so a
//! local file replaced in place is re-ingested instead of served forever from
//! its warm entry (`EarthSciML/EarthSciAST#293`). The rung distinguishes a
//! *replaced* source from a *missing* one from a source this host simply
//! cannot read, and only the first two send the entry back for a re-ingest.
//!
//! Offline (`spec/offline-mode.md`): no transport is constructed; presence +
//! stored `sha256_content` is the only check; a miss raises [`Error::CacheMiss`].
//! Rung 0 does not run there either — offline trades freshness for hermeticity
//! by design (`spec/offline-mode.md` §3), and there is no transport left to
//! re-ingest with.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::auth::{AuthRegistry, AuthResolver};
use crate::clock::now_rfc3339;
use crate::datadir;
use crate::error::{Error, Result};
use crate::key::{cache_key, sha256_file};
use crate::manifest::{AbsentMarker, Manifest, MANIFEST_SCHEMA};
use crate::offline;
use crate::store::{LocalStore, StagingFile, Store, StoreRegistry};
use crate::transport::{
    CdsTransport, Conditional, FetchStatus, FileTransport, HttpTransport, S3Transport, ScopedFetch,
    Transport, TransportRegistry,
};
use crate::validate::{self, CacheDecision, SourceState, Temporal};

/// A resolved cache entry: the blob path plus its manifest.
#[derive(Debug, Clone)]
pub struct CachedBlob {
    /// `sha256(resolved_url)` — the content-addressed cache key.
    pub key: String,
    /// Path to the cached blob on disk.
    pub path: PathBuf,
    /// The blob's manifest (validation + provenance).
    pub manifest: Manifest,
}

/// One fetch request. Build with [`FetchRequest::new`] and the chained setters,
/// or struct-literal with `..Default::default()`.
#[derive(Debug, Clone, Default)]
pub struct FetchRequest<'a> {
    /// The resolved URL (after time-anchor + parameter expansion). Defines the key.
    pub resolved_url: &'a str,
    /// The `.esm` loader that resolved the URL (provenance; optional).
    pub source_loader: Option<&'a str>,
    /// Auth realm to fetch under (looked up in the auth registry; optional).
    pub auth_realm: Option<&'a str>,
    /// The loader's temporal nature, for the TTL rung of validation.
    pub temporal: Option<Temporal>,
    /// A loader-declared content checksum (none today), strongest validity rung.
    pub expected_checksum: Option<&'a str>,
    /// Failover mirror URLs, tried in order after the primary. They share the
    /// **same** cache identity — the key/manifest record the canonical URL.
    pub mirrors: &'a [&'a str],
    /// Opt into absence markers (`spec/cache-format.md` §3.1), for a
    /// store-backed reader to which "not found" is an answer (a Zarr chunk
    /// never written): online, a definitive absence from every source is
    /// recorded; offline, a recorded absence is [`Error::NotFound`] instead of
    /// [`Error::CacheMiss`].
    pub record_absence: bool,
}

impl<'a> FetchRequest<'a> {
    /// A request for `resolved_url` with no extras.
    pub fn new(resolved_url: &'a str) -> Self {
        Self {
            resolved_url,
            ..Default::default()
        }
    }
    /// Set the provenance loader name.
    pub fn loader(mut self, loader: &'a str) -> Self {
        self.source_loader = Some(loader);
        self
    }
    /// Fetch under an auth realm (must be registered).
    pub fn auth_realm(mut self, realm: &'a str) -> Self {
        self.auth_realm = Some(realm);
        self
    }
    /// Set the loader's temporal nature (TTL validation).
    pub fn temporal(mut self, temporal: Temporal) -> Self {
        self.temporal = Some(temporal);
        self
    }
    /// Set a loader-declared content checksum.
    pub fn expected_checksum(mut self, checksum: &'a str) -> Self {
        self.expected_checksum = Some(checksum);
        self
    }
    /// Set failover mirror URLs.
    pub fn mirrors(mut self, mirrors: &'a [&'a str]) -> Self {
        self.mirrors = mirrors;
        self
    }
    /// Opt into absence markers (see [`FetchRequest::record_absence`]).
    pub fn record_absence(mut self, record: bool) -> Self {
        self.record_absence = record;
        self
    }
}

/// The cache fetcher. Cheap to clone the registries it holds; share one across
/// threads behind an `Arc`.
pub struct Cache {
    store: Arc<dyn Store>,
    transports: TransportRegistry,
    auth: AuthRegistry,
    offline: bool,
    verify_on_read: bool,
    revalidate_file_sources: bool,
    /// Rung 0's `(length, mtime)` memo, so a per-tick read loop hashes each
    /// unchanged source once per process rather than once per call.
    revalidator: validate::SourceRevalidator,
}

impl Cache {
    /// Start building a cache.
    pub fn builder() -> CacheBuilder {
        CacheBuilder::new()
    }

    /// A cache with built-in transports + a `local` store at the env-resolved
    /// `$EARTHSCIDATADIR`; offline resolved from `EARTHSCI_OFFLINE`.
    pub fn from_env() -> Result<Cache> {
        CacheBuilder::new().build()
    }

    /// Whether this cache runs offline (cache-only).
    pub fn is_offline(&self) -> bool {
        self.offline
    }

    /// The backing store.
    pub fn store(&self) -> &Arc<dyn Store> {
        &self.store
    }

    /// Fetch (or reuse) the blob for a request. Offline ⇒ cache-only.
    pub fn fetch(&self, req: &FetchRequest) -> Result<CachedBlob> {
        let key = cache_key(req.resolved_url);
        if self.offline {
            self.read_offline(&key, req.resolved_url, req.record_absence)
        } else {
            self.fetch_online(&key, req)
        }
    }

    /// Convenience: a plain offline read of a resolved URL.
    pub fn get_offline(&self, resolved_url: &str) -> Result<CachedBlob> {
        let key = cache_key(resolved_url);
        self.read_offline(&key, resolved_url, false)
    }

    // --- offline ------------------------------------------------------------

    fn read_offline(&self, key: &str, url: &str, record_absence: bool) -> Result<CachedBlob> {
        // Never read the middle of an interrupted refresh.
        self.store.settle(key)?;
        let Some(path) = self.store.get_blob_hinted(key, &ext_from_url(url)) else {
            // The source said "not found" when the cache was warmed; offline
            // that recorded answer stands in for it (`spec/cache-format.md`
            // §3.1). Without one, a miss is a miss.
            if record_absence {
                if let Some(marker) = self.store.get_absent(key)?.filter(|m| m.url == url) {
                    return Err(Error::NotFound {
                        url: url.to_string(),
                        detail: format!(
                            "recorded absent at {} ({})",
                            marker.recorded_at, marker.reason
                        ),
                    });
                }
            }
            return Err(Error::CacheMiss {
                url: url.to_string(),
                key: key.to_string(),
            });
        };
        // A valid entry has a manifest too; treat an entry missing its manifest
        // as a miss rather than returning a blob with no provenance.
        let manifest = self.store.get_meta(key)?.ok_or_else(|| Error::CacheMiss {
            url: url.to_string(),
            key: key.to_string(),
        })?;
        if self.verify_on_read {
            self.verify_integrity(key, &path, &manifest)?;
        }
        Ok(CachedBlob {
            key: key.to_string(),
            path,
            manifest,
        })
    }

    // --- online -------------------------------------------------------------

    fn fetch_online(&self, key: &str, req: &FetchRequest) -> Result<CachedBlob> {
        // Fast path: present + valid → return without taking a lock.
        self.store.settle(key)?;
        let ext = ext_from_url(req.resolved_url);
        if let Some(hit) = self.try_hit(key, req, self.store.get_blob_hinted(key, &ext))? {
            return Ok(hit);
        }
        // Slow path: serialize redundant downloads behind the per-blob lock,
        // then re-check (a racer may have just filled it).
        let _lock = self.store.lock(key)?;
        let blob = self.store.get_blob_hinted(key, &ext);
        let had_blob = blob.is_some();
        if let Some(hit) = self.try_hit(key, req, blob)? {
            return Ok(hit);
        }
        let fetched = self.download_locked(key, req, had_blob);
        if let Err(e) = &fetched {
            if req.record_absence && e.is_not_found() {
                self.store.put_absent(
                    key,
                    &AbsentMarker::new(req.resolved_url, "source reported absent"),
                )?;
            }
        }
        fetched
    }

    /// Return the cached blob only if the validation ladder says `Hit`.
    /// `Revalidate`/`Miss` ⇒ `None` (caller proceeds to download).
    fn try_hit(
        &self,
        key: &str,
        req: &FetchRequest,
        blob: Option<PathBuf>,
    ) -> Result<Option<CachedBlob>> {
        let Some(path) = blob else {
            return Ok(None);
        };
        let Some(manifest) = self.store.get_meta(key)? else {
            return Ok(None);
        };
        match validate::decide(&manifest, req.temporal.as_ref(), req.expected_checksum) {
            CacheDecision::Hit => {
                // Rung 0 (`spec/cache-format.md` §4): the ladder above asks
                // whether a REMOTE source may have changed. A `file://` source
                // is sitting right there, so ask it instead of guessing — the
                // rungs above can only ever answer "immutable" for one (no
                // ETag, no Last-Modified, no `temporal`), which is how a corpus
                // replaced in place kept being served from a warm entry
                // (EarthSciML/EarthSciAST#293).
                if self.revalidate_file_sources {
                    if let Some(src) = local_source_path(req.resolved_url) {
                        // Serve the warm entry only when the source is
                        // provably the file we ingested. Every other verdict
                        // re-ingests, so the transport (or a mirror) does the
                        // real read: `Replaced` is a different file at the same
                        // path (the whole point of the rung); `Missing` and
                        // `Unknown` (nothing at the path, or a path that cannot
                        // be read: no permission, an unmounted filesystem)
                        // cannot vouch for the warm bytes, and serving them
                        // would hide a read failure behind data the consumer
                        // cannot tell from a real read (esm-spec §8.2.1).
                        if self.revalidator.state(&src, &manifest) != SourceState::Current {
                            return Ok(None);
                        }
                    }
                }
                if self.verify_on_read {
                    self.verify_integrity(key, &path, &manifest)?;
                }
                Ok(Some(CachedBlob {
                    key: key.to_string(),
                    path,
                    manifest,
                }))
            }
            CacheDecision::Revalidate | CacheDecision::Miss => Ok(None),
        }
    }

    fn download_locked(&self, key: &str, req: &FetchRequest, had_blob: bool) -> Result<CachedBlob> {
        match self.download_locked_with(key, req, true, had_blob) {
            // Validators survived but the blob did not — a pruned store, a disk
            // cleanup, a partially restored cache, or a caller that evicts blobs
            // between fetches to bound peak disk (exactly what the ISRM runners
            // do to keep one SR pathway resident at a time). The conditional GET
            // can then only ever answer 304 and there is nothing to serve, so the
            // entry would be permanently unfetchable. Retry ONCE without
            // validators. Mirrors the Python fix (EarthSciIO 195610a).
            Err(Error::Integrity { ref detail, .. }) if detail.starts_with("304 Not Modified") => {
                self.download_locked_with(key, req, false, had_blob)
            }
            other => other,
        }
    }

    fn download_locked_with(
        &self,
        key: &str,
        req: &FetchRequest,
        use_validators: bool,
        had_blob: bool,
    ) -> Result<CachedBlob> {
        let prior = self.store.get_meta(key)?;

        // Resolve the auth resolver up front — an unknown realm is a clean error.
        let auth: Option<Arc<dyn AuthResolver>> = match req.auth_realm {
            Some(realm) => Some(self.auth.get(realm).ok_or_else(|| Error::MissingAuth {
                realm: realm.to_string(),
            })?),
            None => None,
        };

        // Ordered sources: the canonical URL first, then failover mirrors.
        let mut sources: Vec<&str> = Vec::with_capacity(1 + req.mirrors.len());
        sources.push(req.resolved_url);
        sources.extend_from_slice(req.mirrors);

        let mut last_err: Option<Error> = None;
        let conditional = prior.as_ref().and_then(|m| {
            let scope = m.validator_url_sha256.as_deref()?;
            (use_validators
                && (m.etag.is_some() || m.last_modified.is_some())
                && req
                    .expected_checksum
                    .is_none_or(|expected| expected.eq_ignore_ascii_case(&m.sha256_content)))
            .then(|| {
                (
                    scope,
                    Conditional {
                        etag: m.etag.clone(),
                        last_modified: m.last_modified.clone(),
                    },
                )
            })
        });
        let validators = conditional
            .as_ref()
            .map(|(scope, conditional)| (*scope, conditional));
        // Track whether EVERY source reported a definitive absence, so the
        // caller can distinguish "the object is not there" from "we could not
        // find out" (see Error::is_not_found).
        let mut attempted = false;
        let mut all_not_found = true;
        for src in sources {
            attempted = true;
            let scheme = scheme_of(src)?.to_ascii_lowercase();
            let Some(transport) = self.transports.get(&scheme) else {
                all_not_found = false; // a registration gap is not an absence
                last_err = Some(Error::UnknownScheme {
                    scheme,
                    url: src.to_string(),
                });
                continue;
            };
            let staging = self.store.new_staging()?;
            match transport.fetch_scoped(src, staging.path(), validators, auth.as_deref()) {
                Ok(fetched)
                    if fetched.result.status == FetchStatus::NotModified
                        && validators.is_none_or(|(scope, _)| {
                            Some(scope) != fetched.validator_url_sha256.as_deref()
                        }) =>
                {
                    all_not_found = false;
                    last_err = Some(Error::Transport {
                        url: src.to_string(),
                        detail: "304 Not Modified on an unconditional request".to_string(),
                    });
                }
                Ok(fetched) => {
                    return self.commit_result(key, req, fetched, prior, staging, had_blob);
                }
                Err(e) => {
                    all_not_found &= e.is_not_found();
                    last_err = Some(e);
                    // staging drops here → the partial file is removed; try the
                    // next mirror.
                }
            }
        }
        Err(Error::AllMirrorsFailed {
            url: req.resolved_url.to_string(),
            detail: last_err
                .as_ref()
                .map(|e| e.to_string())
                .unwrap_or_else(|| "no sources".to_string()),
            // Only a definitive absence propagates. `attempted` guards the
            // no-sources case, and `all_not_found` is false the moment any
            // source failed for a reason that leaves existence unknown — one
            // timed-out mirror might well have had the object.
            not_found: attempted && all_not_found,
        })
    }

    fn commit_result(
        &self,
        key: &str,
        req: &FetchRequest,
        fetched: ScopedFetch,
        prior: Option<Manifest>,
        staging: StagingFile,
        had_blob: bool,
    ) -> Result<CachedBlob> {
        let ScopedFetch {
            result,
            sha_in_transit,
            validator_url_sha256,
        } = fetched;
        match result.status {
            FetchStatus::NotModified => {
                // 304: the existing blob is still valid. Refresh fetched_at +
                // validators; the staging file drops unused.
                let path = self
                    .store
                    .get_blob_hinted(key, &ext_from_url(req.resolved_url))
                    .ok_or_else(|| Error::Integrity {
                        key: key.to_string(),
                        detail: "304 Not Modified but no cached blob present".to_string(),
                    })?;
                let mut manifest = prior.ok_or_else(|| Error::Integrity {
                    key: key.to_string(),
                    detail: "304 Not Modified with no prior manifest".to_string(),
                })?;
                if self.verify_on_read {
                    self.verify_integrity(key, &path, &manifest)?;
                }
                manifest.fetched_at = now_rfc3339();
                if result.etag.is_some() {
                    manifest.etag = result.etag.clone();
                }
                if result.last_modified.is_some() {
                    manifest.last_modified = result.last_modified.clone();
                }
                self.store.put_meta(key, &manifest)?;
                Ok(CachedBlob {
                    key: key.to_string(),
                    path,
                    manifest,
                })
            }
            FetchStatus::Downloaded => {
                let staged_path = staging.path().to_path_buf();
                let bytes = std::fs::metadata(&staged_path)
                    .map_err(|e| Error::io(Some(staged_path.clone()), e))?
                    .len();
                // The digest was hashed while the bytes streamed into staging; a
                // transport that did not hash in transit still gets one here,
                // from the file.
                let sha = match sha_in_transit {
                    Some(sha) => sha,
                    None => sha256_file(&staged_path)
                        .map_err(|e| Error::io(Some(staged_path.clone()), e))?,
                };

                // Loader-declared checksum (none today) is verified before commit.
                if let Some(expected) = req.expected_checksum {
                    if !expected.eq_ignore_ascii_case(&sha) {
                        return Err(Error::Integrity {
                            key: key.to_string(),
                            detail: format!("declared checksum {expected} != downloaded {sha}"),
                        });
                    }
                }

                if let Some(mut old) = prior {
                    // An interrupted publish must leave the old validators unusable.
                    if old.sha256_content != sha && old.validator_url_sha256.take().is_some() {
                        self.store.put_meta(key, &old)?;
                    }
                }
                let manifest = Manifest {
                    auth_realm: req.auth_realm.map(str::to_string),
                    bytes,
                    etag: result.etag.clone(),
                    fetched_at: now_rfc3339(),
                    last_modified: result.last_modified.clone(),
                    schema: MANIFEST_SCHEMA.to_string(),
                    sha256_content: sha,
                    source_loader: req.source_loader.map(str::to_string),
                    // The manifest records the *canonical* URL, never a mirror.
                    url: req.resolved_url.to_string(),
                    validator_url_sha256: validator_url_sha256
                        .filter(|_| result.etag.is_some() || result.last_modified.is_some()),
                };
                let ext = ext_from_url(req.resolved_url);
                let path = self
                    .store
                    .commit_entry(key, staging, &ext, &manifest, had_blob)?;
                // A download always wins over an earlier recorded absence.
                self.store.remove_absent(key)?;
                Ok(CachedBlob {
                    key: key.to_string(),
                    path,
                    manifest,
                })
            }
        }
    }

    fn verify_integrity(&self, key: &str, blob: &Path, manifest: &Manifest) -> Result<()> {
        let len = std::fs::metadata(blob)
            .map_err(|e| Error::io(Some(blob.to_path_buf()), e))?
            .len();
        if len != manifest.bytes {
            return Err(Error::Integrity {
                key: key.to_string(),
                detail: format!("on-disk size {len} != manifest.bytes {}", manifest.bytes),
            });
        }
        let sha = sha256_file(blob).map_err(|e| Error::io(Some(blob.to_path_buf()), e))?;
        if !sha.eq_ignore_ascii_case(&manifest.sha256_content) {
            return Err(Error::Integrity {
                key: key.to_string(),
                detail: format!(
                    "sha256 {sha} != manifest.sha256_content {}",
                    manifest.sha256_content
                ),
            });
        }
        Ok(())
    }
}

/// Extract the URL scheme (the part before `://`).
fn scheme_of(url: &str) -> Result<&str> {
    match url.split_once("://") {
        Some((scheme, _)) if !scheme.is_empty() => Ok(scheme),
        _ => Err(Error::BadUrl {
            url: url.to_string(),
            detail: "missing scheme".to_string(),
        }),
    }
}

/// The local path a `file://` URL names, or `None` for every other scheme —
/// the cache's handle on rung 0 of the validation ladder.
///
/// It goes through the transport's own `file_url_to_path` (`${EARTHSCIDATADIR}`
/// expansion and all) so the file the cache rechecks is exactly the file the
/// transport would re-read. A URL this cannot map is `None`: no recheck, and the
/// entry is served as before.
///
/// It is the CANONICAL url, never a mirror — the same URL the manifest records
/// (`spec/cache-format.md` §3), so the entry is judged against the source it
/// claims to be. The usual `nei2016` shape has it the other way round anyway: a
/// remote canonical with a `file://${EARTHSCIDATADIR}` mirror, which this
/// declines and leaves to the ladder. When the canonical IS the `file://` URL
/// and it is missing or unreadable, `try_hit` re-ingests, mirrors or not: a warm
/// entry is served only while its source is provably current
/// (`spec/cache-format.md` §4.1).
fn local_source_path(url: &str) -> Option<PathBuf> {
    if !scheme_of(url).is_ok_and(|s| s.eq_ignore_ascii_case("file")) {
        return None;
    }
    crate::transport::file_url_to_path(url).ok()
}

/// Pick a debug-only extension from a URL (query/fragment stripped). Empty when
/// there is no clean alphanumeric suffix — lookups never depend on it.
fn ext_from_url(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let last = path.rsplit('/').next().unwrap_or("");
    match last.rsplit_once('.') {
        Some((stem, ext))
            if !stem.is_empty()
                && !ext.is_empty()
                && ext.len() <= 8
                && ext.chars().all(|c| c.is_ascii_alphanumeric()) =>
        {
            ext.to_ascii_lowercase()
        }
        _ => String::new(),
    }
}

/// Builder for [`Cache`].
pub struct CacheBuilder {
    data_dir: Option<PathBuf>,
    store_name: String,
    stores: StoreRegistry,
    user_transports: Vec<Arc<dyn Transport>>,
    builtin_transports: bool,
    auth: AuthRegistry,
    offline: Option<bool>,
    verify_on_read: bool,
    revalidate_file_sources: Option<bool>,
}

impl CacheBuilder {
    /// A builder with the built-in transports (`http`/`https`/`file`, added only
    /// when online), the `local` store selected, and offline + data-dir resolved
    /// from the environment at `build()`.
    pub fn new() -> Self {
        Self {
            data_dir: None,
            store_name: "local".to_string(),
            stores: StoreRegistry::new(),
            user_transports: Vec::new(),
            builtin_transports: true,
            auth: AuthRegistry::new(),
            offline: None,
            verify_on_read: false,
            revalidate_file_sources: None,
        }
    }

    /// Override the cache root (otherwise `$EARTHSCIDATADIR`). Used to point at
    /// the conformance corpus.
    pub fn data_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.data_dir = Some(dir.into());
        self
    }

    /// Force offline (or online), overriding `EARTHSCI_OFFLINE`.
    pub fn offline(mut self, offline: bool) -> Self {
        self.offline = Some(offline);
        self
    }

    /// Re-verify `sha256_content` on read (off by default, on for CI/conformance).
    ///
    /// This checks the **cached blob** against its own manifest — cache-internal
    /// consistency. It is NOT the `file://` source recheck; see
    /// [`revalidate_file_sources`](CacheBuilder::revalidate_file_sources).
    pub fn verify_on_read(mut self, verify: bool) -> Self {
        self.verify_on_read = verify;
        self
    }

    /// Recheck a `file://` entry against the file it was ingested from before
    /// serving it (`spec/cache-format.md` §4 rung 0). **On by default**;
    /// `EARTHSCI_REVALIDATE_FILE=0` is the environment spelling.
    ///
    /// Turning it off restores the behaviour of
    /// `EarthSciML/EarthSciAST#293`: a local file replaced in place is served
    /// from the warm entry forever, silently and greenly. Do it only for a
    /// corpus known to be immutable, and only to save the one extra read — the
    /// `(length, mtime)` memo on [`validate::SourceRevalidator`] already means
    /// that read is paid once per file per process, not once per call.
    pub fn revalidate_file_sources(mut self, revalidate: bool) -> Self {
        self.revalidate_file_sources = Some(revalidate);
        self
    }

    /// Select the store backend by registry name (default `local`).
    pub fn store(mut self, name: impl Into<String>) -> Self {
        self.store_name = name.into();
        self
    }

    /// Register an additional store backend.
    pub fn register_store(mut self, store: Arc<dyn Store>) -> Self {
        self.stores.register(store);
        self
    }

    /// Register an additional transport (e.g. a test transport, or future `s3`).
    /// User transports can override a built-in scheme.
    pub fn register_transport(mut self, transport: Arc<dyn Transport>) -> Self {
        self.user_transports.push(transport);
        self
    }

    /// Omit the built-in `http`/`https`/`file` transports (e.g. a fully custom
    /// transport set, or an offline-only deployment that never fetches).
    pub fn without_builtin_transports(mut self) -> Self {
        self.builtin_transports = false;
        self
    }

    /// Register an auth resolver for a realm.
    pub fn register_auth(mut self, resolver: Arc<dyn AuthResolver>) -> Self {
        self.auth.register(resolver);
        self
    }

    /// Build the cache, resolving the data dir + offline flag from the
    /// environment where not set explicitly.
    pub fn build(mut self) -> Result<Cache> {
        let root = self.data_dir.clone().unwrap_or_else(datadir::data_dir);
        // Provide the default local store if the caller didn't register one.
        if self.stores.get("local").is_none() {
            self.stores.register(Arc::new(LocalStore::new(root)));
        }
        let store = self
            .stores
            .get(&self.store_name)
            .ok_or_else(|| Error::UnknownStore {
                name: self.store_name.clone(),
            })?;
        let offline = offline::is_offline(self.offline);

        // Offline never consults a transport (`spec/offline-mode.md` §2): build
        // none — in particular the reqwest client is not constructed offline.
        let mut transports = TransportRegistry::new();
        if !offline {
            if self.builtin_transports {
                transports.register(Arc::new(HttpTransport::new()));
                transports.register(Arc::new(FileTransport::new()));
                transports.register(Arc::new(CdsTransport::new()));
                transports.register(Arc::new(S3Transport::new()));
            }
            for transport in self.user_transports {
                transports.register(transport);
            }
        }

        Ok(Cache {
            store,
            transports,
            auth: self.auth,
            offline,
            verify_on_read: self.verify_on_read,
            revalidate_file_sources: validate::revalidate_file_sources(
                self.revalidate_file_sources,
            ),
            revalidator: validate::SourceRevalidator::new(),
        })
    }
}

impl Default for CacheBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scheme_parsing() {
        assert_eq!(scheme_of("https://x/y").unwrap(), "https");
        assert_eq!(scheme_of("file:///a/b").unwrap(), "file");
        assert_eq!(scheme_of("s3://bucket/key").unwrap(), "s3");
        assert!(scheme_of("no-scheme").is_err());
    }

    #[test]
    fn ext_extraction() {
        assert_eq!(ext_from_url("https://x/y/20181108.nc"), "nc");
        assert_eq!(ext_from_url("https://x/y.csv?token=abc"), "csv");
        assert_eq!(ext_from_url("https://x/y/data.NC4"), "nc4");
        assert_eq!(ext_from_url("https://x/y/no-extension"), "");
        assert_eq!(ext_from_url("https://x/.hidden"), ""); // empty stem ⇒ no ext
    }

    #[test]
    fn only_file_urls_have_a_local_source() {
        assert_eq!(
            local_source_path("file:///corpus/x.csv"),
            Some(PathBuf::from("/corpus/x.csv"))
        );
        // The transport's own mapping is the arbiter: a URL it cannot turn
        // into a path is one it could never have ingested from either, so
        // cache and transport agree by construction. Both are case-insensitive
        // on the scheme, as Python's `urlsplit` mapping is.
        assert_eq!(
            local_source_path("FILE:///corpus/x.csv"),
            Some(PathBuf::from("/corpus/x.csv"))
        );
        assert_eq!(local_source_path("https://x/y.nc"), None);
        assert_eq!(local_source_path("s3://bucket/key"), None);
        assert_eq!(local_source_path("no-scheme"), None);
    }

    #[test]
    fn unknown_store_is_an_error() {
        let result = Cache::builder().store("nope").offline(true).build();
        assert!(matches!(result, Err(Error::UnknownStore { .. })));
    }
}
