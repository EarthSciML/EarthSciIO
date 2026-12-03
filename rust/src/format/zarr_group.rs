#[cfg(not(target_arch = "wasm32"))]
use std::any::Any;
use std::sync::{Arc, Mutex};

use zarrs::storage::byte_range::ByteRangeIterator;
use zarrs::storage::{
    Bytes, MaybeBytes, MaybeBytesIterator, OffsetBytesIterator, ReadableStorageTraits,
    ReadableWritableStorageTraits, StorageError, StoreKey, StorePrefix, WritableStorageTraits,
};

use super::zarr_stream::{get_json, MANIFEST_KEY};
use super::zarr_write::err;
use crate::error::Result;

/// A view of a Zarr v3 group within a shared store. Pass it to
/// [`ZarrStreamWriter`](super::ZarrStreamWriter) or the writer's read-back
/// functions to keep each grid's arrays and manifest under its group path.
pub struct ZarrGroupStore<S> {
    inner: Arc<S>,
    prefix: StorePrefix,
}

impl<S> ZarrGroupStore<S> {
    /// Open a view of an existing group without touching storage. `group` is
    /// relative to the store root, for example `components/atmosphere`.
    ///
    /// # Errors
    /// Returns [`Error::Format`](crate::Error::Format) for an invalid path.
    pub fn open(store: Arc<S>, group: &str) -> Result<Arc<Self>> {
        if !group.split('/').all(valid_output_name) {
            return Err(err(format!("invalid Zarr output group path {group:?}")));
        }
        let prefix = StorePrefix::new(format!("{group}/")).map_err(|e| err(e.to_string()))?;
        Ok(Arc::new(Self {
            inner: store,
            prefix,
        }))
    }

    fn key(&self, key: &StoreKey) -> std::result::Result<StoreKey, StorageError> {
        if key.as_str().is_empty() {
            return Ok(StoreKey::from(&self.prefix));
        }
        Ok(StoreKey::new(format!("{}{key}", self.prefix))?)
    }
}

impl<S: ReadableWritableStorageTraits + 'static> ZarrGroupStore<S> {
    /// Prepare a group for a new writer, preserving existing parent attributes.
    /// Use [`Self::open`] for contributors, resume, and read-back.
    ///
    /// With a `FilesystemStore`, missing parents are published atomically across
    /// processes. Other stores serialize parent creation within this process.
    /// Use [`Self::create_with`] for a backend with a conditional put if several
    /// processes can initialize the same parent.
    ///
    /// # Errors
    /// Returns [`Error::Format`](crate::Error::Format) for invalid paths,
    /// existing streams, node collisions, or storage failures.
    pub fn create(store: Arc<S>, group: &str) -> Result<Arc<Self>> {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(fs) =
            (store.as_ref() as &dyn Any).downcast_ref::<zarrs::filesystem::FilesystemStore>()
        {
            return Self::create_with(store.clone(), group, |_, key, value| {
                publish_filesystem_parent(fs, key, &value)
            });
        }

        static PARENT_CREATION: Mutex<()> = Mutex::new(());
        let _guard = PARENT_CREATION
            .lock()
            .map_err(|e| err(format!("lock Zarr parent creation: {e}")))?;
        Self::create_with(store, group, |store, key, value| {
            if store
                .get(key)
                .map_err(|e| err(format!("read {key}: {e}")))?
                .is_none()
            {
                store
                    .set(key, value)
                    .map_err(|e| err(format!("create {key}: {e}")))?;
            }
            Ok(())
        })
    }
}

