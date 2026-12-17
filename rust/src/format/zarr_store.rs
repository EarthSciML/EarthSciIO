//! `zarrs` storage adapters used by the Zarr reader/writer.
//!
//! Two backends bridge the crate's data plumbing to the `zarrs` storage traits:
//!
//! * [`CacheStorage`] — a **read-only** [`zarrs::storage::ReadableStorageTraits`]
//!   backed by the crate's content-addressed [`Cache`]. Each Zarr `StoreKey`
//!   (`field3d/.zarray`, `field3d/0.0.0`, `field3d/c/0/0/0`, …) maps to the object
//!   URL `<base_url>/<key>` and is fetched through `cache.fetch`, so a Zarr store
//!   read reuses the exact same offline/HTTP/S3 transport + integrity + locking
//!   path as every other blob. This is what keeps the pinned ISRM corpus store
//!   (Zarr **v2**, blosc-lz4) readable fully offline: zarrs converts the v2 blosc
//!   compressor metadata to a v3 codec chain on open and decodes the chunks.
//!
//! * an `object_store`-backed opener (`object_store` module, feature-gated) — a
//!   **direct** (non-cache) read/write path over Apache Arrow `object_store` via
//!   the `zarrs_object_store` adapter, dispatched purely by URL scheme:
//!   `file://`, `memory://`, `s3://`/`s3a://` (including every S3-compatible
//!   endpoint — R2, MinIO, Backblaze B2, Ceph — via an endpoint override),
//!   `gs://`, `az://`/`abfs(s)://` and `http(s)://`. This is where cloud access
//!   is backed by `object_store`'s mature clients rather than any hand-rolled
//!   vendor code on the Rust side. (Feature-gated behind `object-store` to keep
//!   the default build's C/TLS footprint small; see `Cargo.toml`, and
//!   `format::zarr_object_store` for the scheme table and endpoint override.)

use std::sync::Arc;

use zarrs::storage::byte_range::ByteRangeIterator;
use zarrs::storage::{Bytes, MaybeBytesIterator, ReadableStorageTraits, StorageError, StoreKey};

#[cfg(feature = "object-store")]
use {
    super::zarr_object_store::{AsyncStore, SyncObjectStore},
    zarrs::storage::{byte_range::ByteRange, AsyncReadableStorageTraits},
};

use crate::cache::{Cache, FetchRequest};
use crate::error::Error;

/// Drop a `"dimension_separator": null` field from a Zarr **v2** `.zarray` JSON
/// document (a zarr-python/numcodecs quirk `zarrs` rejects). Returns the input
/// unchanged if it is not the JSON object with that null field.
pub(crate) fn sanitize_v2_array_meta(data: Vec<u8>) -> Vec<u8> {
    let Ok(serde_json::Value::Object(mut map)) = serde_json::from_slice::<serde_json::Value>(&data)
    else {
        return data;
    };
    if map.get("dimension_separator") != Some(&serde_json::Value::Null) {
        return data;
    }
    map.remove("dimension_separator");
    serde_json::to_vec(&serde_json::Value::Object(map)).unwrap_or(data)
}

/// Apply [`sanitize_v2_array_meta`] to any storage backend that is not the
/// [`CacheStorage`] (which sanitizes inline, on the buffer it already holds).
///
/// The quirk is a property of the **store's bytes**, not of the transport that
/// delivered them, so every backend has to handle it or the same v2 store is
/// readable through one path and unopenable through another. `CacheStorage` grew
/// the fix first because the cache was the only backend; this wrapper carries it
/// to the `object_store` path (see [`super::zarr_object_store`]) so a
/// cache-bypassing read is never *less* capable than a cached one.
///
/// Only `.zarray` keys are touched, and they are fetched whole: a Zarr metadata
/// object is small and is always read in full, so rewriting it cannot interact
/// badly with a byte-range read of a *chunk*, which passes straight through.
#[cfg(feature = "object-store")]
pub(super) struct SanitizedV2 {
    pub(super) inner: Arc<SyncObjectStore>,
    pub(super) async_store: Arc<AsyncStore>,
    pub(super) handle: tokio::runtime::Handle,
}

#[cfg(feature = "object-store")]
impl SanitizedV2 {
    /// Whether `key` names a Zarr v2 array-metadata object.
    fn is_v2_array_meta(key: &StoreKey) -> bool {
        key.as_str().ends_with(".zarray")
    }

