---
title: "absent_marker"
description: "Stable type · Other"
type: "api"
api_tabs: true
---


**Tier:** stable · **Kind:** type · **Topic:** [Other](/generated/api/topics/other)

| Python | Julia | Rust |
|---|---|---|
| `AbsentMarker` | `AbsentMarker` | `AbsentMarker` |


<div class="api-tabs">

<div class="api-tab" data-lang="python" data-label="Python">
<p class="api-tab-label">Python</p>

```python
class AbsentMarker
AbsentMarker(url: str, recorded_at: str, reason: str, schema: str = ABSENT_SCHEMA_TAG)
AbsentMarker.to_json() -> str
@classmethod AbsentMarker.from_json(text: str) -> AbsentMarker
```

In-memory view of `absent/<key>.json` (`spec/cache-format.md` §3.1):
the source authoritatively reported `url` absent at `recorded_at`.

Schema: `spec/schemas/absent.schema.json`. Written like a manifest:
sorted keys, indent 2, trailing newline.

[Source](https://github.com/EarthSciML/EarthSciIO/blob/8b700fe87375dd2a05c2079d227901d1fb193e56/earthsciio/manifest.py#L82)

</div>

<div class="api-tab" data-lang="julia" data-label="Julia">
<p class="api-tab-label">Julia</p>

```julia
struct AbsentMarker
AbsentMarker(url::String, recorded_at::String, reason::String)
AbsentMarker(url, recorded_at, reason)
```

`absent/<key>.json` (spec/cache-format.md §3.1): the source authoritatively
reported `url` absent (HTTP 404/410, or no such file) at `recorded_at`. Read
offline by store-backed Zarr reads, which turn it into `fill_value`.

[Source](https://github.com/EarthSciML/EarthSciIO/blob/8b700fe87375dd2a05c2079d227901d1fb193e56/julia/src/manifest.jl#L66)

</div>

<div class="api-tab" data-lang="rust" data-label="Rust">
<p class="api-tab-label">Rust</p>

```rust
pub struct AbsentMarker {
    pub reason: String,
    pub recorded_at: String,
    pub schema: String,
    pub url: String,
}

impl AbsentMarker { pub fn new(url: impl Into<String>, reason: impl Into<String>) -> Self }

impl AbsentMarker { pub fn to_json_bytes(&self) -> Result<Vec<u8>> }

impl AbsentMarker { pub fn from_json_bytes(data: &[u8]) -> Result<AbsentMarker> }
```

`absent/<key>.json` (`spec/cache-format.md` §3.1): the source
authoritatively reported `url` absent (HTTP 404/410, or no such file) at
`recorded_at`. Read offline by store-backed Zarr reads, which turn it into
`fill_value`. Same serialization as a [`Manifest`](/generated/api/ref/manifest).

[Source](https://github.com/EarthSciML/EarthSciIO/blob/8b700fe87375dd2a05c2079d227901d1fb193e56/rust/src/manifest.rs#L91) · [Rust docs](https://docs.rs/earthsciio/latest/earthsciio/manifest/struct.AbsentMarker.html)

</div>

</div>
