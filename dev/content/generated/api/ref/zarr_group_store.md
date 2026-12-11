---
title: "zarr_group_store"
description: "Stable type · Streaming writer"
type: "api"
api_tabs: true
---


**Tier:** stable · **Kind:** type · **Topic:** [Streaming writer](/generated/api/topics/writer)

| Python | Julia | Rust |
|---|---|---|
| not exported | not exported | `ZarrGroupStore` |


<div class="api-tabs">

<div class="api-tab" data-lang="python" data-label="Python">
<p class="api-tab-label">Python</p>

<p class="api-absent">Python does not export this type.</p>

</div>

<div class="api-tab" data-lang="julia" data-label="Julia">
<p class="api-tab-label">Julia</p>

<p class="api-absent">Julia does not export this type.</p>

</div>

<div class="api-tab" data-lang="rust" data-label="Rust">
<p class="api-tab-label">Rust</p>

```rust
pub struct ZarrGroupStore<S> {
    /* private fields */
}

impl<S> ZarrGroupStore<S> { pub fn open(store: Arc<S>, group: &str) -> Result<Arc<Self>> }

impl<S: ReadableWritableStorageTraits + 'static> ZarrGroupStore<S> { pub fn create(store: Arc<S>, group: &str) -> Result<Arc<Self>> }

impl<S: ReadableWritableStorageTraits> ZarrGroupStore<S> { pub fn create_with(store: Arc<S>, group: &str, put_if_absent: impl FnMut(&S, &StoreKey, Bytes) -> Result<()>) -> Result<Arc<Self>> }
```

A view of a Zarr v3 group within a shared store. Pass it to
[`ZarrStreamWriter`](/generated/api/ref/stream_writer) or the writer's read-back
functions to keep each grid's arrays and manifest under its group path.

[Source](https://github.com/EarthSciML/EarthSciIO/blob/e4fa2f853b2113b69cf6d196bce48b6eef73fb79/rust/src/format/zarr_group.rs#L18) · [Rust docs](https://docs.rs/earthsciio/latest/earthsciio/struct.ZarrGroupStore.html)

</div>

</div>
