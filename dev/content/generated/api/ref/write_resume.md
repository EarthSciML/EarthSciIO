---
title: "write_resume"
description: "Stable function · Streaming writer"
type: "api"
api_tabs: true
---


**Tier:** stable · **Kind:** function · **Topic:** [Streaming writer](/generated/api/topics/writer)

| Python | Julia | Rust |
|---|---|---|
| not exported | `write_resume` | not exported |


<div class="api-tabs">

<div class="api-tab" data-lang="python" data-label="Python">
<p class="api-tab-label">Python</p>

<p class="api-absent">Python does not export this function.</p>

</div>

<div class="api-tab" data-lang="julia" data-label="Julia">
<p class="api-tab-label">Julia</p>

```julia
write_resume(w::EarthSciIO.StubWriter, args...; kwargs...)
write_resume(::ZarrWriter, store, base_url::AbstractString; role, n_writers, id, region, at, schema, group)
```

```julia
write_resume(w, store, base_url; role = :single, n_writers = 1, id = 0,
             region = nothing, at = nothing, schema = nothing, group = nothing) -> handle
```

Reopen a store after preemption (spec/writer.md §7); in append mode committed
records with `t > at` are discarded. Pass the same `group` to resume a stream
inside a Zarr hierarchy.

[Source](https://github.com/EarthSciML/EarthSciIO/blob/e4fa2f853b2113b69cf6d196bce48b6eef73fb79/julia/src/writer.jl#L99)

</div>

<div class="api-tab" data-lang="rust" data-label="Rust">
<p class="api-tab-label">Rust</p>

<p class="api-absent">Rust does not export this function.</p>

</div>

</div>
