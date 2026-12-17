"""The cache fetcher — URL download + content-addressed reuse (the core of (a)).

This is the entry point behind the ESS opener/fetcher seam. A caller hands a
**resolved** URL (optionally with mirror candidates) and gets back a
:class:`CacheEntry` whose ``path`` is a local blob — fetched once and reused,
byte-for-byte, across processes *and* languages (the Julia/Rust tracks read the
same blobs from the same ``$EARTHSCIDATADIR``).

The fetch algorithm is ``spec/cache-format.md`` §6:

1. compute ``key = sha256(resolved_url)``; if the blob is present **and** valid,
   return it — **no lock** (the atomic rename guarantees a reader never sees a
   partial file).
2. otherwise take the per-blob advisory lock, **re-check** (another process may
   have just filled it), download to ``tmp/<uuid>.part``, verify, atomically
   rename into ``blobs/``, then write the manifest.

Step 1's "valid" has one rung the pure ladder cannot supply: a ``file://`` entry
is rechecked against the file it was ingested from
(:class:`~earthsciio.validate.SourceRevalidator`, ``spec/cache-format.md``
§4.1), so a local file replaced in place is re-ingested instead of served
forever from its warm entry (EarthSciML/EarthSciAST#293). The rung distinguishes
a *replaced* source from a *missing* one from a source this host simply cannot
read, and only the first two send the entry back for a re-ingest.

**Offline mode** (``spec/offline-mode.md``) short-circuits everything: no
transport is ever constructed, the store is consulted directly, and a missing
blob raises :class:`~earthsciio.errors.CacheMiss`. Rung 0 does not run there
either — offline trades freshness for hermeticity by design
(``spec/offline-mode.md`` §3), and there is no transport left to re-ingest with.

**Mirror failover** behind the ESS ``open_with_fallback`` seam: pass
``mirrors=[...]`` and the canonical URL is tried first, then each mirror in
order. The canonical URL determines the cache key and the manifest's ``url``
field. A fingerprint of the serving URL scopes stored validators.
"""

from __future__ import annotations

import os
import pathlib
from collections.abc import Sequence
from dataclasses import dataclass, replace

from . import validate
from .auth import coerce_auth
from .cachekey import cache_key, sha256_file, validator_url_key
from .config import resolve_offline, resolve_revalidate_file
from .errors import CacheMiss, FetchError, IntegrityError, TransportError
from .manifest import AbsentMarker, Manifest, utc_now_rfc3339
from .registry import store_registry, transport_registry
from .transport import NOT_MODIFIED, ext_from_url, file_url_to_path, scheme_of

#: :attr:`CacheEntry.status` values.
HIT = "hit"
DOWNLOADED = "downloaded"
NOT_MODIFIED_STATUS = "not_modified"


class _StaleValidators(Exception):
    """INTERNAL: a conditional GET answered 304 but the blob it validates is gone.

    Raised by ``Cache._commit`` and handled inside ``Cache._download``; never
    escapes the cache. Signals "retry this candidate without validators".
    """


@dataclass
class CacheEntry:
    """The result of a fetch: where the blob is + how it got there.

    ``status`` is ``"hit"`` (served from cache, no network), ``"downloaded"`` (a
    fresh GET), or ``"not_modified"`` (a conditional GET returned 304 and the
    cached blob was reused). ``manifest`` may be ``None`` only for an offline hit
    against a blob whose sidecar manifest is absent.
    """

    key: str
    path: pathlib.Path
    manifest: Manifest | None
    status: str


