//! Zarr v3 writer <-> reader round-trip (streaming-output-sinks, Wave 4).
//!
//! Writes a small sharded Zarr **v3** store with the new `zarrs`-backed writer
//! ([`write_zarr_v3`]), then reads the data + coordinate arrays back through the
//! new `zarrs`-backed reader (the store-backed [`earthsciio::ZarrReader`] driven
//! by a [`Provider`] over a `file://` URL), and asserts decoded-value agreement
//! within tolerance. The written metadata + output manifest are checked directly
//! from the JSON the writer emits (codec pipeline, `dimension_names`, CF attrs).
//!
//! Per the RFC tolerance policy this is a **decoded-value** round-trip, not a
//! byte-identity check.

// Native-only: this tier drives the cache, the transports and the format
// readers, none of which exist on wasm32 (see the crate's module docs).
#![cfg(not(target_arch = "wasm32"))]

use std::collections::BTreeMap;
use std::sync::Arc;

use earthsciio::{
    write_zarr_v3, ArrayData, AxisSelect, Cache, DataSource, NativeField, OutputSchema, Provider,
    Selection, WriteCoord, WriteVar,
};
use serde_json::{Map, Value};

const RTOL: f64 = 1e-6;

fn attrs(pairs: &[(&str, Value)]) -> Map<String, Value> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.clone()))
        .collect()
}

fn assert_close(got: &NativeField, want: &[f64], ctx: &str) {
    let ArrayData::F64(v) = &got.data else {
        panic!("{ctx}: expected F64 data, got {:?}", got.dtype);
    };
    assert_eq!(v.len(), want.len(), "{ctx}: length mismatch");
    for (i, (&g, &w)) in v.iter().zip(want).enumerate() {
        let tol = RTOL * w.abs().max(1.0);
        assert!(
            (g - w).abs() <= tol,
            "{ctx}: element {i} = {g}, expected {w} (tol {tol})"
        );
    }
}

