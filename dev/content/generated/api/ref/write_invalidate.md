---
title: "write_invalidate"
description: "Stable function · Streaming writer"
type: "api"
api_tabs: true
---


**Tier:** stable · **Kind:** function · **Topic:** [Streaming writer](/generated/api/topics/writer)

| Python | Julia | Rust |
|---|---|---|
| not exported | `write_invalidate!` | not exported |


<div class="api-tabs">

<div class="api-tab" data-lang="python" data-label="Python">
<p class="api-tab-label">Python</p>

<p class="api-absent">Python does not export this function.</p>

</div>

<div class="api-tab" data-lang="julia" data-label="Julia">
<p class="api-tab-label">Julia</p>

```julia
write_invalidate!(w::EarthSciIO.StubWriter, args...; kwargs...)
write_invalidate!(::ZarrWriter, h::EarthSciIO.ZarrWriteHandle, indices)
```

```julia
write_invalidate!(w, handle, indices)
```

Owner/single, indexed mode: mark committed records uncommitted so they may be
rewritten (bumps `commit_seq`).

[Source](https://github.com/EarthSciML/EarthSciIO/blob/0cfc45715deb96bd8419fa925385bbac496458fa/julia/src/writer.jl#L86)

</div>

<div class="api-tab" data-lang="rust" data-label="Rust">
<p class="api-tab-label">Rust</p>

<p class="api-absent">Rust does not export this function.</p>

</div>

</div>