class Cache:
    """A content-addressed fetch cache over a pluggable :class:`Store`.

    Parameters
    ----------
    store:
        An explicit store instance. When omitted, the ``store_name`` backend is
        built through the ``store`` registry (default ``local``) rooted at
        ``root`` (else ``$EARTHSCIDATADIR`` / the ``/scratch.local`` default).
    offline:
        ``True``/``False`` forces offline/online; ``None`` (default) consults
        ``$EARTHSCI_OFFLINE``. The explicit argument wins over the environment.
    auth:
        An :class:`~earthsciio.auth.AuthRegistry`, a single resolver, an iterable
        of resolvers, or a ``{realm: resolver}`` dict; ``None`` means no auth.
    verify:
        Re-verify ``sha256`` + byte-length on every read (off by default, on for
        CI/conformance per ``spec/cache-format.md`` §4). This checks the **cached
        blob** against its own manifest — cache-internal consistency. It is NOT
        the ``file://`` source recheck; see ``revalidate_file``.
    revalidate_file:
        Recheck a ``file://`` entry against the file it was ingested from before
        serving it (``spec/cache-format.md`` §4.1). ``None`` (default) consults
        ``$EARTHSCI_REVALIDATE_FILE``, which leaves it **on** unless explicitly
        falsey. Turning it off restores the behaviour of
        EarthSciML/EarthSciAST#293 — a local file replaced in place is served
        from the warm entry forever, silently and greenly — so do it only for a
        corpus known to be immutable, and only to save the one extra read. The
        ``(size, mtime)`` memo on
        :class:`~earthsciio.validate.SourceRevalidator` already means that read
        is paid once per file per process, not once per call.
    """

    def __init__(
        self,
        store=None,
        *,
        root: os.PathLike | None = None,
        store_name: str = "local",
        offline: bool | None = None,
        auth=None,
        verify: bool = False,
        revalidate_file: bool | None = None,
    ) -> None:
        if store is None:
            store = store_registry.create(store_name, root=root)
        self.store = store
        self.offline = resolve_offline(offline)
        self.auth = coerce_auth(auth)
        self.verify = verify
        self.revalidate_file = resolve_revalidate_file(revalidate_file)
        # Rung 0's (size, mtime) memo, so a per-tick read loop reads each
        # unchanged source once per process rather than once per call.
        self._revalidator = validate.SourceRevalidator()

    def __getstate__(self) -> dict:
        # The rung-0 memo holds a lock and is a per-PROCESS optimisation by
        # design ("a fresh process always pays one real read per file"), so a
        # pickled cache — a `PrefetchGroup(executor="process")` member's —
        # arrives with a fresh one. Everything else (the store, the auth map,
        # the flags) is plain configuration and travels as is.
        state = self.__dict__.copy()
        state.pop("_revalidator", None)
        return state

    def __setstate__(self, state: dict) -> None:
        self.__dict__.update(state)
        self._revalidator = validate.SourceRevalidator()

    # ----------------------------------------------------------------- fetch
    def fetch(
        self,
        resolved_url: str,
        *,
        source_loader: str | None = None,
        auth_realm: str | None = None,
        temporal: validate.Temporal | None = None,
        expected_checksum: str | None = None,
        mirrors: Sequence[str] = (),
        record_absence: bool = False,
    ) -> CacheEntry:
        """Return a :class:`CacheEntry` for ``resolved_url``, fetching if needed.

        ``mirrors`` are additional candidate URLs tried in order after the
        canonical one (the ESS ``open_with_fallback`` failover). ``temporal`` /
        ``expected_checksum`` drive the validation ladder
        (:mod:`earthsciio.validate`). Raises :class:`CacheMiss` offline on a
        miss, :class:`FetchError` when every candidate fails, or
        :class:`IntegrityError` on a checksum/size mismatch.

        ``record_absence`` opts into absence markers (``spec/cache-format.md``
        §3.1), for a store-backed reader to which "not found" is an answer (a
        Zarr chunk never written): online, a definitive absence from every
        candidate is recorded; offline, a recorded absence raises the same
        definitive-absence :class:`FetchError` (``not_found`` true) instead of
        :class:`CacheMiss`.
        """
        key = cache_key(resolved_url)

        if self.offline:
            return self._read_offline(resolved_url, key, record_absence)

        # 1. Hit without a lock (atomic rename makes this safe).
        hit = self._try_hit(resolved_url, key, temporal, expected_checksum)
        if hit is not None:
            return hit

        # 2. Lock, re-check, download.
        with self.store.lock(key):
            hit = self._try_hit(resolved_url, key, temporal, expected_checksum)
            if hit is not None:
                return hit
            try:
                return self._download(
                    resolved_url,
                    key,
                    source_loader,
                    auth_realm,
                    expected_checksum,
                    list(mirrors),
                )
            except FetchError as exc:
                if record_absence and exc.not_found:
                    self._record_absent(resolved_url, key, exc)
                raise

    # ------------------------------------------------------- absence markers
    def _record_absent(self, resolved_url: str, key: str, exc: FetchError) -> None:
        put = getattr(self.store, "put_absent", None)
        if put is None:  # a store without markers records nothing (§3.1)
            return
        reasons = sorted({_absence_reason(c) for c in exc.causes})
        put(key, AbsentMarker(resolved_url, utc_now_rfc3339(), "; ".join(reasons)))

    def _recorded_absence(self, resolved_url: str, key: str) -> AbsentMarker | None:
        get = getattr(self.store, "get_absent", None)
        marker = get(key) if get is not None else None
        return marker if marker is not None and marker.url == resolved_url else None

    # --------------------------------------------------------------- offline
    def _read_offline(
        self, resolved_url: str, key: str, record_absence: bool = False
    ) -> CacheEntry:
        blob = self.store.get_blob(key)
        if blob is None:
            marker = self._recorded_absence(resolved_url, key) if record_absence else None
            if marker is not None:
                # The source said "not found" when the cache was warmed; offline
                # that recorded answer stands in for it (spec/cache-format.md §3.1).
                raise FetchError(
                    resolved_url,
                    causes=[
                        TransportError(
                            f"recorded absent at {marker.recorded_at} ({marker.reason})",
                            not_found=True,
                        )
                    ],
                )
            raise CacheMiss(resolved_url, key)
        manifest = self.store.get_meta(key)
        if self.verify and manifest is not None:
            self._verify_blob(blob, manifest, key)
        return CacheEntry(key, blob, manifest, HIT)

    # ------------------------------------------------------------- hit check
    def _try_hit(self, resolved_url, key, temporal, expected_checksum) -> CacheEntry | None:
        blob = self.store.get_blob(key)
        if blob is None:
            return None
        manifest = self.store.get_meta(key)
        if manifest is None:
            return None  # blob without manifest ⇒ treat as miss, re-fetch
        if validate.decide(manifest, temporal, expected_checksum) != validate.HIT:
            return None  # revalidate / miss ⇒ fall through to the download path
        # Rung 0 (spec/cache-format.md §4.1): the ladder above asks whether a
        # REMOTE source may have changed. A file:// source is sitting right
        # there, so ask it instead of guessing — the rungs above can only ever
        # answer "immutable" for one (no ETag, no Last-Modified, no temporal),
        # which is how a corpus replaced in place kept being served from a warm
        # entry (EarthSciML/EarthSciAST#293).
        if self.revalidate_file:
            source = local_source_path(resolved_url)
            if source is not None:
                state = self._revalidator.state(source, manifest)
                if state != validate.CURRENT:
                    # Serve the warm entry only when the source is provably
                    # the file we ingested. Otherwise re-ingest, so the
                    # transport (or a mirror) does the real read:
                    #
                    # REPLACED: a different file at the same path — re-ingesting
                    # it is the whole point of the rung.
                    #
                    # MISSING or UNKNOWN (nothing at the path, or a path that
                    # cannot be read: no permission, an unmounted filesystem):
                    # the source cannot vouch for the warm bytes, and serving
                    # them would hide a read failure behind data the consumer
                    # cannot tell from a real read (esm-spec §8.2.1).
                    return None
        if self.verify:
            self._verify_blob(blob, manifest, key)
        return CacheEntry(key, blob, manifest, HIT)

    # -------------------------------------------------------------- download
    def _download(
        self, resolved_url, key, source_loader, auth_realm, expected_checksum, mirrors
    ) -> CacheEntry:
        prior = self.store.get_meta(key)
        validators = None
        if (
            prior is not None
            and prior.validator_url_sha256 is not None
            and (not expected_checksum or prior.sha256_content.lower() == expected_checksum.lower())
            and (prior.etag or prior.last_modified)
        ):
            validators = {
                "etag": prior.etag,
                "last_modified": prior.last_modified,
                "validator_url_sha256": prior.validator_url_sha256,
            }
        # Resolve auth up front: a declared-but-unknown realm is fail-closed.
        resolver = self.auth.resolve(auth_realm)

        candidates = [resolved_url, *mirrors]
        last_err: BaseException | None = None
        # Every candidate's failure, so FetchError can distinguish a definitive
        # absence (every candidate answered 404) from an unknown outcome (any
        # transient failure among them) — see TransportError.not_found.
        errs: list[BaseException] = []
        for candidate in candidates:
            try:
                transport = transport_registry.create(scheme_of(candidate))
            except Exception as exc:  # unknown scheme / registration gap
                last_err = exc
                errs.append(exc)
                continue
            candidate_hash = validator_url_key(candidate)
            conditional = None
            if validators:
                if getattr(transport, "scopes_validators", False):
                    conditional = validators
                elif prior.validator_url_sha256 == candidate_hash:
                    conditional = {"etag": prior.etag, "last_modified": prior.last_modified}
            # Two attempts at most: the conditional GET, then — only if the store
            # turns out to hold validators without their blob — an unconditional
            # one. Without the retry that state is terminal (the server keeps
            # answering 304 and there is nothing to serve).
            attempt_conditionals = [conditional, None] if conditional else [None]
            failed = False
            for attempt in attempt_conditionals:
                staged = self.store.staging_path()
                try:
                    result = transport.fetch(candidate, os.fspath(staged), attempt, resolver)
                except TransportError as exc:
                    last_err = exc
                    errs.append(exc)
                    _safe_unlink(staged)
                    failed = True
                    break
                except Exception as exc:  # defensive: a transport bug is a failed mirror
                    last_err = exc
                    errs.append(exc)
                    _safe_unlink(staged)
                    failed = True
                    break
                try:
                    serving_hash = getattr(result, "validator_url_sha256", None) or candidate_hash
                    if result.status == NOT_MODIFIED and (
                        attempt is None or serving_hash != prior.validator_url_sha256
                    ):
                        _safe_unlink(staged)
                        raise _StaleValidators(resolved_url)
                    return self._commit(
                        resolved_url,
                        key,
                        result,
                        staged,
                        source_loader,
                        auth_realm,
                        expected_checksum,
                        serving_hash,
                        prior,
                    )
                except _StaleValidators as exc:
                    if attempt is None:  # already unconditional — genuinely broken
                        last_err = RuntimeError("304 Not Modified on an unconditional request")
                        errs.append(last_err)
                        failed = True
                        break
                    last_err = exc
                    continue  # retry this same candidate without validators
                except Exception:
                    _safe_unlink(staged)
                    raise
            if failed:
                continue

        raise FetchError(resolved_url, attempts=candidates, cause=last_err, causes=errs)

    def _commit(
        self,
        resolved_url,
        key,
        result,
        staged,
        source_loader,
        auth_realm,
        expected_checksum,
        serving_hash,
        prior,
    ) -> CacheEntry:
        if result.status == NOT_MODIFIED:
            _safe_unlink(staged)
            blob = self.store.get_blob(key)
            if blob is None or prior is None:
                # Validators survived but the blob did not — a pruned store, a
                # manual blob eviction, a partially-restored cache. The
                # conditional GET can then only ever answer 304, so this entry
                # would be permanently unfetchable. Signal the caller to retry
                # UNCONDITIONALLY rather than failing forever.
                raise _StaleValidators(resolved_url)
            if self.verify:
                self._verify_blob(blob, prior, key)
            # Refresh fetched_at (and any echoed validators); blob/hash unchanged.
            updated = replace(
                prior,
                fetched_at=utc_now_rfc3339(),
                etag=result.etag or prior.etag,
                last_modified=result.last_modified or prior.last_modified,
                source_loader=prior.source_loader if source_loader is None else source_loader,
                auth_realm=prior.auth_realm if auth_realm is None else auth_realm,
            )
            self.store.put_meta(key, updated)
            return CacheEntry(key, blob, updated, NOT_MODIFIED_STATUS)

        # Downloaded: stat, hash, optional checksum check, atomic commit, manifest.
        size = os.path.getsize(staged)
        digest = sha256_file(staged)
        if expected_checksum and digest.lower() != expected_checksum.lower():
            raise IntegrityError(
                f"checksum mismatch for {resolved_url}",
                key=key,
                expected=expected_checksum,
                actual=digest,
            )
        ext = ext_from_url(resolved_url)
        if prior and prior.validator_url_sha256 and prior.sha256_content != digest:
            # If publication is interrupted, old validators cannot vouch for new bytes.
            self.store.put_meta(key, replace(prior, validator_url_sha256=None))
        blob = self.store.put_blob(key, staged, ext)
        remove_absent = getattr(self.store, "remove_absent", None)
        if remove_absent is not None:  # a download always wins over an absence
            remove_absent(key)
        manifest = Manifest(
            url=resolved_url,  # canonical URL, never a mirror
            sha256_content=digest,
            bytes=size,
            fetched_at=utc_now_rfc3339(),
            etag=result.etag,
            last_modified=result.last_modified,
            source_loader=source_loader,
            auth_realm=auth_realm,
            validator_url_sha256=serving_hash if result.etag or result.last_modified else None,
        )
        self.store.put_meta(key, manifest)
        return CacheEntry(key, blob, manifest, DOWNLOADED)

    # ------------------------------------------------------------- integrity
    def _verify_blob(self, blob, manifest: Manifest, key: str) -> None:
        size = os.path.getsize(blob)
        if size != manifest.bytes:
            raise IntegrityError(
                f"byte-size mismatch for cached blob (key={key}): "
                f"{size} != manifest {manifest.bytes}",
                key=key,
                expected=str(manifest.bytes),
                actual=str(size),
            )
        digest = sha256_file(blob)
        if digest.lower() != (manifest.sha256_content or "").lower():
            raise IntegrityError(
                f"sha256 mismatch for cached blob (key={key})",
                key=key,
                expected=manifest.sha256_content,
                actual=digest,
            )


