//! A MISSING key must read as absence, not as an error — the zarr store contract.
//!
//! `zarrs` opens an array by probing the v3 `zarr.json` FIRST and falling back to
//! the v2 `.zarray` when the store answers "no such key". `CacheStore::fetch_whole`
//! mapped only [`Error::CacheMiss`] to `Ok(None)`, so a LIVE source answering
//! "not found" surfaced as a hard error straight through that probe: every Zarr
//! v2 store was unreadable **online**, because the first key zarr asks for is the
//! one that does not exist.
//!
//! Every pre-existing v2 test in this crate builds its cache with `.offline(true)`,
//! where a missing key raises `CacheMiss` and was already handled — which is
//! exactly why the online path went untested. These tests use the `file`
//! transport with a real (online) cache, so the probe takes the
//! definitive-absence path instead.
//!
//! The distinction that matters is DEFINITIVE ABSENCE (404/410, a missing local
//! file) versus UNKNOWN (timeout, 5xx, 403). Only the former may become `None`;
//! reporting absence for a transient fault would present a live store as empty.

// Native-only: this tier drives the cache, the transports and the format
// readers, none of which exist on wasm32 (see the crate's module docs).
#![cfg(not(target_arch = "wasm32"))]

use std::fs;
use std::path::Path;
use std::sync::Arc;

use earthsciio::format::{AxisSelect, Selection};
use earthsciio::{Cache, DataSource, Error, Provider};

/// An UNCOMPRESSED Zarr **v2** array: `.zarray` + `.zattrs` + raw LE f64 chunks,
/// and deliberately NO `zarr.json`.
fn write_v2_array(root: &Path, name: &str, shape: [usize; 2], chunks: [usize; 2], data: &[f64]) {
    let dir = root.join(name);
    fs::create_dir_all(&dir).expect("create array dir");
    fs::write(
        dir.join(".zarray"),
        format!(
            r#"{{"zarr_format":2,"shape":[{},{}],"chunks":[{},{}],"dtype":"<f8",
                "compressor":null,"fill_value":0.0,"order":"C","filters":null}}"#,
            shape[0], shape[1], chunks[0], chunks[1]
        ),
    )
    .expect("write .zarray");
    fs::write(dir.join(".zattrs"), r#"{"_ARRAY_DIMENSIONS":["y","x"]}"#).expect("write .zattrs");
    assert!(
        !dir.join("zarr.json").exists(),
        "the fixture must be v2-only — the whole point is the absent v3 metadata"
    );

    let (nc0, nc1) = (shape[0].div_ceil(chunks[0]), shape[1].div_ceil(chunks[1]));
    for c0 in 0..nc0 {
        for c1 in 0..nc1 {
            let mut buf = Vec::with_capacity(chunks[0] * chunks[1] * 8);
            for i in 0..chunks[0] {
                for j in 0..chunks[1] {
                    let (r, c) = (c0 * chunks[0] + i, c1 * chunks[1] + j);
                    let v = if r < shape[0] && c < shape[1] {
                        data[r * shape[1] + c]
                    } else {
                        0.0
                    };
                    buf.extend_from_slice(&v.to_le_bytes());
                }
            }
            fs::write(dir.join(format!("{c0}.{c1}")), &buf).expect("write chunk");
        }
    }
}

fn fixture(tmp: &Path) -> String {
    let store = tmp.join("mini.zarr");
    let data: Vec<f64> = (0..3)
        .flat_map(|r| (0..4).map(move |c| (r * 10 + c) as f64))
        .collect();
    write_v2_array(&store, "field", [3, 4], [1, 4], &data);
    format!("file://{}", store.display())
}

/// ONLINE (not `.offline(true)`) — the configuration the pre-existing v2 tests
/// never exercised.
fn online_cache(tmp: &Path) -> Arc<Cache> {
    Arc::new(
        Cache::builder()
            .data_dir(tmp.join("cache"))
            .offline(false)
            .build()
            .expect("cache builds"),
    )
}

#[test]
fn v2_store_without_zarr_json_is_readable_online() {
    let tmp = tempfile::tempdir().expect("tmpdir");
    let base = fixture(tmp.path());
    let loader = DataSource::new("mini", "zarr", base).variables(["field"]);
    let mut p = Provider::new(loader, online_cache(tmp.path()), None).expect("provider");

    let fields = p.materialize().expect("a v2 store must open online");
    let f = &fields["field"];
    assert_eq!(f.shape, vec![3, 4]);
}

#[test]
fn v2_selection_still_pushes_down_online() {
    let tmp = tempfile::tempdir().expect("tmpdir");
    let base = fixture(tmp.path());
    let loader = DataSource::new("mini", "zarr", base).variables(["field"]);
    let mut p = Provider::new(loader, online_cache(tmp.path()), None).expect("provider");

    let sel = Selection::Orthogonal(vec![AxisSelect::Indices(vec![0, 2]), AxisSelect::All]);
    let fields = p
        .materialize_with_select(Some(&sel))
        .expect("selection honoured");
    assert_eq!(fields["field"].shape, vec![2, 4]);
}