#[test]
fn write_then_read_roundtrip_within_tolerance() {
    let scratch = tempfile::tempdir().unwrap();
    let store_dir = scratch.path().join("out.zarr");
    let cache_dir = scratch.path().join("cache");

    // --- schema: time (2 records) x y (4) x x (3), one variable `conc` ------- //
    let time_vals = vec![0.0, 3.0];
    let x_vals = vec![-100.0, -99.5, -99.0];
    let y_vals = vec![40.0, 40.5, 41.0, 41.5];
    // conc[t, y, x] = t*1000 + y_idx*10 + x_idx  (C-order over [time, y, x])
    let mut conc = Vec::new();
    for t in 0..2 {
        for yi in 0..4 {
            for xi in 0..3 {
                conc.push((t * 1000 + yi * 10 + xi) as f64);
            }
        }
    }

    let chunk_shape: BTreeMap<String, usize> = [("time", 1), ("y", 2), ("x", 3)]
        .iter()
        .map(|(k, v)| (k.to_string(), *v))
        .collect();
    let shard_shape: BTreeMap<String, usize> = [("time", 2), ("y", 4), ("x", 3)]
        .iter()
        .map(|(k, v)| (k.to_string(), *v))
        .collect();

    let schema = OutputSchema {
        dims: vec![("time".into(), 2), ("y".into(), 4), ("x".into(), 3)],
        time_dim: "time".into(),
        chunk_shape,
        shard_shape,
        coords: vec![
            WriteCoord {
                name: "time".into(),
                values: time_vals.clone(),
                attrs: attrs(&[
                    ("units", Value::from("hours since 2018-01-01 00:00:00")),
                    ("calendar", Value::from("gregorian")),
                ]),
            },
            WriteCoord {
                name: "x".into(),
                values: x_vals.clone(),
                attrs: attrs(&[("units", Value::from("degrees_east"))]),
            },
            WriteCoord {
                name: "y".into(),
                values: y_vals.clone(),
                attrs: attrs(&[("units", Value::from("degrees_north"))]),
            },
        ],
        vars: vec![WriteVar {
            name: "conc".into(),
            dims: vec!["time".into(), "y".into(), "x".into()],
            attrs: attrs(&[
                ("units", Value::from("ug/m3")),
                ("standard_name", Value::from("mass_concentration")),
                ("coordinates", Value::from("x y")),
            ]),
            data: conc.clone(),
        }],
        group_attrs: attrs(&[("title", Value::from("roundtrip fixture"))]),
        profile: "diagnostic".into(),
    };

    write_zarr_v3(&store_dir, &schema).expect("write zarr v3 store");

    // --- read back through the new ZarrReader (Provider over file://) -------- //
    let base_url = format!("file://{}", store_dir.display());
    let cache = Arc::new(
        Cache::builder()
            .data_dir(&cache_dir)
            .build()
            .expect("cache"),
    );
    let loader =
        DataSource::new("roundtrip", "zarr", &base_url).variables(["conc", "time", "x", "y"]);
    let mut provider = Provider::new(loader, cache, None).expect("provider");
    let buffers = provider.materialize().expect("materialize written store");

    // Variable `conc`: dims + shape + values (C-order) agree within tolerance.
    let got = &buffers["conc"];
    assert_eq!(got.dims, vec!["time", "y", "x"]);
    assert_eq!(got.shape, vec![2, 4, 3]);
    assert_close(got, &conc, "conc");

    // Coordinate arrays read back as ordinary arrays.
    assert_close(&buffers["time"], &time_vals, "time coord");
    assert_close(&buffers["x"], &x_vals, "x coord");
    assert_close(&buffers["y"], &y_vals, "y coord");

    // --- metadata + manifest checks straight from the written JSON ----------- //
    let conc_meta: Value = serde_json::from_slice(
        &std::fs::read(store_dir.join("conc/zarr.json")).expect("conc/zarr.json"),
    )
    .unwrap();
    assert_eq!(conc_meta["zarr_format"], 3);
    assert_eq!(conc_meta["data_type"], "float64");
    assert_eq!(
        conc_meta["dimension_names"],
        serde_json::json!(["time", "y", "x"])
    );
    assert_eq!(conc_meta["attributes"]["units"], "ug/m3");
    assert_eq!(conc_meta["attributes"]["coordinates"], "x y");
    assert_eq!(
        conc_meta["attributes"]["_ARRAY_DIMENSIONS"],
        serde_json::json!(["time", "y", "x"])
    );
    // Sharding codec pipeline: sharding_indexed(inner=[bytes,blosc], index=[bytes,crc32c]).
    let codec = &conc_meta["codecs"][0];
    assert_eq!(codec["name"], "sharding_indexed");
    assert_eq!(
        codec["configuration"]["chunk_shape"],
        serde_json::json!([1, 2, 3])
    );
    assert_eq!(codec["configuration"]["codecs"][1]["name"], "blosc");
    assert_eq!(
        codec["configuration"]["codecs"][1]["configuration"]["cname"],
        "zstd"
    );
    assert_eq!(codec["configuration"]["index_codecs"][1]["name"], "crc32c");
    // The outer chunk grid is the shard shape.
    assert_eq!(
        conc_meta["chunk_grid"]["configuration"]["chunk_shape"],
        serde_json::json!([2, 4, 3])
    );

    let manifest: Value = serde_json::from_slice(
        &std::fs::read(store_dir.join("output_manifest.json")).expect("output_manifest.json"),
    )
    .unwrap();
    assert_eq!(manifest["schema"], "earthsciio/output-manifest/v1");
    assert_eq!(manifest["zarr_format"], 3);
    assert_eq!(manifest["time_dim"], "time");
    assert_eq!(manifest["n_records"], 2);
    assert_eq!(manifest["last_t"], 3.0);
    assert_eq!(manifest["codec"]["cname"], "zstd");
    assert_eq!(manifest["vars"][0]["name"], "conc");

    // The array's attributes are repeated in the manifest, because a hosted
    // reader gets the manifest and nothing else — one HTTP request per array
    // against an `s3://` URL is not a thing a browser can do. Without this a CF
    // `grid_mapping` is written to the store and unreachable by the only reader
    // that needs it.
    assert_eq!(manifest["vars"][0]["attrs"]["units"], "ug/m3");
    assert_eq!(manifest["vars"][0]["attrs"]["coordinates"], "x y");
    // `_ARRAY_DIMENSIONS` is the node writer's own bookkeeping, not something the
    // caller stated, so it stays out of the caller-facing manifest.
    assert!(manifest["vars"][0]["attrs"]
        .get("_ARRAY_DIMENSIONS")
        .is_none());
}

// --- the `wasm` codec profile ---------------------------------------------- //
//
// `wasm` swaps the inner (per-chunk) compressor from the Blosc container to the
// STANDARD Zarr v3 `zstd` codec. It exists so the emitted store is loadable by a
// WebAssembly/browser Zarr reader: `zarrs`' blosc support comes from `blosc-src`,
// whose vendored C sources do not build for `wasm32-unknown-unknown`, while the
// plain v3 `zstd` codec is pure Rust there. The `sharding_indexed` outer codec and
// the crc32c shard index are unchanged (both are wasm-safe) — ONLY the inner
// compressor differs, so the decoded values must be identical to `diagnostic`.