def local_source_path(resolved_url: str) -> str | None:
    """The local path a ``file://`` URL names, or ``None`` for any other scheme.

    It goes through the transport's own :func:`~earthsciio.transport.file_url_to_path`
    (``${EARTHSCIDATADIR}`` expansion and all) so the file the cache rechecks is
    exactly the file the transport would re-read; two spellings of that mapping
    would be a bug generator. A URL this cannot map is ``None``: no recheck, and
    the entry is served as before.

    It is the CANONICAL url, never a mirror — the same URL the manifest records
    (``spec/cache-format.md`` §3), so the entry is judged against the source it
    claims to be. The usual ``nei2016`` shape is the other way round anyway: a
    remote canonical with a ``file://${EARTHSCIDATADIR}`` mirror, which this
    declines and leaves to the ladder. When the canonical IS the ``file://`` URL
    and it is missing or unreadable, :meth:`Cache._try_hit` re-ingests, mirrors
    or not: a warm entry is served only while its source is provably current
    (``spec/cache-format.md`` §4.1).
    """
    try:
        if scheme_of(resolved_url) != "file":
            return None
        return file_url_to_path(resolved_url)
    except ValueError:
        return None


def _absence_reason(exc: BaseException) -> str:
    status = getattr(exc, "status", None)
    return f"HTTP {status}" if status is not None else "no such file"


def _safe_unlink(path) -> None:
    try:
        os.unlink(os.fspath(path))
    except FileNotFoundError:
        pass