#[test]
fn array_shape_reads_v2_metadata_online() {
    let tmp = tempfile::tempdir().expect("tmpdir");
    let base = fixture(tmp.path());
    let loader = DataSource::new("mini", "zarr", base).variables(["field"]);
    let p = Provider::new(loader, online_cache(tmp.path()), None).expect("provider");

    assert_eq!(
        p.array_shape("field").expect("array_shape"),
        Some(vec![3, 4])
    );
}

// --------------------------------------------------------------------------- //
// The classification contract itself.
// --------------------------------------------------------------------------- //

#[test]
fn a_missing_local_file_classifies_as_not_found() {
    let tmp = tempfile::tempdir().unwrap();
    let url = format!("file://{}/missing", tmp.path().display());
    let e = online_cache(tmp.path())
        .fetch(&earthsciio::FetchRequest::new(&url))
        .unwrap_err();
    assert!(e.is_not_found());
}

#[test]
fn a_permission_error_is_not_an_absence() {
    let e = Error::io(
        Some("/root/secret".into()),
        std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied"),
    );
    assert!(
        !e.is_not_found(),
        "a permission failure leaves existence UNKNOWN and must stay an error"
    );
}

#[test]
fn all_mirrors_absent_is_an_absence_but_one_transient_is_not() {
    let absent = Error::AllMirrorsFailed {
        url: "u".into(),
        detail: "HTTP 404".into(),
        not_found: true,
    };
    assert!(absent.is_not_found());

    let unknown = Error::AllMirrorsFailed {
        url: "u".into(),
        detail: "timed out".into(),
        not_found: false,
    };
    assert!(
        !unknown.is_not_found(),
        "one mirror that merely failed to answer might well have had the object"
    );
}

#[test]
fn a_transport_failure_is_not_an_absence() {
    let e = Error::Transport {
        url: "u".into(),
        detail: "HTTP 503".into(),
    };
    assert!(!e.is_not_found());
}

// --------------------------------------------------------------------------- //
// Chunks: only an AUTHORITATIVE absence is `fill_value` (esm-spec §8.2.1).
// --------------------------------------------------------------------------- //

fn read_all(cache: Arc<Cache>, base: &str) -> earthsciio::Result<Vec<f64>> {
    let loader = DataSource::new("mini", "zarr", base).variables(["field"]);
    let mut p = Provider::new(loader, cache, None)?;
    let fields = p.materialize()?;
    match &fields["field"].data {
        earthsciio::ArrayData::F64(v) => Ok(v.clone()),
        other => panic!("expected f64 data, got {:?}", other.dtype()),
    }
}

/// A chunk the live store reports as absent ("no such file") is how Zarr encodes
/// a chunk that was never written: it reads as `fill_value`.
#[test]
fn a_chunk_the_store_reports_absent_reads_as_fill_value() {
    let tmp = tempfile::tempdir().expect("tmpdir");
    let base = fixture(tmp.path());
    fs::remove_file(tmp.path().join("mini.zarr/field/1.0")).unwrap();
    let got = read_all(online_cache(tmp.path()), &base).expect("a sparse store reads");
    assert_eq!(
        got,
        vec![0.0, 1.0, 2.0, 3.0, 0.0, 0.0, 0.0, 0.0, 20.0, 21.0, 22.0, 23.0]
    );
}

/// A chunk the store holds but this host cannot read is a read failure: its
/// existence is unknown, so it must never be filled.
#[test]
fn an_unreadable_chunk_is_a_read_failure() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().expect("tmpdir");
    let base = fixture(tmp.path());
    let chunk = tmp.path().join("mini.zarr/field/1.0");
    fs::set_permissions(&chunk, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read(&chunk).is_ok() {
        return; // running as root: the permission cannot be denied
    }
    let res = read_all(online_cache(tmp.path()), &base);
    fs::set_permissions(&chunk, fs::Permissions::from_mode(0o644)).unwrap();
    let err = res.expect_err("an unreadable chunk must not read as fill_value");
    assert!(err.to_string().contains("1.0"), "error: {err}");
}

/// Offline, a chunk the cache never received is a read failure: the miss says
/// only that it was never cached, not that the store left it unwritten. The
/// metadata probe (`zarr.json` of a v2 store) still reads as absent.
#[test]
fn an_offline_chunk_miss_is_a_read_failure() {
    let tmp = tempfile::tempdir().expect("tmpdir");
    let base = fixture(tmp.path());
    // Warm the cache with chunk rows 0 and 2 only.
    let loader = DataSource::new("mini", "zarr", base.as_str()).variables(["field"]);
    let mut p = Provider::new(loader, online_cache(tmp.path()), None).expect("provider");
    let sel = Selection::Orthogonal(vec![AxisSelect::Indices(vec![0, 2]), AxisSelect::All]);
    p.materialize_with_select(Some(&sel)).expect("warm");

    let offline = Arc::new(
        Cache::builder()
            .data_dir(tmp.path().join("cache"))
            .offline(true)
            .build()
            .expect("cache builds"),
    );
    let loader = DataSource::new("mini", "zarr", base.as_str()).variables(["field"]);
    let mut p = Provider::new(loader, offline.clone(), None).expect("provider");
    let fields = p
        .materialize_with_select(Some(&sel))
        .expect("the cached chunks read offline");
    assert_eq!(fields["field"].shape, vec![2, 4]);

    let err = read_all(offline, &base).expect_err("an offline chunk miss must not be filled");
    assert!(err.is_cache_miss(), "error: {err}");
    let Error::CacheMiss { url, key } = err else {
        panic!("expected a cache miss");
    };
    assert_eq!(url, format!("{base}/field/1.0"));
    assert_eq!(key, earthsciio::cache_key(&url));
}

