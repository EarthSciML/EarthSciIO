//! The `local` store backend (`spec/cache-format.md` §2): the
//! `$EARTHSCIDATADIR` filesystem layout, advisory `flock`, and atomic rename.
//!
//! ```text
//! $EARTHSCIDATADIR/
//!   v1/                                  # cache-format version
//!     blobs/<key[:2]>/<key>.<ext>        # the downloaded file
//!     meta/<key>.json                    # the manifest
//!     absent/<key>.json                  # an absence marker (§3.1)
//!     locks/<key>.lock                   # per-blob advisory lock
//!     tmp/<uuid>.part                    # atomic-rename staging
//! ```

use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};

use fs2::FileExt;

use super::{BlobLock, StagingFile, Store};
use crate::error::{Error, Result};
use crate::manifest::{AbsentMarker, Manifest};

/// Cache-format version directory. Bumping it invalidates the whole cache by
/// changing one path segment (`spec/cache-format.md` §2).
pub const CACHE_VERSION: &str = "v1";

/// Filesystem-backed content-addressed store rooted at `$EARTHSCIDATADIR`.
pub struct LocalStore {
    root: PathBuf,
}

impl LocalStore {
    /// A store rooted at `root` (the `$EARTHSCIDATADIR` value).
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// A store rooted at the env-resolved `$EARTHSCIDATADIR`.
    pub fn from_env() -> Self {
        Self::new(crate::datadir::data_dir())
    }

    /// The cache root (`$EARTHSCIDATADIR`).
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn version_dir(&self) -> PathBuf {
        self.root.join(CACHE_VERSION)
    }

    fn fanout_dir(&self, key: &str) -> PathBuf {
        self.version_dir().join("blobs").join(&key[..2])
    }

    fn blob_path(&self, key: &str, ext: &str) -> PathBuf {
        let name = if ext.is_empty() {
            key.to_string()
        } else {
            format!("{key}.{ext}")
        };
        self.fanout_dir(key).join(name)
    }

    fn meta_dir(&self) -> PathBuf {
        self.version_dir().join("meta")
    }

    fn meta_path(&self, key: &str) -> PathBuf {
        self.meta_dir().join(format!("{key}.json"))
    }

    fn absent_path(&self, key: &str) -> PathBuf {
        self.version_dir()
            .join("absent")
            .join(format!("{key}.json"))
    }

    fn lock_path(&self, key: &str) -> PathBuf {
        self.version_dir().join("locks").join(format!("{key}.lock"))
    }

    fn tmp_dir(&self) -> PathBuf {
        self.version_dir().join("tmp")
    }

    fn rollback_path(&self, key: &str) -> PathBuf {
        self.fanout_dir(key).join(format!(".rollback-{key}"))
    }