/// Build the roundtrip fixture schema under an arbitrary codec profile, so the
/// `diagnostic` and `wasm` paths are exercised over IDENTICAL data.
fn fixture_schema(profile: &str) -> (OutputSchema, Vec<f64>, Vec<f64>, Vec<f64>, Vec<f64>) {
    let time_vals = vec![0.0, 3.0];
    let x_vals = vec![-100.0, -99.5, -99.0];
    let y_vals = vec![40.0, 40.5, 41.0, 41.5];
    let mut conc = Vec::new();
    for t in 0..2 {
        for yi in 0..4 {
            for xi in 0..3 {
                conc.push((t * 1000 + yi * 10 + xi) as f64);
            }
        }
    }
    let chunk_shape: BTreeMap<String, usize> = [("time", 1), ("y", 2), ("x", 3)]
        .iter()
        .map(|(k, v)| (k.to_string(), *v))
        .collect();
    let shard_shape: BTreeMap<String, usize> = [("time", 2), ("y", 4), ("x", 3)]
        .iter()
        .map(|(k, v)| (k.to_string(), *v))
        .collect();

    let schema = OutputSchema {
        dims: vec![("time".into(), 2), ("y".into(), 4), ("x".into(), 3)],
        time_dim: "time".into(),
        chunk_shape,
        shard_shape,
        coords: vec![
            WriteCoord {
                name: "time".into(),
                values: time_vals.clone(),
                attrs: attrs(&[
                    ("units", Value::from("hours since 2018-01-01 00:00:00")),
                    ("calendar", Value::from("gregorian")),
                ]),
            },
            WriteCoord {
                name: "x".into(),
                values: x_vals.clone(),
                attrs: attrs(&[("units", Value::from("degrees_east"))]),
            },
            WriteCoord {
                name: "y".into(),
                values: y_vals.clone(),
                attrs: attrs(&[("units", Value::from("degrees_north"))]),
            },
        ],
        vars: vec![WriteVar {
            name: "conc".into(),
            dims: vec!["time".into(), "y".into(), "x".into()],
            attrs: attrs(&[
                ("units", Value::from("ug/m3")),
                ("standard_name", Value::from("mass_concentration")),
                ("coordinates", Value::from("x y")),
            ]),
            data: conc.clone(),
        }],
        group_attrs: attrs(&[("title", Value::from("roundtrip fixture"))]),
        profile: profile.into(),
    };
    (schema, conc, time_vals, x_vals, y_vals)
}

#[test]
fn a_static_zarr_selection_keeps_the_selected_axis_of_a_multi_record_store() {
    let scratch = tempfile::tempdir().unwrap();
    let store_dir = scratch.path().join("static.zarr");
    let (mut schema, conc, ..) = fixture_schema("diagnostic");
    schema.vars.push(WriteVar {
        name: "surface".into(),
        dims: vec!["time".into(), "x".into()],
        attrs: Map::new(),
        data: vec![1., 2., 3., 4., 5., 6.],
    });
    write_zarr_v3(&store_dir, &schema).unwrap();
    let base_url = format!("file://{}", store_dir.display());
    let cache = Arc::new(
        Cache::builder()
            .data_dir(scratch.path().join("cache"))
            .build()
            .unwrap(),
    );
    let select = Selection::Orthogonal(vec![AxisSelect::Indices(vec![1]), AxisSelect::All]);
    for variables in [vec!["surface"], vec!["surface", "conc"]] {
        let loader = DataSource::new("static", "zarr", &base_url)
            .variables(variables)
            .select(select.clone());
        let mut provider = Provider::new(loader, cache.clone(), None).unwrap();
        let fields = provider.materialize().unwrap();
        assert_eq!(fields["surface"].dims, ["time", "x"]);
        assert_eq!(fields["surface"].shape, [1, 3]);
        assert_close(&fields["surface"], &[4., 5., 6.], "surface");
        if let Some(field) = fields.get("conc") {
            assert_eq!(field.dims, ["time", "y", "x"]);
            assert_eq!(field.shape, [2, 4, 3]);
            assert_close(field, &conc, "conc");
        }
    }
}