// --------------------------------------------------------------------------- //
// Absence markers (`spec/cache-format.md` §3.1).
// --------------------------------------------------------------------------- //

fn offline_cache(tmp: &Path) -> Arc<Cache> {
    Arc::new(
        Cache::builder()
            .data_dir(tmp.join("cache"))
            .offline(true)
            .build()
            .expect("cache builds"),
    )
}

fn marker_path(tmp: &Path, url: &str) -> std::path::PathBuf {
    tmp.join("cache/v1/absent")
        .join(format!("{}.json", earthsciio::cache_key(url)))
}

/// A chunk the store reports absent while online is recorded, so a sparse
/// store warmed online reads offline with `fill_value` there.
#[test]
fn a_sparse_store_warmed_online_reads_offline() {
    let tmp = tempfile::tempdir().expect("tmpdir");
    let base = fixture(tmp.path());
    fs::remove_file(tmp.path().join("mini.zarr/field/1.0")).unwrap();
    let want = vec![
        0.0, 1.0, 2.0, 3.0, 0.0, 0.0, 0.0, 0.0, 20.0, 21.0, 22.0, 23.0,
    ];
    assert_eq!(read_all(online_cache(tmp.path()), &base).unwrap(), want);

    let marker = marker_path(tmp.path(), &format!("{base}/field/1.0"));
    let doc: serde_json::Value = serde_json::from_slice(&fs::read(&marker).unwrap()).unwrap();
    assert_eq!(doc["schema"], "earthsciio/absent/v1");
    assert_eq!(doc["url"], format!("{base}/field/1.0"));

    fs::remove_dir_all(tmp.path().join("mini.zarr")).unwrap(); // offline never asks
    assert_eq!(read_all(offline_cache(tmp.path()), &base).unwrap(), want);
}

#[test]
fn failed_absence_publication_leaves_a_cache_miss() {
    let tmp = tempfile::tempdir().unwrap();
    let base = fixture(tmp.path());
    let url = format!("{base}/field/1.0");
    let req = earthsciio::FetchRequest::new(&url).record_absence(true);
    let online = online_cache(tmp.path());
    online.fetch(&req).unwrap();
    fs::remove_file(tmp.path().join("mini.zarr/field/1.0")).unwrap();

    let marker = marker_path(tmp.path(), &url);
    fs::create_dir_all(&marker).unwrap();
    let err = online.fetch(&req).unwrap_err();
    assert!(!err.is_not_found(), "marker publication failed: {err}");
    fs::remove_dir(marker).unwrap();
    assert!(offline_cache(tmp.path())
        .fetch(&req)
        .unwrap_err()
        .is_cache_miss());
}

/// Offline a marker is served as recorded, as a stale blob is; online it is
/// never trusted, so a chunk written since is read and replaces it. And a
/// cached chunk the store has since lost becomes a marker, its blob dropped.
#[test]
fn a_stale_marker_is_handled_like_a_stale_data_entry() {
    let tmp = tempfile::tempdir().expect("tmpdir");
    let base = fixture(tmp.path());
    let chunk = tmp.path().join("mini.zarr/field/1.0");
    let bytes = fs::read(&chunk).unwrap();
    fs::remove_file(&chunk).unwrap();
    let sparse = vec![
        0.0, 1.0, 2.0, 3.0, 0.0, 0.0, 0.0, 0.0, 20.0, 21.0, 22.0, 23.0,
    ];
    let full = vec![
        0.0, 1.0, 2.0, 3.0, 10.0, 11.0, 12.0, 13.0, 20.0, 21.0, 22.0, 23.0,
    ];
    let marker = marker_path(tmp.path(), &format!("{base}/field/1.0"));

    assert_eq!(read_all(online_cache(tmp.path()), &base).unwrap(), sparse);
    fs::write(&chunk, &bytes).unwrap(); // the store writes the chunk later
    assert_eq!(read_all(offline_cache(tmp.path()), &base).unwrap(), sparse);
    assert_eq!(read_all(online_cache(tmp.path()), &base).unwrap(), full);
    assert!(!marker.exists(), "a download replaces the marker");
    assert_eq!(read_all(offline_cache(tmp.path()), &base).unwrap(), full);

    fs::remove_file(&chunk).unwrap(); // and loses it again
    assert_eq!(read_all(online_cache(tmp.path()), &base).unwrap(), sparse);
    assert!(marker.exists());
    assert_eq!(
        read_all(offline_cache(tmp.path()), &base).unwrap(),
        sparse,
        "the old blob was dropped"
    );
}