    fn get_whole(&self, key: &StoreKey) -> Result<Option<Bytes>, StorageError> {
        // The async get is a plain GET. The sync adapter reads through
        // get_partial_many, which uses HEAD and a bounded GET in 0.7.0.
        match self.handle.block_on(self.async_store.get(key)) {
            Err(StorageError::Other(message))
                if message
                    .split_once(" error: ")
                    .is_some_and(|(kind, source)| {
                        kind.starts_with("Generic ")
                            && source == "Content-Length Header missing from response"
                    }) =>
            {
                self.inner.get(key)
            }
            result => result,
        }
    }

    /// The sanitized whole object for a `.zarray` key.
    fn sanitized_whole(&self, key: &StoreKey) -> Result<Option<Bytes>, StorageError> {
        let Some(raw) = self.get_whole(key)? else {
            return Ok(None);
        };
        Ok(Some(Bytes::from(sanitize_v2_array_meta(raw.to_vec()))))
    }
}

#[cfg(feature = "object-store")]
impl ReadableStorageTraits for SanitizedV2 {
    fn get_partial_many<'a>(
        &'a self,
        key: &StoreKey,
        byte_ranges: ByteRangeIterator<'a>,
    ) -> Result<MaybeBytesIterator<'a>, StorageError> {
        if !Self::is_v2_array_meta(key) {
            let mut ranges = byte_ranges.peekable();
            let first = ranges.next();
            if first == Some(ByteRange::from(..)) && ranges.peek().is_none() {
                return Ok(self
                    .get_whole(key)?
                    .map(|bytes| Box::new([Ok(bytes)].into_iter()) as _));
            }
            return self
                .inner
                .get_partial_many(key, Box::new(first.into_iter().chain(ranges)));
        }
        let Some(whole) = self.sanitized_whole(key)? else {
            return Ok(None);
        };
        // Ranges are resolved against the SANITIZED buffer, which is what
        // `size_key` also reports, so the two stay consistent.
        let size = whole.len() as u64;
        let mut out: Vec<Result<Bytes, StorageError>> = Vec::new();
        for br in byte_ranges {
            let start = br.start(size) as usize;
            let end = start + br.length(size) as usize;
            if end > whole.len() {
                out.push(Err(StorageError::Other(format!(
                    "zarr byte range {start}..{end} out of bounds for object of {} bytes",
                    whole.len()
                ))));
            } else {
                out.push(Ok(whole.slice(start..end)));
            }
        }
        Ok(Some(Box::new(out.into_iter())))
    }

    fn size_key(&self, key: &StoreKey) -> Result<Option<u64>, StorageError> {
        if !Self::is_v2_array_meta(key) {
            return self.inner.size_key(key);
        }
        Ok(self.sanitized_whole(key)?.map(|b| b.len() as u64))
    }

    fn supports_get_partial(&self) -> bool {
        // Chunk reads pass straight through, so the inner store's answer is the
        // honest one: an object_store backend really does serve HTTP range GETs.
        self.inner.supports_get_partial()
    }
}

/// A read-only `zarrs` storage backed by the content-addressed [`Cache`].
///
/// The store root is `base_url`; a Zarr `StoreKey` `k` is the object at
/// `<base_url>/<k>`, fetched (and cached / integrity-checked / lock-coordinated)
/// through `cache.fetch`. A definitive absence maps to `Ok(None)`, as does
/// an offline miss during metadata probing.
///
/// The [`Cache`] is held as an `Arc` (not a borrow) because `zarrs`' `Array`
/// requires `TStorage: 'static`.
pub(crate) struct CacheStorage {
    cache: Arc<Cache>,
    base: String,
}

impl CacheStorage {
    /// A cache-backed store rooted at `base_url` (trailing `/` trimmed).
    pub(crate) fn new(cache: Arc<Cache>, base_url: &str) -> Self {
        Self {
            cache,
            base: base_url.trim_end_matches('/').to_string(),
        }
    }