impl<S: ReadableWritableStorageTraits> ZarrGroupStore<S> {
    /// Prepare a group using a backend-specific conditional put. The callback
    /// publishes a complete object only if the key does not exist, and returns
    /// success if another writer already published the object.
    ///
    /// # Errors
    /// Returns [`Error::Format`](crate::Error::Format) for invalid paths,
    /// existing streams, or node collisions. Propagates errors from the callback.
    pub fn create_with(
        store: Arc<S>,
        group: &str,
        mut put_if_absent: impl FnMut(&S, &StoreKey, Bytes) -> Result<()>,
    ) -> Result<Arc<Self>> {
        let view = Self::open(store, group)?;
        let store = view.inner.as_ref();
        let ancestors =
            std::iter::once("").chain(group.match_indices('/').map(|(i, _)| &group[..=i]));
        let mut missing = Vec::new();
        for prefix in ancestors {
            if !check_node(store, prefix, "group")? {
                missing.push(prefix);
            }
        }
        check_node(store, view.prefix.as_str(), "group")?;
        let manifest = StoreKey::new(format!("{}{MANIFEST_KEY}", view.prefix))
            .map_err(|e| err(e.to_string()))?;
        if store
            .get(&manifest)
            .map_err(|e| err(format!("read {manifest}: {e}")))?
            .is_some()
        {
            return Err(err(format!(
                "output stream already exists at {group}; use ZarrStreamWriter::resume"
            )));
        }

        let metadata =
            Bytes::from_static(br#"{"zarr_format":3,"node_type":"group","attributes":{}}"#);
        for prefix in missing {
            let key =
                StoreKey::new(format!("{prefix}zarr.json")).map_err(|e| err(e.to_string()))?;
            put_if_absent(store, &key, metadata.clone())?;
            if !check_node(store, prefix, "group")? {
                return Err(err(format!(
                    "parent group metadata is missing at '{prefix}'"
                )));
            }
        }
        Ok(view)
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn publish_filesystem_parent(
    store: &zarrs::filesystem::FilesystemStore,
    key: &StoreKey,
    value: &[u8],
) -> Result<()> {
    use std::io::{ErrorKind, Write};

    let target = store.key_to_fspath(key);
    let dir = target
        .parent()
        .ok_or_else(|| err(format!("no parent for {key}")))?;
    let publish = || -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        let mut builder = tempfile::Builder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o666));
        }
        let mut staged = builder.tempfile_in(dir)?;
        staged.write_all(value)?;
        match staged.persist_noclobber(&target) {
            Ok(_) => Ok(()),
            Err(e) if e.error.kind() == ErrorKind::AlreadyExists => Ok(()),
            Err(e) => Err(e.error),
        }
    };
    publish().map_err(|e| err(format!("create {key}: {e}")))
}

pub(super) fn valid_output_name(name: &str) -> bool {
    !name.trim_matches('.').is_empty()
        && !name.starts_with("__")
        && !name.contains(['/', '\\', '\0'])
        && !matches!(
            name,
            "zarr.json"
                | ".zgroup"
                | ".zarray"
                | ".zattrs"
                | ".zmetadata"
                | MANIFEST_KEY
                | "tmp"
                | "locks"
                | "blobs"
        )
}

pub(super) fn check_node<S: ReadableStorageTraits>(
    store: &S,
    prefix: &str,
    kind: &str,
) -> Result<bool> {
    match get_json(store, &format!("{prefix}zarr.json"))? {
        Some(meta) if meta["zarr_format"] == 3 && meta["node_type"] == kind => Ok(true),
        None if get_json(store, &format!("{prefix}.zgroup"))?.is_none()
            && get_json(store, &format!("{prefix}.zarray"))?.is_none() =>
        {
            Ok(false)
        }
        _ => Err(err(format!(
            "Zarr output at '{prefix}' must be a v3 {kind}"
        ))),
    }
}

impl<S: ReadableStorageTraits> ReadableStorageTraits for ZarrGroupStore<S> {
    fn get(&self, key: &StoreKey) -> std::result::Result<MaybeBytes, StorageError> {
        self.inner.get(&self.key(key)?)
    }

    fn get_partial_many<'a>(
        &'a self,
        key: &StoreKey,
        ranges: ByteRangeIterator<'a>,
    ) -> std::result::Result<MaybeBytesIterator<'a>, StorageError> {
        self.inner.get_partial_many(&self.key(key)?, ranges)
    }

    fn size_key(&self, key: &StoreKey) -> std::result::Result<Option<u64>, StorageError> {
        self.inner.size_key(&self.key(key)?)
    }

    fn supports_get_partial(&self) -> bool {
        self.inner.supports_get_partial()
    }
}

impl<S: WritableStorageTraits> WritableStorageTraits for ZarrGroupStore<S> {
    fn set(&self, key: &StoreKey, value: Bytes) -> std::result::Result<(), StorageError> {
        self.inner.set(&self.key(key)?, value)
    }

    fn set_partial_many(
        &self,
        key: &StoreKey,
        offsets: OffsetBytesIterator,
    ) -> std::result::Result<(), StorageError> {
        self.inner.set_partial_many(&self.key(key)?, offsets)
    }

    fn erase(&self, key: &StoreKey) -> std::result::Result<(), StorageError> {
        self.inner.erase(&self.key(key)?)
    }

    fn erase_prefix(&self, prefix: &StorePrefix) -> std::result::Result<(), StorageError> {
        self.inner
            .erase_prefix(&StorePrefix::new(format!("{}{prefix}", self.prefix))?)
    }

    fn supports_set_partial(&self) -> bool {
        self.inner.supports_set_partial()
    }
}
