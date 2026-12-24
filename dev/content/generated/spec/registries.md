---
title: "EarthSciIO extensibility registries (v1)"
weight: 3
---

*Source of truth: [`spec/registries.md`](https://github.com/EarthSciML/EarthSciIO/blob/main/spec/registries.md).*


**Deliverable (b) of `esio-9nb.1`.** Status: normative.
Machine-readable companion: [`registries.json`](https://github.com/EarthSciML/EarthSciIO/blob/main/spec/registries.json).

EarthSciIO is **extensible by construction** through three registries. Each
registry is a **name → implementation lookup**. The single load-bearing rule:

> **A new backend registers under a new name WITHOUT touching the Provider API.**
> The Provider depends only on the three *interfaces* below and resolves the
> concrete implementation by name at runtime. Adding S3 transport, a Zarr
> reader, or an object-store backend is a *registration*, never a Provider edit.

This is what lets the future S3-proxy + NetCDF→Zarr cloud path slot in later.
S3 and Zarr are registered **now as stubs** (`status:"stub"` in
`registries.json`) and exercised through the registries by `esio-9nb.8`; their
real implementations land later — with **zero** change to Provider code. What
those real implementations must deliver is charted in
[`cloud-future.md`](/generated/spec/cloud-future/) (the `esio-cloud` epic).

The three registries are orthogonal: a single fetch composes one entry from
each — `transport` gets the bytes, `store` holds them, `format` decodes them.

```
  resolved_url ──▶ [transport:scheme] ──▶ bytes ──▶ [store:name] ──▶ cached blob
                                                          │
                                          cache key = sha256(resolved_url)
                                                          ▼
                                              [format:name] ──▶ native arrays
```

Interfaces are given as **language-neutral pseudo-signatures**. Each language
track binds them to its idiom (Python `Protocol`/ABC, Julia abstract type +
methods, Rust trait); the per-language `Provider` signatures live in the plan
(§4.6) and the per-track beads.

---

## 1. `transport` registry

Keyed by **URL scheme**. Fetches a resolved URL's bytes into the cache.
**Bypassed entirely in offline mode** (the transport is never constructed when
`offline=true`).

```
interface Transport:
    schemes() -> [string]                         # e.g. ["http","https"]
    fetch(resolved_url: string,
          dest: WritablePath,                     # a tmp/<uuid>.part staging path
          conditional: {etag?, last_modified?},   # for revalidation; may be empty
          auth: AuthResolver?) -> FetchResult

FetchResult = {
    status: "downloaded" | "not_modified",        # not_modified ⇒ 304, reuse cache
    etag?: string, last_modified?: string,        # to persist into the manifest
    bytes_written: int
}
```

| name | schemes | status | notes |
|---|---|---|---|
| `http` | `http`, `https` | **active** | GET + conditional GET; mirror failover at the call site |
| `file` | `file` | **active** | local copy; expands `${EARTHSCIDATADIR}` in `file://` templates |
| `cds` | `cds` | **active** | Copernicus CDS API v1: `cds://<dataset>?<request-json>` → submit → poll job → download asset href; auth via the `cds` realm (`PRIVATE-TOKEN`) |
| `s3` | `s3` | **active** | anonymous `s3://<bucket>/<key>` → regional virtual-hosted HTTPS (region default `us-east-2` via `$EARTHSCI_S3_REGION`/`$AWS_REGION`); delegates to the `http` transport (no AWS SDK/SigV4). The `s3://` URL stays canonical in the cache key + manifest |

Registration key = **URL scheme**. The fetch layer reads the resolved URL's
scheme and looks up the transport; an unknown scheme is a registration gap, not
a Provider change. Auth resolvers (CDS/FIRMS/OpenAQ/RDA/bearer) are a separate
pluggable map injected as `auth`, never baked into a transport.

---

## 2. `format` registry

Keyed by **format name** (the "reader" registry). Opens a cached blob and
returns **CF-decoded native-grid arrays keyed by the on-disk `file_variable`
name**, plus native coordinates.

```
interface Reader:
    formats() -> [string]                         # e.g. ["netcdf"]
    extensions() -> [string]                      # sniff hints: ["nc","nc4"]
    open(blob_path: Path) -> Handle
    read_native(handle: Handle,
                variables: [string],              # file_variable names to read
                select: Selection,
                records: Records?) -> { string: NativeField }   # + coords
    dim_length(path: Path, dim: string) -> int?    # header only (§2.3)
    configured(options: {string: any}) -> Reader?  # loader-declared decode options

Records = { dim: string, indices: [int] }          # 0-based, file-local (§2.1)

NativeField = { dtype, dims: [string], shape: [int], data, fill_value? }
```

### 2.1 Reader options (`reader_kwargs`)

A loader carries **format-specific decode options** alongside its format name:
Python/Julia spell them `reader_kwargs` on the `DataSource` and splat them into
`read_native`; Rust spells them `DataSource.reader_options` and resolves them
once, at Provider construction, through `Reader::configured` (its trait method
signature takes no kwargs, so a *configured reader instance* is the Rust idiom).
Either way the meaning is one thing:

> **How a format is decoded is a property of the DECLARATION, not of the
> caller.** An `.esm` data loader that says `{"member_glob": "*egu*",
> "skip_header_row": true}` decodes correctly through any binding, without a
> caller hand-building a registry of pre-configured readers.

An option a reader does not recognise **MUST** be an error at construction, not
a silently-ignored key — an ignored `member_filter` typo reads back as an empty
selection or a mis-parsed table, arbitrarily far from its cause. Reader options
never enter the cache key (the blob is the whole file; member selection and
header handling are decode-side).

**Per-track availability is machine-readable, not prose.** `registries.json`
carries a `reader_options` array on the format entry, and each option lists the
`tracks` that really provide it (plus `extensions` for anything one track adds
in process, and `used_by_provider` for whether each track's *Provider* chooses
to use it). This file's tables are the explanation; that array is the contract.
The reason is specific: an out-of-process caller reads `registries.json` to
decide what to ask a binding for, so an option advertised there and implemented
in one track only reads back as a `TypeError`/`MethodError` in the others — and
**no conformance case can catch that**, because a corpus case pins decoded
ARRAYS and a missing option produces no array to compare. Each track therefore
asserts the file's claims about *itself* against its own readers
(`tests/test_registry_dispatch.py`, `julia/test/test_registries.jl`,
`rust/tests/registry_spec.rs`); all three read the same file, which is what makes
the three tracks' claims about each other checkable.

| name | ext | status | notes |
|---|---|---|---|
| `netcdf` | `nc`,`nc4`,`cdf` | **active** | CF decode (§decode in [conformance.md](/generated/spec/conformance/#decode)). **`variables` is a projection pushed into the decode** in all three tracks: an unrequested data variable is never decoded (a GEOS-FP A1 file carries 47 of them and a loader wants one), coordinates are always returned, an empty list reads every variable, and a requested name absent from the blob is an error listing what is present. **`select` is honoured at DECODE time**: the same blob is fetched under the same cache key and only the requested hyperslab is materialised, so `supports_selection` is true while `store_backed` stays false. Axes are the shared 0-based vocabulary (`"all"`/`{indices}`/`{slice}`), positional over file-order dims of the **decoded fields** whose rank matches, then applied by dimension NAME to every array **and every coordinate**; a time axis that is not `"all"` is refused (record selection is the Provider's). **TEXT variables are `string` fields in every track** (a `char` array, a NetCDF-4 `NC_STRING`), never skipped by any of them: a `char` variable's last dimension is the string LENGTH exactly when nothing else claims it as an axis, so `char label(n, strlen)` is n NUL-stripped strings and a 1-D `char label(strlen)` on a private dimension is a scalar string, while `char label(n)` beside a `float value(n)` stays n one-character strings. A consumed string length is not an axis: it never enters the positional rank match (`char label(n, strlen)` is RANK 1) and a selection naming one is an error, not a silent truncation of every string. **`records = {dim, indices}` is how the Provider then pushes the records it chose** (all three tracks; `registries.json` `reader_options` is the machine-readable per-track list): absolute, file-local, 0-based, honoured in the order given, duplicates legal, out-of-range / unknown dim / empty list / a `select` narrowing the same dim all errors — the reader is told the records and never the cadence. Julia's `indices` additionally accepts a `len -> indices` callable resolved inside the reader's own open, or a `(len, axis) -> indices` one that is also handed the dimension's own raw coordinate so the Provider can find its record by the file's time axis ([esm-sources.md](/generated/spec/esm-sources/) §2.5); that is an in-process convenience, the LIST is the wire form, and Python/Rust refuse a callable by name. Which track's Provider USES the option is a separate, per-track performance decision recorded in `used_by_provider`, not a contract term: Julia's Provider pushes down (it keeps no decoded-file buffer and chooses its records, by the file's own time axis, inside the reader's one open), while Python's and Rust's keep a 2-entry LRU of decoded files that amortises one whole-file decode over every tick in the file, so pushing down would replace one decode per FILE with one per TICK (measured 25.7x/3.0x per-tick worse in Python and 5.3x/2.3x in Rust on 24-record A1-shaped and 8-record A3dyn-shaped files). A `records` baked into a loader's `reader_kwargs` beside a cadence is refused at construction in every track: it would narrow the record axis behind the Provider's own tick→record resolution, so every tick would read the same record and a 2-record bracket would degenerate to a constant field with no error anywhere. `dim_length` (§2.3) is the metadata read that makes those indices computable before the decode. See [conformance.md](/generated/spec/conformance/#decode) "NetCDF decode notes" |
| `geotiff` | `tif`,`tiff` | **active** | raster bands via GDAL; Py first, Jl/Rs may lag (R5) |
| `csv` | `csv`,`txt` | **active** | points: numeric cols → float64, others → string; UTF-8 (BOM dropped); `header_row` 0-based in every track; a repeated header name or a `numeric_columns` entry absent from the header is an error |
| `json` | `json` | **active** | points (e.g. station-discovery payloads): a JSON array of records at `records_path` (object keys from the root; default the root) becomes a points table. Each record is an object whose leaves are the fields, a nested object flattened with `.` (`coordinates.latitude`); the fields are the union over the records, each a rank-1 array on `index`, no coordinates, and a field a record lacks is `null` there. Type from the non-null values: numbers → `float64` (`null` → NaN), strings → `string` (`null` → `""`), booleans → `bool` (`null` is an error), all `null` → `float64` NaN; mixed kinds are an error. `numeric_columns` reads a field as `float64` whatever its cells, parsing a string that holds a decimal number. `variables` projects the flattened names, and only decoded fields are typed, so an array-valued field (an OpenAQ `sensors` list) is readable by leaving it out; a decoded array is an error. An integer becomes the nearest float64, and a zero is `+0.0` whatever its sign. A number outside the float64 range, the non-JSON literals `NaN`/`Infinity`, a lone UTF-16 surrogate escape and nesting deeper than 127 levels are parse errors anywhere in the document, decoded or not; of duplicate member names the last wins. Every error carries a shared `json_*` code. All three tracks; `conformance/corpus/scenarios/json-reader.json` pins the decode |
| `shapefile` | `shp`,`zip` | **active** | ESRI shapefile as a feature table, decoded by a third-party library per track (pyshp / Shapefile.jl / the `shapefile` crate). **One row per PART** (outer ring + holes, mainland + islands), `.dbf` attributes replicated, plus `shape_index`/`part_index`/`n_parts`; `geometry` is `float64[index, vertex, xy]` right-padded by **repeating the final vertex** (esm-spec §8.6.1) with vertices stored verbatim; `nvert_max` pads to a DOCUMENT-declared vertex-axis length instead (a longer part is an error, never a truncation); `xmin`/`ymin`/`xmax`/`ymax` are the record's **stored** bbox; `shape_type` + `crs_wkt` are one-element `meta` string fields. dbf dtypes `N`/`F`→float64 (blank→NaN), `L`→bool, `D`→`YYYYMMDD`, `C`/`M`→string, with `numeric_columns` forcing named `C` columns to float64. A row is deleted **iff** its flag byte is `*` — any other byte, `NUL` included, is live — and a deleted row drops its shape too. The fetchable form is a `.zip`: `member` names the `.shp` (sidecars share its stem), absent `member` requires exactly one, and a bare `.shp` decodes geometry only; none of `member`/`numeric_columns`/`nvert_max` enters the cache key. Reader-only (no reproject/convert/orient/classify/remap) |
| `ff10` | `ff10`,`csv` | **active** | FF10 point long-format (SMOKE/Emissions.jl `FF10_POINT`): `#` header skipped, fixed 77-col schema, numeric→float64 (blank→NaN), ids/codes/text→string; zip member via reader `member` kwarg; multi-member via `members` (explicit list) and/or `member_glob` (fnmatch-style `*`/`?`/`[...]`, case-sensitive, matched against the full member path) — union, deduplicated, rows concatenated in ascending lexicographic (byte) member-name order; absent explicit member / zero-match glob ⇒ error; directory placeholder entries (names ending `/`) never selected; `member` mutually exclusive with `members`/`member_glob`; `skip_header_row` drops exactly one asserted `country_cd` header line per selected input (first non-comment line's first field must be `country_cd` case-insensitively, else error — never silently drops a data row). None of member/members/member_glob/skip_header_row enter the cache key (the blob is the whole zip). Reader-only (no pivot/convert/normalize/filter) |
| `parquet` | `parquet`,`parq`,`pq` | **active** (all three tracks) | Apache Parquet as a **flat table**: every column becomes a rank-1 field over `index`, keyed by its on-disk column name, no coordinates. Decoded by a third-party library per track (arrow-rs's `parquet` crate in Rust, pyarrow in Python, Parquet2.jl in Julia). A Parquet column's logical type is explicit, so the dtype is a total function of the Arrow type: `Boolean`→bool; `Int8`/`Int16`/`Int32`/`UInt8`/`UInt16`→int32 and `Int64`/`UInt32`/`UInt64`→int64 (**the same narrow/wide split as `netcdf`**); floats and `Decimal128`/`Decimal256`→float64 (unscaled ÷ 10^scale); `Utf8`/`LargeUtf8`/`Utf8View`→string; `Dictionary(_,V)`→`V` expanded; `Null`→float64 all-NaN. A `uint64` past `int64::MAX` is an error naming the row, never a wraparound. **Temporal columns ride as their raw integer, undecoded** (`Date32`/`Time32`→int32, `Date64`/`Time64`/`Timestamp`/`Duration`→int64): the Arrow unit and timezone are **not** applied, the rule a CF time axis gets, because an epoch offset → instant is ESS's job. Nested/binary columns have no rank-1 reading — naming one in `variables` is an error, unrequested it is simply not a field. **Null policy:** a null float is `NaN` (the CF `_FillValue` fold) with `fill_value` null; a null **integer, string or boolean is an error** naming the column and row, since those types have no NaN and a default would be a real value silently standing in for a missing one. `null_int` (substituted **and** reported in `fill_value`, like a surviving CF integer fill) and `null_string` open that gate only when the document declares them; a boolean has no such option. `float_columns` forces named columns to float64 whatever their on-disk type — the Parquet twin of shapefile's `numeric_columns` — and does double duty: an integer column whose missing cells must be NaN, **and** a column of fixed-decimal **text** (corpora needing byte-reproducible floats store them as strings, not IEEE doubles; the MOVES snapshots write `meanBaseRate` as `"261.000000000000"`), trimmed and parsed, blank→NaN, anything else unparseable an error naming column/row/text. **Column projection pushes down**: `variables` become a `ProjectionMask`, so only those column chunks are read off disk; empty reads all; an absent name is an error listing what is present. A zero-row file is **typed, not absent** (the schema is in the footer). None of `float_columns`/`null_int`/`null_string` enters the cache key. Reader-only (no row selection/filter/code-map/remap/convert) |
| `zarr` | `zarr` | **active** | **store-backed** Zarr **v2 and v3**, detected per array (v2 `.zarray`/`.zattrs` or v3 `zarr.json`; no consolidated metadata, so `variables` is required); lazy orthogonal chunk selection (fetch only intersecting chunk/shard objects); float dtypes→float64, integer dtypes keep their width; dims from v3 `dimension_names` or `_ARRAY_DIMENSIONS` (else `dim_0…`); `fill_value` not→NaN; no coords. **Per track:** Rust (`zarrs`) and Python (zarr-python 3) read v2 and v3 generally — blosc/zstd/gzip/none, C or F order, the v3 `sharding_indexed` codec with crc32c. **Julia** reads v2 with blosc/zstd/none compressors (C or F order) but v3 **only as sharded arrays**: the `sharding_indexed` codec is required, inner codecs `bytes` + blosc or zstd, no `transpose` (C order only), `index_location = end` only, data types f4/f8/i4/i8/u4/u8. An unsharded v3 array, or one outside that subset, is an error in Julia — a known conformance gap, not the contract. A `select` in either form (§2.2): positional `axes` over arrays of matching rank, or named `dims` over every array carrying the dimension — either way only the intersected chunk/shard objects are fetched |

### 2.2 Selection capability (`supports_selection` / `store_backed`)

A reader declares `supports_selection` when it can honour an orthogonal `select`
**without materialising the whole array**. That is the whole promise; it says
nothing about what is FETCHED, and the two are genuinely different:

| `supports_selection` | `store_backed` | what a `select` saves | reader |
|---|---|---|---|
| `true` | `true` | fetch **and** decode — only the intersecting chunk objects are downloaded | `zarr` |
| `true` | `false` | decode only — the whole blob is still fetched under the same `sha256(url)` key | `netcdf` |
| `false` | — | nothing; a `select` aimed at it is an error, raised before any fetch | `csv`, `ff10`, `parquet`, `shapefile`, `geotiff` |

Callers read the pair, and there is deliberately no third capability flag:
`supports_selection` answers "may I push this down?", `store_backed` answers
"will the download shrink too?". EarthSciAST's `provider_supports_selection` is a
single boolean, and a second capability would have to be threaded through it for
a distinction only a caller optimising *transfers* can act on.

**Two spellings, one vocabulary.** A `select` names its axes either
**positionally** — `{"axes": [...]}`, over the file-order dims of the fields
whose rank equals the axis count — or **by dimension name** — `{"dims": {"<dim>":
<selector>, ...}}`, applied to every field and coordinate that carries the
dimension, whatever its rank, unnamed dimensions `"all"`
([prefetch.md](/generated/spec/prefetch/) §2.1). Exactly one of the two keys. The selectors and
their rules (0-based, half-open, bounds-checked, never dropping a dimension,
empty legal, order and repetition kept, a non-`"all"` time axis refused) are
the same in both. The named form exists because a positional window cannot
cover a provider whose fields differ in rank or carry a staggered dimension: a
3-axis `select` binds position 2 to `lon` for `ps(time, lat, lon)` and to
`lon_edge` for `u(time, lat, lon_edge)`. Every reader that answers
`supports_selection` takes both forms in every track; `registries.json`
records it per track under each selection-capable format's `selection.forms`.

A selection **never** changes the cache key. The blob a whole-file reader windows
is the same blob it would have read whole, keyed by `sha256(resolved_url)`; the
`#bytes=<a>-<b>` convention (`cache-format.md` §1) exists for the different case
where the *fetch* narrows.

**Hard boundary (Risk R3):** the reader applies **read/decode** semantics only —
CF `scale_factor`/`add_offset`, `_FillValue` → NaN, endianness, chunking. It
does **not** remap `file_variable` → schema name and does **not** apply the
loader's `unit_conversion`. Those are ESS contract semantics and stay in ESS.
The native array is keyed by the **on-disk** variable name.

Format is selected by the loader's declared format (or a content-type /
extension sniff), **never** by trusting the cache-blob suffix alone.

### 2.3 Metadata shape queries (`array_shape` / `dim_length`)

A caller decides WHAT to ask for before paying to decode anything, so both
reader families expose a metadata-only shape query:

| query | reader family | reads | answers |
|---|---|---|---|
| `array_shape(reader, cache, base_url, var)` | store-backed (`zarr`) | the array's `.zarray`, never a chunk | the full native shape of one array |
| `dim_length(reader, path, dim)` | whole-file (`netcdf`) | the blob's header, never an array | the length of one dimension |

Both default to "cannot answer" (`nothing`/`None`) for a reader that does not
implement them, and a caller must treat that as "read whole and slice on my own
side" rather than as an error. `dim_length` is what makes a `records` pushdown
(`conformance.md`, "NetCDF decode notes") expressible out of process at all: the
records a cadence owner wants are `mod1(tick, len)` of the file's own record axis,
so `len` has to be known before the decode that the selection is meant to narrow.
All three tracks answer it for `netcdf` (`registries.json`
`format.netcdf.metadata_queries` is the machine-readable list).

In process, that costs a second open of the blob — **measured at 16.9 ms on a
GEOS-FP A1 file against the 2.9 ms the record selection saves there** — which is
why the `records` option ALSO accepts a `len -> indices` callable resolved inside
the decode's own open in the Julia track, whose Provider pushes down on every
sample and would otherwise pay that second open per sample. The list stays the
wire form and the only portable one: Python and Rust refuse a callable by name,
because a spelling that cannot cross a process boundary has no place in a
contract an out-of-process caller reads.


---

## 3. `store` registry

Keyed by **store name** (the "backend" registry). Where the content-addressed
cache physically lives. Realizes the layout in
[cache-format.md](/generated/spec/cache-format/#2-on-disk-layout); the cache **key** is
store-independent.

```
interface Store:
    name() -> string                              # "local"
    exists(key: string) -> bool
    get_blob(key: string) -> Path | bytes | None  # None ⇒ cache miss
    put_blob(key: string, staged: Path) -> void   # atomic commit from tmp staging
    get_meta(key: string) -> Manifest | None
    put_meta(key: string, manifest: Manifest) -> void
    lock(key: string) -> Lock                      # advisory; scope = one blob fetch
    # absence markers (cache-format.md §3.1); optional — a store without them
    # records nothing, and an offline read of a sparse chunk then raises CacheMiss
    get_absent(key: string) -> AbsentMarker | None
    put_absent(key: string, marker: AbsentMarker) -> void   # also drops blob + manifest
    remove_absent(key: string) -> void
```

| name | status | notes |
|---|---|---|
| `local` | **active** | `$EARTHSCIDATADIR` filesystem; `flock` + atomic rename |
| `s3` | **stub** | object store; conditional PUT / `If-None-Match` as the lock analog |

Registration key = **store name** (config-selected). Swapping `local`→`s3`
changes where blobs live; the Provider, the key scheme, and every reader are
untouched.

---

## 4. How the Provider stays unchanged (the invariant, restated)

```
Provider(loader, *, window, offline, auth)        # depends on the 3 INTERFACES only
   transport = transport_registry[scheme_of(url)] # resolved by name
   store     = store_registry[config.store]        # resolved by name
   reader    = format_registry[loader.format]      # resolved by name
```

Adding a backend = add one row to the relevant table in `registries.json` and
register its implementation. No row in this document, and no line in the
Provider, changes shape when S3/Zarr/object-store arrive. `esio-9nb.8` proves
this by registering and exercising the S3 + Zarr **stubs** through exactly these
three lookups.
