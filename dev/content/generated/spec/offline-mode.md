---
title: "EarthSciIO offline-mode contract (v1)"
weight: 4
---

*Source of truth: [`spec/offline-mode.md`](https://github.com/EarthSciML/EarthSciIO/blob/main/spec/offline-mode.md).*


**Deliverable (c) of `esio-9nb.1`.** Status: normative.

Offline mode is what makes conformance deterministic and CI **hermetic**: the
refinery and every conformance run touch **no network**. It is also the campfire
C2 acceptance ("3 loaders return real arrays from cache, offline").

---

## 1. Enabling

Offline is on when **either** holds:

- the Provider / opener is constructed with `offline = true`, **or**
- the environment variable `EARTHSCI_OFFLINE` is set to a truthy value
  (`1`, `true`, `yes`, case-insensitive).

The explicit argument wins over the environment when both are present.

---

## 2. Semantics — cache-only, never the network

When offline:

1. The [`transport` registry](/generated/spec/registries/#1-transport-registry)
   is **never consulted** — no transport is constructed, no socket is opened,
   no DNS lookup is made, for any scheme (including `file`-as-download).
2. A read resolves purely against the [`store`](/generated/spec/registries/#3-store-registry):
   compute `key = sha256(resolved_url)`; if `store.get_blob(key)` is present →
   decode and return it; the stored `sha256_content` is the only integrity check.
3. A **miss** (blob absent for the resolved key) raises **`CacheMiss`**
   immediately. It is never a silent empty result and never a fallback fetch.

```
offline read(resolved_url):
    key = sha256(resolved_url)
    if not store.exists(key): raise CacheMiss(resolved_url, key)
    return reader.read_native(store.get_blob(key), ...)
```

`CacheMiss` MUST carry the `resolved_url` and `key` so a failure names exactly
which blob the corpus/cache is missing.

The one exception is an object the source **authoritatively reported absent**
while the cache was online, recorded as an absence marker
([cache-format.md §3.1](/generated/spec/cache-format/#31-absence-markers--absentkeyjson)). A
fetch that asks for markers (the store-backed Zarr reader) gets the
definitive-absence error there instead of `CacheMiss`, so a sparse store warmed
online reads offline with `fill_value` in its unwritten chunks. Without a marker
a miss is a `CacheMiss`, never `fill_value`.

**Offline mode is how to read where the sources are not visible.** Online, a
warm `file://` entry is served only when its source is present and confirmed
unchanged ([cache-format.md §4.1](/generated/spec/cache-format/#41-local-file-sources-are-rechecked-against-their-source));
a missing or unreadable source is a read failure. A cache warmed on a host that
can see the sources and read on one that cannot (compute nodes without the
mount) must therefore be read offline.

---

## 3. Conditional-GET / TTL revalidation is suppressed

The validation ladder in
[cache-format.md §4](/generated/spec/cache-format/#4-validation-and-integrity) is
**short-circuited** offline: steps that need the network (conditional GET, TTL
refresh of an incomplete period) do not run. Presence + stored content hash is
sufficient. A stale-but-present blob is **used**, not refreshed — offline trades
freshness for hermeticity by design.

---

## 4. Hermetic CI + conformance

- The conformance corpus (`conformance/corpus/cache`) **is** a pre-populated
  `$EARTHSCIDATADIR`. Point a provider at it with `offline = true` and every
  golden case resolves from disk.
- CI runs the whole suite offline → no network on the refinery, fully
  deterministic, reproducible on any machine.
- Live network fetches are a separate, **opt-in** path (`EARTHSCI_LIVE=1`), one
  smoke test per auth realm, **never** in CI. Their cached results become new
  golden fixtures.

---

## 5. Cross-language requirement

All three tracks MUST implement identical offline semantics: same enabling
flags, same cache-only resolution, the same `CacheMiss` error on a missing key.
A corpus that resolves offline in Python MUST resolve offline in Julia and Rust
from the same `cache/` directory — that is the whole point of the
[shared cache key](/generated/spec/cache-format/#1-cache-key).
