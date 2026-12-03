use std::sync::Arc;

use serde_json::json;
use zarrs::storage::byte_range::ByteRangeIterator;
use zarrs::storage::{
    Bytes, MaybeBytes, MaybeBytesIterator, OffsetBytesIterator, ReadableStorageTraits,
    ReadableWritableStorageTraits, StorageError, StoreKey, StorePrefix, WritableStorageTraits,
};

use super::zarr_stream::get_json;
use super::zarr_write::{err, set_json};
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
        for part in group.split('/') {
            if part.trim_matches('.').is_empty()
                || part.starts_with("__")
                || part.contains(['\\', '\0'])
                || matches!(
                    part,
                    "zarr.json" | "output_manifest.json" | "tmp" | "locks" | "blobs"
                )
            {
                return Err(err(format!("invalid Zarr output group path {group:?}")));
            }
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

impl<S: ReadableWritableStorageTraits> ZarrGroupStore<S> {
    /// Prepare a group for a new writer. Create any missing parent groups and
    /// preserve existing parent attributes. Use [`Self::open`] for contributors,
    /// resume, and read-back.
    ///
    /// # Errors
    /// Returns [`Error::Format`](crate::Error::Format) for invalid paths,
    /// array collisions, or failures reading or writing group metadata.
    pub fn create(store: Arc<S>, group: &str) -> Result<Arc<Self>> {
        let view = Self::open(store, group)?;
        let store = view.inner.as_ref();
        let ancestors =
            std::iter::once("").chain(group.match_indices('/').map(|(i, _)| &group[..=i]));
        let mut missing = Vec::new();
        for prefix in ancestors {
            if !check_group(store, prefix)? {
                missing.push(prefix);
            }
        }
        check_group(store, view.prefix.as_str())?;
        let metadata = json!({"zarr_format": 3, "node_type": "group", "attributes": {}});
        for prefix in missing {
            // Another grid may have initialized this parent while we checked the path.
            if !check_group(store, prefix)? {
                set_json(store, &format!("{prefix}zarr.json"), &metadata)?;
            }
        }
        Ok(view)
    }
}

pub(super) fn check_group<S: ReadableStorageTraits>(store: &S, prefix: &str) -> Result<bool> {
    match get_json(store, &format!("{prefix}zarr.json"))? {
        Some(meta) if meta["zarr_format"] == 3 && meta["node_type"] == "group" => Ok(true),
        None if get_json(store, &format!("{prefix}.zgroup"))?.is_none()
            && get_json(store, &format!("{prefix}.zarray"))?.is_none() =>
        {
            Ok(false)
        }
        _ => Err(err(format!("Zarr output at '{prefix}' must be a v3 group"))),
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