    // Activate the journal only once it contains everything needed to undo
    // publication. A rename out of the journal then records publication itself.
    fn stage_refresh(&self, key: &str, dst: &Path, staged: StagingFile, work: &Path) -> Result<()> {
        let pending = work.join("pending");
        create_dir_all(&pending.join("legacy"))?;
        let target = pending.join("target");
        fs::write(&target, dst.file_name().unwrap().as_encoded_bytes())
            .map_err(|e| Error::io(Some(target), e))?;
        if let Some(meta) = read_optional(&self.meta_path(key))? {
            let snapshot = pending.join("manifest");
            fs::write(&snapshot, meta).map_err(|e| Error::io(Some(snapshot), e))?;
        }
        match fs::symlink_metadata(dst) {
            Ok(meta) => {
                let prior = pending.join("prior");
                create_dir_all(&prior)?;
                let backup = prior.join("blob");
                // Hard links avoid copying large blobs. Shared filesystems can
                // allow replacement of a readable file while denying hard links.
                fs::hard_link(dst, &backup)
                    .or_else(|err| {
                        if meta.is_file() {
                            fs::copy(dst, &backup).map(|_| ())
                        } else {
                            Err(err)
                        }
                    })
                    .map_err(|e| Error::io(Some(dst.to_path_buf()), e))?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(Error::io(Some(dst.to_path_buf()), e)),
        }
        let new = pending.join("new");
        staged
            .into_temp()
            .persist(&new)
            .map_err(|e| Error::io(Some(new), e.error))?;
        rename(&pending, &self.rollback_path(key))
    }

    fn recover_refresh(&self, key: &str, work: &Path) -> Result<()> {
        let journal = self.rollback_path(key);
        // A different binding can publish a new manifest after a Rust writer
        // exits. In that case the journal belongs to an older cache entry.
        if !journal
            .join("new")
            .try_exists()
            .map_err(|e| Error::io(Some(journal.clone()), e))?
            && read_optional(&journal.join("manifest"))? == read_optional(&self.meta_path(key))?
        {
            let target = journal.join("target");
            let name = fs::read_to_string(&target).map_err(|e| Error::io(Some(target), e))?;
            if Path::new(&name).file_name() != Some(std::ffi::OsStr::new(&name))
                || !matches_blob_key(&name, key)
            {
                return Err(Error::Integrity {
                    key: key.to_string(),
                    detail: "invalid rollback target".into(),
                });
            }
            let dir = self.fanout_dir(key);
            let dst = dir.join(name);
            let prior = journal.join("prior");
            match fs::symlink_metadata(prior.join("blob")) {
                Ok(_) => rename(&prior.join("blob"), &dst)?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    // A prior directory with no blob means an earlier recovery
                    // already restored the canonical slot.
                    if !prior.try_exists().map_err(|e| Error::io(Some(prior), e))? {
                        remove_if_present(&dst)?;
                    }
                }
                Err(e) => return Err(Error::io(Some(prior), e)),
            }
            let legacy = journal.join("legacy");
            for entry in fs::read_dir(&legacy).map_err(|e| Error::io(Some(legacy.clone()), e))? {
                let entry = entry.map_err(|e| Error::io(Some(legacy.clone()), e))?;
                rename(&entry.path(), &dir.join(entry.file_name()))?;
            }
        }
        rename(&journal, &work.join("retired"))
    }

    /// Find the blob for `key` regardless of its (debug-only) extension. The
    /// filesystem is the index — there is no separate database.
    fn find_blob(&self, key: &str) -> Option<PathBuf> {
        let dir = self.fanout_dir(key);
        for entry in fs::read_dir(&dir).ok()?.flatten() {
            let name = entry.file_name();
            if matches_blob_key(&name.to_string_lossy(), key) {
                return Some(entry.path());
            }
        }
        None
    }
}

fn matches_blob_key(name: &str, key: &str) -> bool {
    name == key
        || name
            .strip_prefix(key)
            .is_some_and(|rest| rest.starts_with('.'))
}

fn create_dir_all(path: &Path) -> Result<()> {
    fs::create_dir_all(path).map_err(|e| Error::io(Some(path.to_path_buf()), e))
}

fn rename(from: &Path, to: &Path) -> Result<()> {
    fs::rename(from, to).map_err(|e| Error::io(Some(to.to_path_buf()), e))
}

fn read_optional(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(data) => Ok(Some(data)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::io(Some(path.to_path_buf()), e)),
    }
}

/// Write `bytes` to `dst` atomically: stage in the same directory, then rename,
/// so a reader never sees a torn JSON document.
fn write_atomic(dst: &Path, bytes: &[u8]) -> Result<()> {
    let dir = dst.parent().expect("a cache path has a parent");
    create_dir_all(dir)?;
    let mut tmp = tempfile::Builder::new()
        .prefix(".meta-")
        .suffix(".json.part")
        .tempfile_in(dir)
        .map_err(|e| Error::io(Some(dir.to_path_buf()), e))?;
    use std::io::Write as _;
    tmp.write_all(bytes)
        .map_err(|e| Error::io(Some(tmp.path().to_path_buf()), e))?;
    tmp.flush()
        .map_err(|e| Error::io(Some(tmp.path().to_path_buf()), e))?;
    tmp.persist(dst)
        .map_err(|e| Error::io(Some(dst.to_path_buf()), e.error))?;
    Ok(())
}

/// Remove `path`, treating "already gone" as success.
fn remove_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::io(Some(path.to_path_buf()), e)),
    }
}

impl Store for LocalStore {
    fn name(&self) -> &str {
        "local"
    }

    fn exists(&self, key: &str) -> bool {
        self.find_blob(key).is_some()
    }

    fn get_blob(&self, key: &str) -> Option<PathBuf> {
        self.find_blob(key)
    }