#[test]
fn wasm_profile_emits_plain_zstd_without_blosc() {
    let scratch = tempfile::tempdir().unwrap();
    let store_dir = scratch.path().join("wasm.zarr");
    let (schema, ..) = fixture_schema("wasm");
    write_zarr_v3(&store_dir, &schema).expect("write wasm-profile zarr v3 store");

    for array in ["conc", "time", "x", "y"] {
        let meta: Value = serde_json::from_slice(
            &std::fs::read(store_dir.join(array).join("zarr.json")).expect("zarr.json"),
        )
        .unwrap();
        // sharding stays the OUTER codec (pure Rust, wasm-safe)
        let codec = &meta["codecs"][0];
        assert_eq!(codec["name"], "sharding_indexed", "{array}");
        let inner = codec["configuration"]["codecs"].as_array().unwrap();
        // inner pipeline is exactly bytes(little-endian) + zstd: no blosc, and no
        // standalone shuffle filter
        let names: Vec<&str> = inner.iter().map(|c| c["name"].as_str().unwrap()).collect();
        assert_eq!(names, vec!["bytes", "zstd"], "{array}");
        assert_eq!(inner[0]["configuration"]["endian"], "little", "{array}");
        assert_eq!(inner[1]["configuration"]["level"], 5, "{array}");
        assert_eq!(inner[1]["configuration"]["checksum"], false, "{array}");
        // the shard index pipeline is untouched
        assert_eq!(
            codec["configuration"]["index_codecs"][1]["name"], "crc32c",
            "{array}"
        );
        // fill_value stays 0.0 (never NaN)
        assert_eq!(meta["fill_value"], 0.0, "{array}");
        assert_eq!(meta["data_type"], "float64", "{array}");
    }

    let manifest: Value = serde_json::from_slice(
        &std::fs::read(store_dir.join("output_manifest.json")).expect("output_manifest.json"),
    )
    .unwrap();
    assert_eq!(manifest["profile"], "wasm");
    assert_eq!(manifest["codec"]["id"], "zstd");
    assert_eq!(manifest["codec"]["level"], 5);
    assert_eq!(manifest["codec"]["checksum"], false);
    // no blosc params leaked into the manifest
    assert!(manifest["codec"]["cname"].is_null());
}

#[test]
fn wasm_profile_write_then_read_roundtrip_within_tolerance() {
    let scratch = tempfile::tempdir().unwrap();
    let store_dir = scratch.path().join("wasm.zarr");
    let cache_dir = scratch.path().join("cache");
    let (schema, conc, time_vals, x_vals, y_vals) = fixture_schema("wasm");
    write_zarr_v3(&store_dir, &schema).expect("write wasm-profile zarr v3 store");

    let base_url = format!("file://{}", store_dir.display());
    let cache = Arc::new(
        Cache::builder()
            .data_dir(&cache_dir)
            .build()
            .expect("cache"),
    );
    let loader =
        DataSource::new("wasm-roundtrip", "zarr", &base_url).variables(["conc", "time", "x", "y"]);
    let mut provider = Provider::new(loader, cache, None).expect("provider");
    let buffers = provider
        .materialize()
        .expect("materialize wasm-profile store");

    let got = &buffers["conc"];
    assert_eq!(got.dims, vec!["time", "y", "x"]);
    assert_eq!(got.shape, vec![2, 4, 3]);
    // zstd is lossless, but assert on tolerance per the RFC §16.6 policy
    assert_close(got, &conc, "conc (wasm profile)");
    assert_close(&buffers["time"], &time_vals, "time coord (wasm profile)");
    assert_close(&buffers["x"], &x_vals, "x coord (wasm profile)");
    assert_close(&buffers["y"], &y_vals, "y coord (wasm profile)");

    // CF attrs + dimension_names survive the codec swap
    let conc_meta: Value = serde_json::from_slice(
        &std::fs::read(store_dir.join("conc/zarr.json")).expect("conc/zarr.json"),
    )
    .unwrap();
    assert_eq!(
        conc_meta["dimension_names"],
        serde_json::json!(["time", "y", "x"])
    );
    assert_eq!(conc_meta["attributes"]["units"], "ug/m3");
    assert_eq!(conc_meta["attributes"]["coordinates"], "x y");
}

#[test]
fn unknown_codec_profile_is_rejected() {
    let scratch = tempfile::tempdir().unwrap();
    let (schema, ..) = fixture_schema("not-a-profile");
    let err = write_zarr_v3(&scratch.path().join("bad.zarr"), &schema)
        .expect_err("an unknown profile must be rejected");
    assert!(
        format!("{err}").contains("unknown codec profile"),
        "unexpected error: {err}"
    );
}

#[test]
fn a_bad_time_coordinate_is_rejected_before_any_io() {
    // Each record's t is the time coordinate's value and append-mode t must
    // be strictly increasing: the whole coordinate is checked up front.
    for (vals, want) in [
        (vec![0.0, 0.0], "strictly increasing"),
        (vec![3.0, 0.0], "strictly increasing"),
        (vec![0.0, f64::NAN], "NaN"),
        (vec![0.0], "has 1 values"),
    ] {
        let scratch = tempfile::tempdir().unwrap();
        let (mut schema, ..) = fixture_schema("diagnostic");
        schema.coords[0].values = vals.clone();
        let path = scratch.path().join("bad.zarr");
        let err = write_zarr_v3(&path, &schema).expect_err("a bad time coordinate");
        assert!(format!("{err}").contains(want), "{vals:?}: {err}");
        assert!(
            !path.join("zarr.json").exists(),
            "{vals:?}: wrote before checking"
        );
    }
}
