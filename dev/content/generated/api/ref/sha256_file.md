---
title: "sha256_file"
description: "Stable function · Cache"
type: "api"
api_tabs: true
---


**Tier:** stable · **Kind:** function · **Topic:** [Cache](/generated/api/topics/cache)

| Python | Julia | Rust |
|---|---|---|
| `sha256_file` | not exported | `sha256_file` |


<div class="api-tabs">

<div class="api-tab" data-lang="python" data-label="Python">
<p class="api-tab-label">Python</p>

```python
sha256_file(path, chunk_size: int = 1 << 20) -> str
```

sha256 of a file's contents, streamed so large blobs don't load to RAM.

[Source](https://github.com/EarthSciML/EarthSciIO/blob/da81f59fb0c8851b27b35fb90dbe48cba59b6be7/earthsciio/cachekey.py#L52)

</div>

<div class="api-tab" data-lang="julia" data-label="Julia">
<p class="api-tab-label">Julia</p>

<p class="api-absent">Julia does not export this function.</p>

</div>

<div class="api-tab" data-lang="rust" data-label="Rust">
<p class="api-tab-label">Rust</p>

```rust
pub fn sha256_file(path: &Path) -> Result<String>
```

Stream a file through sha256 without loading it fully into memory. Used for
integrity re-verification (cheap; off by default, on for CI/conformance).

[Source](https://github.com/EarthSciML/EarthSciIO/blob/da81f59fb0c8851b27b35fb90dbe48cba59b6be7/rust/src/key.rs#L42) · [Rust docs](https://docs.rs/earthsciio/latest/earthsciio/fn.sha256_file.html)

</div>

</div>