    fn get_blob_hinted(&self, key: &str, ext: &str) -> Option<PathBuf> {
        // The write path names the blob `<key>.<ext>` (or bare `<key>`), so a
        // warm hit is one or two metadata probes, never a directory scan. The
        // scan stays as the fallback for a blob committed under a different
        // URL's extension (e.g. a mirror), and it is what renders the miss
        // verdict — the probes can only accelerate a hit.
        let hinted = self.blob_path(key, ext);
        if fs::metadata(&hinted).is_ok() {
            return Some(hinted);
        }
        if !ext.is_empty() {
            let bare = self.blob_path(key, "");
            if fs::metadata(&bare).is_ok() {
                return Some(bare);
            }
        }
        self.find_blob(key)
    }

    fn get_meta(&self, key: &str) -> Result<Option<Manifest>> {
        read_optional(&self.meta_path(key))?
            .map(|data| Manifest::from_json_bytes(&data))
            .transpose()
    }

    fn put_meta(&self, key: &str, manifest: &Manifest) -> Result<()> {
        write_atomic(&self.meta_path(key), &manifest.to_json_bytes()?)
    }

    fn new_staging(&self) -> Result<StagingFile> {
        let dir = self.tmp_dir();
        create_dir_all(&dir)?;
        let temp = tempfile::Builder::new()
            .prefix("dl-")
            .suffix(".part")
            .tempfile_in(&dir)
            .map_err(|e| Error::io(Some(dir), e))?;
        Ok(StagingFile::new(temp))
    }

    fn commit_blob(&self, key: &str, staged: StagingFile, ext: &str) -> Result<PathBuf> {
        let dir = self.fanout_dir(key);
        create_dir_all(&dir)?;
        let dst = self.blob_path(key, ext);
        let canonical = fs::symlink_metadata(&dst);
        let canonical_is_file = canonical.as_ref().is_ok_and(|meta| meta.is_file());
        let canonical_missing = canonical
            .as_ref()
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
        let refresh = canonical_is_file
            || self.meta_path(key).is_file()
            || canonical
                .as_ref()
                .is_ok_and(|meta| meta.is_symlink() && dst.is_file());
        // A writer may have published a legacy blob before its manifest.
        let mut legacy = Vec::new();
        if refresh || (canonical_missing && self.find_blob(key).is_some()) {
            let entries = fs::read_dir(&dir).map_err(|e| Error::io(Some(dir.clone()), e))?;
            for entry in entries {
                let entry = entry.map_err(|e| Error::io(Some(dir.clone()), e))?;
                if matches_blob_key(&entry.file_name().to_string_lossy(), key)
                    && entry.path() != dst
                {
                    legacy.push(entry.path());
                }
            }
        }
        // Match Julia: keep a lone legacy blob at the path readers already hold.
        let dst = if canonical_missing && legacy.len() == 1 && legacy[0].is_file() {
            legacy.remove(0)
        } else {
            dst
        };
        if legacy.is_empty() {
            staged
                .into_temp()
                .persist(&dst)
                .map_err(|e| Error::io(Some(dst.clone()), e.error))?;
            return Ok(dst);
        }
        let work = tempfile::tempdir_in(&dir).map_err(|e| Error::io(Some(dir), e))?;
        self.stage_refresh(key, &dst, staged, work.path())?;
        let journal = self.rollback_path(key);
        let published = (|| {
            rename(&journal.join("new"), &dst)?;
            legacy.sort_unstable();
            for path in legacy {
                let ty = match fs::symlink_metadata(&path) {
                    Ok(meta) => meta.file_type(),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(Error::io(Some(path), e)),
                };
                if ty.is_dir() {
                    // Preserve the existing error for an invalid blob directory.
                    remove_if_present(&path)?;
                } else {
                    let backup = journal.join("legacy").join(path.file_name().unwrap());
                    fs::rename(&path, backup).map_err(|e| Error::io(Some(path), e))?;
                }
            }
            rename(&journal, &work.path().join("retired"))
        })();
        if let Err(err) = published {
            self.recover_refresh(key, work.path())?;
            return Err(err);
        }
        Ok(dst)
    }

