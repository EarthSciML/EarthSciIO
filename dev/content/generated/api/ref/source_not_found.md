---
title: "source_not_found"
description: "Stable error · Other"
type: "api"
api_tabs: true
---


**Tier:** stable · **Kind:** error · **Topic:** [Other](/generated/api/topics/other)

| Python | Julia | Rust |
|---|---|---|
| not exported | `SourceNotFound` | not exported |


<div class="api-tabs">

<div class="api-tab" data-lang="python" data-label="Python">
<p class="api-tab-label">Python</p>

<p class="api-absent">Python does not export this error.</p>

</div>

<div class="api-tab" data-lang="julia" data-label="Julia">
<p class="api-tab-label">Julia</p>

```julia
struct SourceNotFound <: Exception
SourceNotFound(url::String, reason::String)
SourceNotFound(url, reason)
```

Raised when the source DEFINITIVELY reports that the object does not exist —
HTTP 404/410, or no such file for `file://` — or, offline, when an absence marker
records that it did (spec/cache-format.md §3.1). Every other failure (a timeout,
a 5xx, a 403, a path that cannot be read) is a different error, because there
existence is unknown. A store-backed Zarr read turns this, and only this, into
`fill_value` for a chunk.

[Source](https://github.com/EarthSciML/EarthSciIO/blob/8b700fe87375dd2a05c2079d227901d1fb193e56/julia/src/cache.jl#L15)

</div>

<div class="api-tab" data-lang="rust" data-label="Rust">
<p class="api-tab-label">Rust</p>

<p class="api-absent">Rust does not export this error.</p>

</div>

</div>
