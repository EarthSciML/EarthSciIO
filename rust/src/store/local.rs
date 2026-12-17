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
    // Returns `true` when the prior canonical blob could not be hard-linked and
    // must be moved into the journal (after activation) instead of copied.
    fn stage_refresh(
        &self,
        key: &str,
        dst: &Path,
        staged: StagingFile,
        work: &Path,
    ) -> Result<bool> {
        let pending = work.join("pending");
        create_dir_all(&pending.join("legacy"))?;
        let target = pending.join("target");
        fs::write(&target, dst.file_name().unwrap().as_encoded_bytes())
            .map_err(|e| Error::io(Some(target), e))?;
        if let Some(meta) = read_optional(&self.meta_path(key))? {
            let snapshot = pending.join("manifest");
            fs::write(&snapshot, meta).map_err(|e| Error::io(Some(snapshot), e))?;
        }
        let mut move_prior = false;
        match fs::symlink_metadata(dst) {
            Ok(meta) => {
                let prior = pending.join("prior");
                create_dir_all(&prior)?;
                // A hard link preserves the prior inode without copying a large
                // blob. Shared filesystems can allow replacing a file while
                // denying a hard link to it; the caller then moves the prior
                // blob into the activated journal, which needs no extra space.
                // Until it does, an empty `prior` directory means the canonical
                // slot still holds the prior blob.
                if let Err(err) = fs::hard_link(dst, prior.join("blob")) {
                    if meta.is_dir() {
                        return Err(Error::io(Some(dst.to_path_buf()), err));
                    }
                    move_prior = true;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(Error::io(Some(dst.to_path_buf()), e)),
        }
        let new = pending.join("new");
        staged
            .into_temp()
            .persist(&new)
            .map_err(|e| Error::io(Some(new), e.error))?;
        rename(&pending, &self.rollback_path(key))?;
        Ok(move_prior)
    }

    fn refresh_pending(&self, key: &str, journal: &Path) -> Result<bool> {
        // The manifest is written last. A changed manifest supersedes this
        // journal, including when another binding published it.
        Ok(read_optional(&journal.join("manifest"))? == read_optional(&self.meta_path(key))?)
    }

    fn recover_refresh(&self, key: &str, work: &Path) -> Result<()> {
        let journal = self.rollback_path(key);
        if self.refresh_pending(key, &journal)? {
            let published = !journal
                .join("new")
                .try_exists()
                .map_err(|e| Error::io(Some(journal.clone()), e))?;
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
                    // A prior directory with no blob means the canonical slot
                    // still holds, or an earlier recovery restored, the prior
                    // blob. No prior directory means there was no canonical
                    // blob, so only a published replacement is removed.
                    if published && !prior.try_exists().map_err(|e| Error::io(Some(prior), e))? {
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

impl LocalStore {
    /// Commit `staged` for `key`, then publish its manifest. When
    /// duplicate blob slots must be cleaned up, the commit is journaled until
    /// the manifest is written so that an interrupted refresh rolls back to the
    /// prior blob and manifest (see [`Store::settle`]).
    fn commit(
        &self,
        key: &str,
        staged: StagingFile,
        ext: &str,
        had_blob: bool,
        publish_manifest: impl FnOnce() -> Result<()>,
    ) -> Result<PathBuf> {
        let dir = self.fanout_dir(key);
        create_dir_all(&dir)?;
        let dst = self.blob_path(key, ext);
        // Classify directory entries without following symlinks: a legacy
        // symlink may point into a filesystem that is slow or unreadable.
        let canonical = fs::symlink_metadata(&dst);
        let canonical_missing = canonical
            .as_ref()
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
        let refresh =
            canonical.as_ref().is_ok_and(|meta| !meta.is_dir()) || self.meta_path(key).is_file();
        // A writer may have published a legacy blob before its manifest. A
        // caller that found no blob under the lock lets a first write skip the
        // directory scan.
        let mut legacy = Vec::new();
        if refresh || (canonical_missing && had_blob) {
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
        let dst = if canonical_missing
            && legacy.len() == 1
            && fs::symlink_metadata(&legacy[0]).is_ok_and(|meta| !meta.is_dir())
        {
            legacy.remove(0)
        } else {
            dst
        };
        if legacy.is_empty() {
            staged
                .into_temp()
                .persist(&dst)
                .map_err(|e| Error::io(Some(dst.clone()), e.error))?;
            publish_manifest()?;
            return Ok(dst);
        }
        let work = tempfile::tempdir_in(&dir).map_err(|e| Error::io(Some(dir), e))?;
        let move_prior = self.stage_refresh(key, &dst, staged, work.path())?;
        let journal = self.rollback_path(key);
        let published = (|| {
            if move_prior {
                rename(&dst, &journal.join("prior").join("blob"))?;
            }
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
            // Writing the manifest commits the refresh; until then recovery
            // restores the prior blob slots.
            publish_manifest()?;
            rename(&journal, &work.path().join("retired"))
        })();
        if let Err(err) = published {
            self.recover_refresh(key, work.path())?;
            return Err(err);
        }
        Ok(dst)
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
        self.commit(key, staged, ext, true, || Ok(()))
    }

    fn commit_entry(
        &self,
        key: &str,
        staged: StagingFile,
        ext: &str,
        manifest: &Manifest,
        had_blob: bool,
    ) -> Result<PathBuf> {
        self.commit(key, staged, ext, had_blob, || self.put_meta(key, manifest))
    }

    fn settle(&self, key: &str) -> Result<()> {
        let journal = self.rollback_path(key);
        if !journal
            .try_exists()
            .map_err(|e| Error::io(Some(journal.clone()), e))?
        {
            return Ok(());
        }
        {
            // Compare against a stable journal using a read-only lock file.
            // A changed manifest lets the next writer retire the journal.
            let path = self.lock_path(key);
            let _lock = match fs::File::open(&path) {
                Ok(file) => {
                    FileExt::lock_shared(&file).map_err(|e| Error::io(Some(path), e))?;
                    Some(file)
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(Error::io(Some(path), e)),
            };
            if !journal
                .try_exists()
                .map_err(|e| Error::io(Some(journal.clone()), e))?
                || !self.refresh_pending(key, &journal)?
            {
                return Ok(());
            }
        }
        drop(self.lock(key)?);
        Ok(())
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

    // Leave a duplicate-slot refresh interrupted after publication but before
    // its manifest commits, as a writer killed in that window would.
    fn interrupt_duplicate_refresh(store: &LocalStore, url: &str) -> (PathBuf, PathBuf) {
        let key = crate::key::cache_key(url);
        let canonical = store.blob_path(&key, "nc");
        let legacy = store.blob_path(&key, "bin");
        create_dir_all(&store.fanout_dir(&key)).unwrap();
        fs::write(&canonical, b"prior").unwrap();
        fs::write(&legacy, b"prior").unwrap();
        store
            .put_meta(&key, &manifest(url, &crate::key::sha256_hex(b"prior"), 5))
            .unwrap();
        let _lock = store.lock(&key).unwrap();
        let staged = store.new_staging().unwrap();
        fs::write(staged.path(), b"next!").unwrap();
        let work = tempfile::tempdir_in(store.fanout_dir(&key)).unwrap();
        let journal = store.rollback_path(&key);
        assert!(!store
            .stage_refresh(&key, &canonical, staged, work.path())
            .unwrap());
        rename(&journal.join("new"), &canonical).unwrap();
        rename(
            &legacy,
            &journal.join("legacy").join(legacy.file_name().unwrap()),
        )
        .unwrap();
        // The work directory is the dead writer's; keep it on disk.
        let _ = work.keep();
        (canonical, legacy)
    }

    #[test]
    fn offline_read_rolls_back_an_interrupted_refresh_before_any_writer() {
        let root = tempfile::tempdir().unwrap();
        let store = LocalStore::new(root.path());
        let url = "file:///data.nc";
        let (canonical, legacy) = interrupt_duplicate_refresh(&store, url);

        let cache = crate::Cache::builder()
            .data_dir(root.path())
            .offline(true)
            .verify_on_read(true)
            .build()
            .unwrap();
        let blob = cache.get_offline(url).unwrap();
        assert_eq!(fs::read(&blob.path).unwrap(), b"prior");
        assert_eq!(fs::read(canonical).unwrap(), b"prior");
        assert_eq!(fs::read(legacy).unwrap(), b"prior");
        assert!(!store.rollback_path(&blob.key).exists());
    }

    #[test]
    fn offline_read_uses_a_committed_refresh_without_cleaning_the_journal() {
        let root = tempfile::tempdir().unwrap();
        let store = LocalStore::new(root.path());
        let url = "file:///data.nc";
        let key = crate::key::cache_key(url);
        let (canonical, legacy) = interrupt_duplicate_refresh(&store, url);
        let new = manifest(url, &crate::key::sha256_hex(b"next!"), 5);
        store.put_meta(&key, &new).unwrap();

        let lock_path = store.lock_path(&key);
        let permissions = fs::metadata(&lock_path).unwrap().permissions();
        let mut read_only = permissions.clone();
        read_only.set_readonly(true);
        fs::set_permissions(&lock_path, read_only).unwrap();
        let cache = crate::Cache::builder()
            .data_dir(root.path())
            .offline(true)
            .verify_on_read(true)
            .build()
            .unwrap();
        let result = cache.get_offline(url);
        fs::set_permissions(&lock_path, permissions).unwrap();

        let blob = result.unwrap();
        assert_eq!(blob.path, canonical);
        assert_eq!(blob.manifest, new);
        assert_eq!(fs::read(&blob.path).unwrap(), b"next!");
        assert!(!legacy.exists());
        let journal = store.rollback_path(&key);
        assert!(journal.exists());
        let _lock = store.lock(&key).unwrap();
        assert!(!journal.exists());
    }

    #[test]
    fn duplicate_refresh_commits_blob_and_manifest_together() {
        let root = tempfile::tempdir().unwrap();
        let store = LocalStore::new(root.path());
        let url = "file:///data.nc";
        let key = crate::key::cache_key(url);
        let canonical = store.blob_path(&key, "nc");
        let legacy = store.blob_path(&key, "bin");
        create_dir_all(&store.fanout_dir(&key)).unwrap();
        fs::write(&canonical, b"prior").unwrap();
        fs::write(&legacy, b"legacy").unwrap();
        let old = manifest(url, &crate::key::sha256_hex(b"prior"), 5);
        store.put_meta(&key, &old).unwrap();

        let staged = store.new_staging().unwrap();
        fs::write(staged.path(), b"next!").unwrap();
        let new = manifest(url, &crate::key::sha256_hex(b"next!"), 5);
        let result = store.commit(&key, staged, "nc", true, || {
            assert_eq!(fs::read(&canonical).unwrap(), b"next!");
            assert!(!legacy.exists());
            let backup = store.rollback_path(&key).join("legacy");
            assert_eq!(
                fs::read(backup.join(legacy.file_name().unwrap())).unwrap(),
                b"legacy"
            );
            assert_eq!(store.get_meta(&key).unwrap().unwrap(), old);
            Err(Error::io(
                Some(store.meta_path(&key)),
                std::io::Error::other("injected manifest write failure"),
            ))
        });
        assert!(matches!(
            result,
            Err(Error::Io { path: Some(path), source })
                if path == store.meta_path(&key)
                    && source.to_string() == "injected manifest write failure"
        ));
        assert_eq!(fs::read(&canonical).unwrap(), b"prior");
        assert_eq!(fs::read(&legacy).unwrap(), b"legacy");
        assert_eq!(store.get_meta(&key).unwrap().unwrap(), old);
        assert!(!store.rollback_path(&key).exists());

        let staged = store.new_staging().unwrap();
        fs::write(staged.path(), b"next!").unwrap();
        let path = store.commit_entry(&key, staged, "nc", &new, true).unwrap();
        assert_eq!(path, canonical);
        assert_eq!(fs::read(&canonical).unwrap(), b"next!");
        assert!(!legacy.exists());
        assert_eq!(store.get_meta(&key).unwrap().unwrap(), new);
        assert!(!store.rollback_path(&key).exists());
    }

    #[test]
    fn interrupted_moved_prior_blob_is_restored() {
        // When the prior blob could not be hard-linked it is moved into the
        // journal; dying before the replacement lands must restore it.
        let root = tempfile::tempdir().unwrap();
        let store = LocalStore::new(root.path());
        let url = "file:///data.nc";
        let key = crate::key::cache_key(url);
        let canonical = store.blob_path(&key, "nc");
        let legacy = store.blob_path(&key, "bin");
        create_dir_all(&store.fanout_dir(&key)).unwrap();
        fs::write(&canonical, b"prior").unwrap();
        fs::write(&legacy, b"prior").unwrap();
        store
            .put_meta(&key, &manifest(url, &crate::key::sha256_hex(b"prior"), 5))
            .unwrap();
        {
            let _lock = store.lock(&key).unwrap();
            let staged = store.new_staging().unwrap();
            fs::write(staged.path(), b"next!").unwrap();
            let work = tempfile::tempdir_in(store.fanout_dir(&key)).unwrap();
            store
                .stage_refresh(&key, &canonical, staged, work.path())
                .unwrap();
            let journal = store.rollback_path(&key);
            // Emulate the no-hard-link path: the prior blob lives only in the
            // journal while the replacement is still staged.
            fs::remove_file(journal.join("prior").join("blob")).unwrap();
            rename(&canonical, &journal.join("prior").join("blob")).unwrap();
            let _ = work.keep();
        }
        store.settle(&key).unwrap();
        assert_eq!(fs::read(&canonical).unwrap(), b"prior");
        assert_eq!(fs::read(&legacy).unwrap(), b"prior");
        assert!(!store.rollback_path(&key).exists());
    }

    #[test]
    fn first_write_without_a_prior_blob_skips_the_scan() {
        let root = tempfile::tempdir().unwrap();
        let store = LocalStore::new(root.path());
        let url = "file:///data.nc";
        let key = crate::key::cache_key(url);
        // A stray legacy blob the caller did not see under its lock is left
        // alone: the caller vouched that no blob existed.
        create_dir_all(&store.fanout_dir(&key)).unwrap();
        let legacy = store.blob_path(&key, "bin");
        fs::write(&legacy, b"stray").unwrap();
        let staged = store.new_staging().unwrap();
        fs::write(staged.path(), b"fresh").unwrap();
        let m = manifest(url, &crate::key::sha256_hex(b"fresh"), 5);
        let path = store.commit_entry(&key, staged, "nc", &m, false).unwrap();
        assert_eq!(path, store.blob_path(&key, "nc"));
        assert!(legacy.exists());

        // With a blob seen under the lock, the lone legacy slot is refreshed
        // in place instead.
        let root = tempfile::tempdir().unwrap();
        let store = LocalStore::new(root.path());
        create_dir_all(&store.fanout_dir(&key)).unwrap();
        let legacy = store.blob_path(&key, "bin");
        fs::write(&legacy, b"stray").unwrap();
        let staged = store.new_staging().unwrap();
        fs::write(staged.path(), b"fresh").unwrap();
        let path = store.commit_entry(&key, staged, "nc", &m, true).unwrap();
        assert_eq!(path, legacy);
        assert_eq!(fs::read(&legacy).unwrap(), b"fresh");
    }

    #[cfg(unix)]
    #[test]
    fn lone_legacy_symlink_is_replaced_without_following_it() {
        let root = tempfile::tempdir().unwrap();
        let store = LocalStore::new(root.path());
        let key = crate::key::cache_key("file:///data.nc");
        create_dir_all(&store.fanout_dir(&key)).unwrap();
        let legacy = store.blob_path(&key, "bin");
        // A dangling target stands in for an unreachable corpus.
        std::os::unix::fs::symlink(root.path().join("gone/data.nc"), &legacy).unwrap();
        let staged = store.new_staging().unwrap();
        fs::write(staged.path(), b"fresh").unwrap();
        let path = store.commit_blob(&key, staged, "nc").unwrap();
        assert_eq!(path, legacy);
        assert!(!fs::symlink_metadata(&legacy).unwrap().is_symlink());
        assert_eq!(fs::read(&legacy).unwrap(), b"fresh");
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