    /// Fetch the whole object for `key` (or `None` when it is absent). The cache is
    /// object-granular and content-addressed — there is no server-side byte-range
    /// read — so partial reads slice this whole buffer in memory (see
    /// [`supports_get_partial`](ReadableStorageTraits::supports_get_partial)).
    fn fetch_whole(&self, key: &StoreKey) -> Result<Option<Bytes>, StorageError> {
        let url = format!("{}/{}", self.base, key.as_str());
        // Absence markers (`spec/cache-format.md` §3.1): a chunk the store
        // reports absent while online is recorded, so that offline it still
        // reads as absent (`fill_value`) instead of as a miss.
        match self
            .cache
            .fetch(&FetchRequest::new(&url).record_absence(true))
        {
            Ok(blob) => {
                let data = std::fs::read(&blob.path).map_err(|e| {
                    StorageError::Other(format!(
                        "reading cached zarr object {}: {e}",
                        blob.path.display()
                    ))
                })?;
                // Zarr v2 `.zarray` written by zarr-python/numcodecs commonly carries
                // `"dimension_separator": null`, which `zarrs` refuses to parse (it
                // wants ".", "/", or the field absent). Normalize it away — an absent
                // separator defaults to "." exactly as the corpus store intends.
                let data = if key.as_str().ends_with(".zarray") {
                    sanitize_v2_array_meta(data)
                } else {
                    data
                };
                Ok(Some(Bytes::from(data)))
            }
            // zarr's store contract: a MISSING key is `None`, not an error, and
            // for a chunk `None` reads as `fill_value`. So only an answer that
            // the key is absent may be `None`:
            //
            // * `is_not_found` — the live source answered 404 / "no such file".
            //   That is how a Zarr store encodes a chunk that was never written
            //   (a sparse array), and it is what zarrs' open needs too: it
            //   probes the v3 `zarr.json` FIRST and falls back to the v2
            //   `.zarray`, so raising on that probe would make every v2 store
            //   unreadable online.
            // * `is_cache_miss` on a METADATA key only. Offline, a miss says
            //   the object was never cached, not that the store lacks it. For
            //   the metadata probe that is harmless (an array with no metadata
            //   at all still fails to open); for a CHUNK it would turn a read
            //   failure into `fill_value` the consumer cannot tell from data
            //   (esm-spec §8.2.1), so an offline chunk miss is an error.
            //
            // A timeout, 5xx or unreadable file errors too — reporting absence
            // there would present a live store as empty.
            Err(e) if e.is_not_found() || (e.is_cache_miss() && is_metadata_key(key)) => Ok(None),
            Err(e @ Error::CacheMiss { .. }) => Err(std::io::Error::other(e).into()),
            Err(e) => Err(StorageError::Other(format!(
                "cache fetch of zarr object {url}: {e}"
            ))),
        }
    }
}

/// A Zarr v2/v3 metadata object (as opposed to a chunk or shard): the only keys
/// an offline cache miss may report as absent.
fn is_metadata_key(key: &StoreKey) -> bool {
    let name = key.as_str().rsplit('/').next().unwrap_or("");
    matches!(
        name,
        "zarr.json" | ".zarray" | ".zattrs" | ".zgroup" | ".zmetadata"
    )
}

impl ReadableStorageTraits for CacheStorage {
    fn get_partial_many<'a>(
        &'a self,
        key: &StoreKey,
        byte_ranges: ByteRangeIterator<'a>,
    ) -> Result<MaybeBytesIterator<'a>, StorageError> {
        let Some(whole) = self.fetch_whole(key)? else {
            return Ok(None);
        };
        let size = whole.len() as u64;
        // Resolve every requested range against the whole object up front (the
        // object is already in memory), so the returned iterator is infallible on
        // I/O and just yields slices.
        let mut out: Vec<Result<Bytes, StorageError>> = Vec::new();
        for br in byte_ranges {
            let start = br.start(size) as usize;
            let len = br.length(size) as usize;
            let end = start + len;
            if end > whole.len() {
                out.push(Err(StorageError::Other(format!(
                    "zarr byte range {start}..{end} out of bounds for object of {} bytes",
                    whole.len()
                ))));
            } else {
                out.push(Ok(whole.slice(start..end)));
            }
        }
        Ok(Some(Box::new(out.into_iter())))
    }

    fn size_key(&self, key: &StoreKey) -> Result<Option<u64>, StorageError> {
        Ok(self.fetch_whole(key)?.map(|b| b.len() as u64))
    }

    fn supports_get_partial(&self) -> bool {
        // The cache stores whole objects; zarrs will full-read then slice locally.
        false
    }
}
