---
title: "window"
description: "Stable type · Providers"
type: "api"
api_tabs: true
---


**Tier:** stable · **Kind:** type · **Topic:** [Providers](/generated/api/topics/providers)

| Python | Julia | Rust |
|---|---|---|
| `Window` | not exported | `Window` |


<div class="api-tabs">

<div class="api-tab" data-lang="python" data-label="Python">
<p class="api-tab-label">Python</p>

```python
Window = tuple[TimeLike, TimeLike]
```

A run window `(start, end)` — half-open `[start, end)`.

[Source](https://github.com/EarthSciML/EarthSciIO/blob/e4fa2f853b2113b69cf6d196bce48b6eef73fb79/earthsciio/provider.py#L84)

</div>

<div class="api-tab" data-lang="julia" data-label="Julia">
<p class="api-tab-label">Julia</p>

<p class="api-absent">Julia does not export this type.</p>

</div>

<div class="api-tab" data-lang="rust" data-label="Rust">
<p class="api-tab-label">Rust</p>

```rust
pub type Window = (OffsetDateTime, OffsetDateTime);
```

A run window `(start, end)` — half-open `[start, end)`.

[Source](https://github.com/EarthSciML/EarthSciIO/blob/e4fa2f853b2113b69cf6d196bce48b6eef73fb79/rust/src/provider.rs#L54) · [Rust docs](https://docs.rs/earthsciio/latest/earthsciio/type.Window.html)

</div>

</div>
