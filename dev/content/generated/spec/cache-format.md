---
title: "EarthSciIO shared cache + manifest format (v1)"
weight: 2
---

*Source of truth: [`spec/cache-format.md`](https://github.com/EarthSciML/EarthSciIO/blob/main/spec/cache-format.md).*


**Deliverable (a) of `esio-9nb.1`.** Status: normative. Cache-format version: `v1`.

This is the contract that makes the cache **shared across languages**: a file
fetched by the Python track must be reused, byte-for-byte and without re-fetch,
by the Julia and Rust tracks (and vice-versa). It is realized by the
[`store` registry](/generated/spec/registries/#3-store-registry); the `local`
backend's on-disk form is specified here.

---

## 1. Cache key

The cache is **content-addressed by the resolved URL**: `key =
sha256(resolved_url)`.

```
key = lowercase_hex( sha256( utf8(resolved_url) ) )
```

- `resolved_url` is the URL **after** time-anchor + parameter expansion — i.e.
  the exact URL that would be fetched for one time slice / tile. Per-time-slice
  files are therefore distinct cache entries. (URL resolution itself — the port
  of ESS `time_resolution` + `url_template` — is pure and lives in the cores;
  this spec starts from the already-resolved URL.)
- Encoding is **UTF-8, no trailing newline**, the URL exactly as resolved (no
  normalization, no percent-encoding changes, no case folding). All three
  languages MUST hash the identical byte string.
- Sub-range / byte-slice requests append `#bytes=<a>-<b>` to the URL **before**
  hashing, so a sub-slice is its own entry.

The key is **store-independent**: the same key addresses the blob whether it
lives on local disk or in an S3 object store.

> Worked example (from the conformance corpus):
> `sha256("https://data.earthsci.dev/era5/2018/11/20181108.nc")` =
> `11cdcec111409f586e6afc432e1a6da47e6f97ccf3715e5db8554632b00671c1`.

---

## 2. On-disk layout

The `local` store backend's form. Root = `$EARTHSCIDATADIR` (see §5). Everything lives under a version directory
so a format bump invalidates the whole cache by changing one path segment.

```
$EARTHSCIDATADIR/
  v1/                                       # cache-format version (this spec)
    blobs/<key[:2]>/<key>.<ext>             # the downloaded file
    meta/<key>.json                         # the manifest (§3)
    absent/<key>.json                       # an absence marker (§3.1)
    locks/<key>.lock                        # per-blob advisory lock (§6)
    tmp/<uuid>.part                         # atomic-rename staging (§6)
```

- `<key[:2]>` is the first two hex chars of the key — a 256-way fan-out so no
  single directory holds every blob.
- `<ext>` is taken from the URL / content-type for **human debuggability only**.
  Lookups are by `<key>`, never by extension; a reader is selected by the
  [`format` registry](/generated/spec/registries/#2-format-registry), not the suffix.
- The filesystem **is** the index — there is no separate index database. A
  loader-level manifest (all anchors covering a run window) is computed on
  demand from URL resolution, not stored.

---

## 3. Manifest — `meta/<key>.json`

Every blob has a sibling manifest carrying its validation + provenance state.
Schema: [`schemas/manifest.schema.json`](https://github.com/EarthSciML/EarthSciIO/blob/main/spec/schemas/manifest.schema.json).

| Field | Type | Required | Meaning |
|---|---|---|---|
| `schema` | `"earthsciio/manifest/v1"` | no | manifest schema tag |
| `url` | string | **yes** | the resolved source URL (its sha256 is `key`) |
| `etag` | string \| null | yes¹ | HTTP ETag, for conditional GET (`If-None-Match`) |
| `last_modified` | string \| null | yes¹ | HTTP Last-Modified, for `If-Modified-Since` |
| `validator_url_sha256` | hex(64) | no | sha256 of `earthsciio-validator-url-v1:` followed by the effective URL that supplied the validators, encoded as UTF-8 |
| `sha256_content` | hex(64) | **yes** | sha256 of the blob bytes (self-pinned integrity) |
| `bytes` | int ≥ 0 | **yes** | blob size; MUST equal the on-disk length |
| `fetched_at` | RFC 3339 UTC | **yes** | when the blob was fetched |
| `source_loader` | string \| null | yes¹ | `.esm` loader that resolved the URL (provenance) |
| `auth_realm` | string \| null | yes¹ | realm used (e.g. `cds`), or null; **never credentials** |

¹ The key carries `null` when not applicable; the field is always present.

The manifest maps the bead's required fields directly:
**source-url** → `url`, **etag** → `etag`, **checksum** → `sha256_content`,
**fetched-at** → `fetched_at`, **byte-size** → `bytes`.

Credentials are **never** written to the manifest (only the realm name). The
`.esm` contract carries no cache/auth/checksum fields — those are runtime-only
and owned here, consistent with the ESS schema's stated intent.

Entries with a missing field or an earlier candidate-only hash can still be
read. Their next revalidation fetches unconditionally and updates the fingerprint.
Older Rust readers reject manifests with the field, including during offline reads.

### 3.1 Absence markers — `absent/<key>.json`

A Zarr store encodes a chunk that was never written by **not having the
object**: the source answers "not found" and the reader fills the region with
`fill_value`. Online that answer comes from the source. Offline it cannot,
and a plain cache miss says only that the object was never cached, not that the
store lacks it — so a miss must stay a read failure (esm-spec §8.2.1). An
absence marker is how the cache remembers the source's answer, so that a store
read online once can be read offline afterwards, sparse chunks included.

Schema: [`schemas/absent.schema.json`](https://github.com/EarthSciML/EarthSciIO/blob/main/spec/schemas/absent.schema.json). Written
sorted-keys, indent 2, trailing newline, like a manifest:

| Field | Type | Required | Meaning |
|---|---|---|---|
| `schema` | `"earthsciio/absent/v1"` | **yes** | marker schema tag |
| `url` | string | **yes** | the resolved (canonical) URL the source reported absent; its sha256 is `key` |
| `recorded_at` | RFC 3339 UTC | **yes** | when the absence was observed |
| `reason` | string | **yes** | a bounded diagnostic such as `HTTP 404` or `no such file`, without candidate URLs |

**Only a request that asks for markers reads or writes them.** The store-backed
Zarr reader asks, for every object it fetches (metadata and chunks alike); no
other reader does, so a missing whole file is never turned into anything but the
error it was before. The per-track spelling: Python
`Cache.fetch(..., record_absence=True)`, Julia
`fetch_blob(c, url; record_absence = true)`, Rust
`FetchRequest::new(url).record_absence(true)`.

**Written** online, under the key's lock, when **every** candidate (the canonical
URL and each mirror) answered with a definitive absence — HTTP 404 or 410, or no
such file for `file://`. Any other failure (a timeout, a 5xx, a 403, a path that
cannot be read) leaves existence unknown and writes nothing. Recording a marker
**deletes the key's blob and manifest** before publishing the marker. If the
update stops between invalidation and publication, the key is an offline miss.
The fetch then fails with the definitive-absence error exactly as it would have
without the marker.

**Removed** whenever a blob is committed for the key: a download always wins over
an earlier absence.

**Read** only offline. An offline fetch that asks for markers and finds no blob
for the key consults `absent/<key>.json`; if it is present and its `url` equals
the requested URL, the fetch fails with the track's **definitive-absence error**
(Python `FetchError` with `not_found` true, Julia `SourceNotFound`, Rust
`Error::NotFound`) — the same error the source's own "not found" produces online,
which the Zarr reader turns into `fill_value`. With neither a blob nor a marker
the fetch raises `CacheMiss`, as every offline miss does. A blob, when present,
is served and the marker is not consulted.

**Validity.** A marker is the absence counterpart of a data entry and goes stale
the same way: the source may later write the object. It is handled as a data
entry is:

- **Online it is never trusted.** Every online fetch asks the source again,
  whatever the marker says, so an object written since is downloaded and
  replaces the marker, and one still absent refreshes it. (A `file://` data
  entry is rechecked against its source online, §4.1; a marker has no bytes to
  compare, so the recheck *is* the fetch.)
- **Offline it is served as recorded**, without a freshness check — exactly as
  a stale-but-present blob is (offline-mode.md §3). A run that needs objects
  written since the cache was warmed must read online once.

**Invalidation by hand** deletes `absent/<key>.json` together with the blob and
manifest (§4).

**Upgrading.** Markers are additive within `v1`; no format bump. A cache written
by an implementation that predates them has none, so an offline read of a sparse
chunk it never cached raises `CacheMiss` until the store has been read once
online by an implementation that records them. An older implementation reading
a newer cache never looks in `absent/`, so to it a key that has only a marker is
an ordinary miss.

---

## 4. Validation and integrity

A cache **hit** requires the blob to be present **and valid**. Validity is
decided in this order (first applicable wins):

0. **Local source recheck** — for a `file://` source, compare the file the URL
   names against the manifest that was written when it was ingested, yielding
   `current` / `replaced` / `missing` / `unknown`. See
   [§4.1](#41-local-file-sources-are-rechecked-against-their-source); it is a
   separate rung because it is the only one that can consult the source itself,
   and the only one that can answer "I could not tell".
1. **Content hash** — if a loader-declared checksum exists (none today; future
   `source.checksums` schema field), verify `sha256(blob)` against it. Strongest.
2. **Declared immutability** — a static loader (no `temporal`) or a closed past
   period (e.g. `file_period:P1D` for a past date) cannot change, so it is a hit
   with **no network access at all**. An implementation MUST NOT revalidate one.
3. **Revalidation** — if `etag`/`last_modified` are stored, revalidate with
   `If-None-Match` / `If-Modified-Since`. A `304 Not Modified` validates the
   cached blob for reuse. Send validators only on a request whose URL matches
   `validator_url_sha256`, checking each redirect hop before sending it.
4. **TTL from `temporal`** — a current/incomplete period ⇒ short TTL.

Rules 2 and 3 were previously the other way round, on the reasoning that
validators beat heuristic freshness. They do beat rule 4, which is a heuristic —
but rule 2 is a *declaration*, and a conditional GET against an immutable source
can only ever answer "unchanged". The old order also made rule 2 **unreachable
in practice**: S3 returns an ETag on every object, so every warm cache hit
against an S3-backed store paid a round-trip to learn nothing. Measured on a
596,444-cell zarr store that cost 85.9 ms per chunk against a 0.078 ms local
read, and dominated the wall clock of runs whose data was already on disk.

In **offline mode** (see [offline-mode.md](/generated/spec/offline-mode/)) none of the network
steps run: presence + stored `sha256_content` is the only check. Rung 0 does not
run offline either — offline trades freshness for hermeticity by design
([offline-mode.md §3](/generated/spec/offline-mode/#3-conditional-get--ttl-revalidation-is-suppressed)),
and there is no transport left to re-ingest with.

- **Integrity**: `sha256_content` is always computed and stored on fetch.
  Re-verification on read is cheap and **off by default, on for CI/conformance**.
  Note what it is: it hashes the **cached blob** against its own manifest —
  cache-internal consistency, the copy against the record of the copy. It cannot
  see a replaced source, which is what §4.1 is for; the two are different
  questions and both are worth asking.
- **Invalidation**: bump `v1/` to invalidate everything; delete a single blob on
  hash mismatch; a `cache clear [--loader X] [--before T]` utility (core-track).
  One entry is invalidated by hand by deleting **both** its `blobs/<key>[.ext]`
  and its `meta/<key>.json` (and its `absent/<key>.json`, if any — §3.1). Deleting only the manifest is NOT enough: a
  manifest-less blob is a miss in Rust and Python but is served on presence
  alone in Julia (§4.1), so the entry would survive in one track and not the
  others. `key` is `sha256` of the resolved URL, so
  `printf %s "<resolved url>" | sha256sum` names both files.

---

### 4.1 Local `file://` sources are rechecked against their source

Rules 1-4 all ask whether a **remote** source may have changed, and answer with
validators, a declaration, or a heuristic. A `file://` source needs none of
that: the truth is a `stat` away.

Before serving a warm `file://` entry an implementation **MUST** compare the
named file against the manifest, unless the operator has explicitly turned the
rung off (`EARTHSCI_REVALIDATE_FILE`, or the per-track argument below — both
documented under *Cost*):

| on disk | state | verdict |
|---|---|---|
| nothing there, or not a regular file | `missing` | **re-ingest** (the transport then reports the real absence, or a mirror serves) |
| cannot be read at all (no permission, not mounted here, I/O error) | `unknown` | **re-ingest** (the transport then reports the read failure, or a mirror serves) |
| length != `bytes` | `replaced` | **re-ingest** |
| length == `bytes` but `sha256(file)` != `sha256_content` | `replaced` | **re-ingest** |
| length == `bytes` and hash matches | `current` | **hit** — serve the cached blob, re-ingest nothing |

Four states, not a boolean. *Gone*, *changed* and *cannot tell from here* are
different facts and the caller acts differently on each.

**Only `current` is served.** A warm entry is served when the source is
confirmed to be the file that was ingested, and never when the source cannot be
read. A source that is absent or unreadable when it is read is a read failure,
which esm-spec §8.2.1 requires to be reported: it must not be skipped or replaced
by data the consumer cannot tell from a real read, and a warm copy of bytes the
source no longer backs is exactly such data. So `missing` and `unknown` both
re-ingest, and the re-ingest either succeeds from a mirror or fails loudly with
the transport's own error.

Two consequences, both deliberate:

- **A cache warmed where the source is visible and read where it is not** (a
  filesystem mounted on a login node but not on a compute node) is a fetch error
  online. A host that must read without its sources runs **offline**
  ([offline-mode.md](/generated/spec/offline-mode/)), where rung 0 does not run and the cache
  is the source of record by declaration, not by accident.
- **A `file://` canonical with mirrors configured** whose file is `missing` or
  `unknown` retries the mirrors on every read. The mirror that supplied the
  cached bytes can return `304` when it supplied validators (§4 rule 3).

All three tracks apply this rule.

The hash is required, not optional: a size-only check waves through every
equal-length edit (a float re-encode, a corrected value, a different scenario
year). Nothing new is stored — `bytes` and `sha256_content` are already in every
manifest (§3), so this is **not** a format change and a cache written by an
implementation that predates the rung revalidates correctly.

An entry with **no manifest** has nothing to compare against, so rung 0 abstains
and the implementation's existing manifest-less-entry behaviour stands (Rust and
Python treat it as a miss; Julia serves on presence alone — which is why manual
invalidation in §4 says to delete the blob too, not just the manifest). Forcing
a re-ingest there would not be a freshness check at all — it would break §6,
since the blob is committed before its manifest is written and a racing peer
legitimately sees that state for an instant.

**Why the rung exists.** The key is `sha256(resolved_url)` (§1), so a local file
replaced **in place** keeps its key, and rules 1-4 can only ever call it a hit:
a local file carries no ETag and no `Last-Modified`, and a source with no
`temporal` is *declared* immutable by rule 2. The entry therefore outlives the
file it was made from, silently. Reported in
[EarthSciML/EarthSciAST#293](https://github.com/EarthSciML/EarthSciAST/issues/293):
a 2.8 GB snapshot corpus was replaced at the same paths, every already-read URL
kept returning the old corpus, and a test suite stayed green against a corpus
that no longer existed — including after the data path was pointed at a
directory that does not exist. The failure is directional: an *unresolvable*
source is a hard error, a *stale* one was green.

**Cost.** One read of the source — and a warm hit previously read **zero** bytes,
so this is not free and must not be described as bounded by what the caller was
going to read anyway. It is also not once per file: on the record-selective read
paths a fetch happens per *tick* (Python's `Provider._file_for` skips the
decoded-file buffer whenever a `select` is passed; the Julia provider keeps no
such buffer at all), so a naive implementation re-hashes the whole corpus for
every tick of a run. Measured, hot page cache: ~1.3 s per 512 MiB, against
~0.2 ms for the same warm hit with the rung off.

An implementation **SHOULD** therefore memoise the digest against the
`(length, mtime)` the source had when it was computed, and reuse it while both
are unchanged — the bargain `make`, `ninja` and `rsync` strike. All three tracks
do, on the cache object, so the memo dies with the process: a fresh run always
pays one real read per file and what is removed is the *repeat* read within a
run.

A memoised digest **MUST NOT** be reused while it is "racy" (git's rule for its
index): record the wall-clock time just before hashing, and treat the entry as
untrusted while `mtime >= hashed_at - 2 s`. The next check then hashes again,
and a check that finds the mtime safely in the past is trusted on later reads. A
filesystem records mtime only to its granularity (1 s on Lustre, ext3, HFS+ and
many NFS servers, 2 s on FAT), so without this rule a same-length replacement in
the same tick as an earlier read keeps the same `(length, mtime)` and is served
stale. Two seconds with an inclusive comparison covers FAT's two-second buckets.

The remaining trade is that a replacement preserving both length and an mtime
already older than the margin, in process, after the file was already read once,
is missed until the cache object is dropped.

`EARTHSCI_REVALIDATE_FILE=0` (`0`/`false`/`no`/`off`) turns the rung off
entirely for a corpus known to be immutable; any other value, including an
unparseable one, leaves it **on**.

Every track honours `EARTHSCI_REVALIDATE_FILE` identically, and each also takes
a programmatic override that wins over it:

| track | programmatic opt-out |
|---|---|
| Rust | `Cache::builder().revalidate_file_sources(false)` |
| Python | `Cache(..., revalidate_file=False)` |
| Julia | `Cache(store; revalidate_file = false)` |

**Rung 0 runs under the lock too.** §6 requires N racing fetchers of one URL to
produce exactly **one** download, and a replaced source is a race like any other:
every racer fails rung 0 at the same instant, and if the lock path then trusts
"present, and we already decided to revalidate", all N re-ingest. The re-check
after the lock is acquired is what collapses that back to one — measured on 4
processes over a replaced 8 MiB source: 4 re-ingests without it, 1 with.

> **Track status.** Implemented in **all three tracks** (Rust, Python, Julia),
> which is the point: one track refusing a stale `file://` corpus while another
> serves it would be worse than either behaviour on its own.

---

## 5. `$EARTHSCIDATADIR` resolution

```
dir = env EARTHSCIDATADIR
      || default( /scratch.local/$USER/earthsci-cache )
```

- The environment variable **always wins**; the default is only the fallback.
- The default lives on `/scratch.local`, **never `/u`** — the home inode quota
  cannot absorb many small NetCDF slices (Risk R6). This is a hard rule.
- The provider also expands `${EARTHSCIDATADIR}` inside `file://` mirror
  templates (the `nei2016` pattern) so a pre-populated local mirror is found.

---

## 6. Concurrency — locking + atomic rename

Multiple polecats/processes share one `/scratch.local` cache, so a fetch is:

1. Compute `key`; if `blobs/<key[:2]>/<key>` is present **and** valid → return it
   (a hit takes **no lock**).
2. Otherwise acquire the per-blob advisory lock (`flock` on `locks/<key>.lock`;
   Julia `mkpidlock`, Rust `fs2`, Python `fcntl`/`filelock`), **re-check**
   (another process may have just filled it), download to `tmp/<uuid>.part`,
   verify, **atomically rename** into `blobs/`, then write `meta/<key>.json`.
   Before replacing a blob with different bytes, clear the old validator
   provenance so an interrupted write cannot reuse those validators.

During a Rust refresh with duplicate blob slots, the store keeps a rollback
directory (`blobs/<key[:2]>/.rollback-<key>`) until it publishes the
replacement, finishes removing duplicates, **and** writes the new manifest. The
prior blob is hard-linked into the directory, or moved there when the
filesystem refuses the link, so no copy of its contents is made. If the writer
exits mid-refresh, the next Rust process to take the key lock restores the
prior blob slots unless the manifest already changed. A Rust reader that finds
the rollback directory checks the manifest under a shared, read-only lock.
If the manifest changed, the reader can use the committed entry and leave
journal cleanup to the next writer. Otherwise, the reader takes the exclusive
lock to recover the entry before reading.

The atomic rename is the real guarantee — a reader never sees a partial file
even without taking the lock. The advisory lock merely prevents redundant
concurrent downloads. A Julia process and a Python process racing the same URL
is therefore safe and results in exactly one download.

---

## 7. What this format deliberately does **not** hold

- No regridded / reprojected arrays — the cache stores **native** source bytes
  only; regrid is ESD/C4's job.
- No variable-name remap or unit conversion — readers return raw `file_variable`
  arrays (see [conformance.md](/generated/spec/conformance/#decode)); remap stays in ESS.
- No credentials — only the `auth_realm` name.
- No solver state — EarthSciIO provides data, not a solve.