    fn get_absent(&self, key: &str) -> Result<Option<AbsentMarker>> {
        let path = self.absent_path(key);
        match fs::read(&path) {
            Ok(data) => Ok(Some(AbsentMarker::from_json_bytes(&data)?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Error::io(Some(path), e)),
        }
    }

    fn put_absent(&self, key: &str, marker: &AbsentMarker) -> Result<()> {
        // Invalidate the old entry before publishing the marker.
        while let Some(blob) = self.find_blob(key) {
            remove_if_present(&blob)?;
        }
        remove_if_present(&self.meta_path(key))?;
        write_atomic(&self.absent_path(key), &marker.to_json_bytes()?)
    }

    fn remove_absent(&self, key: &str) -> Result<()> {
        remove_if_present(&self.absent_path(key))
    }

    fn lock(&self, key: &str) -> Result<BlobLock> {
        let path = self.lock_path(key);
        if let Some(parent) = path.parent() {
            create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| Error::io(Some(path.clone()), e))?;
        // Blocking exclusive flock; released when the BlobLock (fd) drops.
        file.lock_exclusive()
            .map_err(|e| Error::io(Some(path), e))?;
        let journal = self.rollback_path(key);
        if journal
            .try_exists()
            .map_err(|e| Error::io(Some(journal.clone()), e))?
        {
            let dir = self.fanout_dir(key);
            let work = tempfile::tempdir_in(&dir).map_err(|e| Error::io(Some(dir), e))?;
            self.recover_refresh(key, work.path())?;
        }
        Ok(BlobLock::new(file))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_root() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "esio-store-test-{}-{}",
            std::process::id(),
            // a per-call counter avoids collisions between tests in this binary
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        dir
    }
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    fn manifest(key_url: &str, sha: &str, n: u64) -> Manifest {
        Manifest {
            auth_realm: None,
            bytes: n,
            etag: None,
            fetched_at: "2026-06-26T00:00:00Z".to_string(),
            last_modified: None,
            schema: crate::manifest::MANIFEST_SCHEMA.to_string(),
            sha256_content: sha.to_string(),
            source_loader: None,
            url: key_url.to_string(),
            validator_url_sha256: None,
        }
    }

    #[test]
    fn put_then_get_blob_and_meta_roundtrip() {
        let root = tmp_root();
        let store = LocalStore::new(&root);
        let key = crate::key::cache_key("https://x/y.nc");

        // Stage some bytes (write through the staging path), commit, read back.
        let staging = store.new_staging().unwrap();
        fs::write(staging.path(), b"hello-bytes").unwrap();
        let blob = store.commit_blob(&key, staging, "nc").unwrap();
        assert!(blob.exists());
        assert_eq!(
            blob.file_name().unwrap().to_string_lossy(),
            format!("{key}.nc")
        );
        assert_eq!(store.get_blob(&key).unwrap(), blob);
        assert!(store.exists(&key));

        let m = manifest(
            "https://x/y.nc",
            &crate::key::sha256_hex(b"hello-bytes"),
            11,
        );
        store.put_meta(&key, &m).unwrap();
        assert_eq!(store.get_meta(&key).unwrap().unwrap(), m);

        // find_blob works regardless of extension.
        assert!(store.get_blob("deadbeef").is_none());

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn hinted_lookup_matches_scan() {
        let root = tmp_root();
        let store = LocalStore::new(&root);

        // Blob committed WITH an extension: the right hint and the empty hint
        // probe it, a wrong hint falls back to the scan — all the same path.
        let key = crate::key::cache_key("https://x/hinted.nc");
        let staging = store.new_staging().unwrap();
        fs::write(staging.path(), b"b").unwrap();
        let blob = store.commit_blob(&key, staging, "nc").unwrap();
        assert_eq!(store.get_blob_hinted(&key, "nc").unwrap(), blob);
        assert_eq!(store.get_blob_hinted(&key, "csv").unwrap(), blob);
        assert_eq!(store.get_blob_hinted(&key, "").unwrap(), blob);

        // Blob committed WITHOUT an extension (e.g. a zarr `.zarray` object).
        let bare_key = crate::key::cache_key("https://x/store.zarr/.zarray");
        let staging = store.new_staging().unwrap();
        fs::write(staging.path(), b"b").unwrap();
        let bare = store.commit_blob(&bare_key, staging, "").unwrap();
        assert_eq!(store.get_blob_hinted(&bare_key, "nc").unwrap(), bare);
        assert_eq!(store.get_blob_hinted(&bare_key, "").unwrap(), bare);

        // A hint never turns a miss into a hit.
        assert!(store.get_blob_hinted("deadbeef", "nc").is_none());
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn failed_publish_keeps_the_legacy_blob() {
        let tmp = tempfile::tempdir().unwrap();
        let store = LocalStore::new(tmp.path());
        let url = "file:///data.nc";
        let key = crate::key::cache_key(url);
        let staged = store.new_staging().unwrap();
        fs::write(staged.path(), b"legacy").unwrap();
        let old = store.commit_blob(&key, staged, "bin").unwrap();
        store
            .put_meta(&key, &manifest(url, &crate::key::sha256_hex(b"legacy"), 6))
            .unwrap();

        let staged = store.new_staging().unwrap();
        fs::remove_file(staged.path()).unwrap();
        assert!(store.commit_blob(&key, staged, "nc").is_err());
        assert_eq!(store.get_blob_hinted(&key, "nc"), Some(old.clone()));
        assert_eq!(fs::read(old).unwrap(), b"legacy");
    }

    #[test]
    fn failed_publish_keeps_both_blob_slots() {
        let root = tempfile::tempdir().unwrap();
        let store = LocalStore::new(root.path());
        let key = crate::key::cache_key("file:///data.nc");
        let canonical = store.blob_path(&key, "nc");
        let legacy = store.blob_path(&key, "bin");
        create_dir_all(&store.fanout_dir(&key)).unwrap();
        fs::write(&canonical, b"canonical").unwrap();
        fs::write(&legacy, b"legacy").unwrap();

        let staged = store.new_staging().unwrap();
        fs::remove_file(staged.path()).unwrap();
        assert!(store.commit_blob(&key, staged, "nc").is_err());
        assert_eq!(fs::read(canonical).unwrap(), b"canonical");
        assert_eq!(fs::read(legacy).unwrap(), b"legacy");
    }

    #[test]
    fn lock_recovers_an_interrupted_duplicate_refresh() {
        let root = tempfile::tempdir().unwrap();
        let store = LocalStore::new(root.path());
        let key = crate::key::cache_key("file:///data.nc");
        let canonical = store.blob_path(&key, "nc");
        let legacy = store.blob_path(&key, "bin");
        let journal = store.rollback_path(&key);
        create_dir_all(&store.fanout_dir(&key)).unwrap();
        fs::write(&canonical, b"canonical").unwrap();
        fs::write(&legacy, b"legacy").unwrap();
        {
            let _lock = store.lock(&key).unwrap();
            let staged = store.new_staging().unwrap();
            fs::write(staged.path(), b"interrupted").unwrap();
            let work = tempfile::tempdir_in(store.fanout_dir(&key)).unwrap();
            store
                .stage_refresh(&key, &canonical, staged, work.path())
                .unwrap();
            rename(&journal.join("new"), &canonical).unwrap();
            rename(
                &legacy,
                &journal.join("legacy").join(legacy.file_name().unwrap()),
            )
            .unwrap();
        }

        let _lock = store.lock(&key).unwrap();
        assert_eq!(fs::read(canonical).unwrap(), b"canonical");
        assert_eq!(fs::read(legacy).unwrap(), b"legacy");
        assert!(!journal.exists());
    }

    #[test]
    fn fanout_uses_first_two_hex_chars() {
        let store = LocalStore::new("/cache");
        let key = "abcdef0000000000000000000000000000000000000000000000000000000000";
        assert_eq!(
            store.blob_path(key, "nc"),
            PathBuf::from(format!("/cache/v1/blobs/ab/{key}.nc"))
        );
        assert_eq!(
            store.meta_path(key),
            PathBuf::from(format!("/cache/v1/meta/{key}.json"))
        );
        assert_eq!(
            store.lock_path(key),
            PathBuf::from(format!("/cache/v1/locks/{key}.lock"))
        );
    }

    #[test]
    fn lock_is_acquired_and_released() {
        let root = tmp_root();
        let store = LocalStore::new(&root);
        let key = crate::key::cache_key("lock-test");
        {
            let _g = store.lock(&key).unwrap();
            // A second lock on a *separate* fd would block; we only assert the
            // happy path here (cross-thread contention is covered in tests/).
        }
        // After drop, re-locking succeeds immediately.
        let _g2 = store.lock(&key).unwrap();
        fs::remove_dir_all(&root).ok();
    }
}
