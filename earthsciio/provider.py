"""The cadence-aware **Provider** (component (b)) — the sanctioned impure I/O
boundary for one ESS ``DataSource`` node.

A :class:`Provider` is bound to one loader and created once per simulation. It
resolves a URL (per cadence anchor, for a time-varying source), fetches it
through the content-addressed cache (component (a), :mod:`earthsciio.cache`),
decodes it with the loader's :data:`~earthsciio.registry.format_registry` reader,
and returns RAW native-grid arrays (:class:`~earthsciio.native.NativeDataset`).
Variable-name remap / ``unit_conversion`` stay in ESS; regrid is ESD/C4's job
(Risk R3) — the Provider returns native arrays and nothing more.

It provides DATA, not a solver. The library EXPOSES the provider and its
:meth:`Provider.refresh_times`; the **user/solver** drives the discrete-cadence
update (e.g. a ``DifferentialEquations`` ``PresetTimeCallback`` /
``diffeqpy``/SciPy event that calls :meth:`Provider.refresh` at each anchor). No
solver is embedded here. The refresh is wired to fire **once per cadence
boundary** in the solver callback — NEVER per-RHS — exactly matching campfire C1
(``ess-06y``) terminal-event segmentation; downstream is C1 (the cadence
callback) + C4 (the regrid handoff), integration verified campfire-side.

CONST vs DISCRETE (the cadence contract):

* **CONST** — ``loader.temporal is None``: :meth:`materialize` reads the single
  file once; :meth:`refresh_times` is empty; :meth:`refresh` returns that same
  constant data.
* **DISCRETE** — ``loader.temporal`` set: :meth:`refresh` snaps a time to the
  loader's cadence **anchor** and returns the matching record's native arrays;
  :meth:`refresh_times` is the cadence schedule over the run window (the solver
  tstops). A multi-record file is sliced on its ``time_dim`` axis; a file-per-tick
  source resolves a new URL per file period.

``refresh(t)`` is :meth:`Provider.sample_at` followed by the buffer update
(``spec/prefetch.md`` §1): both run :meth:`Provider._sample`, which takes the
decoded file from a caller-supplied source — the provider's own buffers for
``refresh``, a fresh read for ``sample_at``, a shared two-file LRU for a
:class:`~earthsciio.prefetch.PrefetchGroup` — so the three cannot drift apart.
A named-dimension window is bound at construction with
:meth:`Provider.with_window`, and K of them decode in one pass with
:meth:`Provider.sample_windows_at` (§2).

This mirrors the peer Rust ``Provider`` (``rust/src/provider.rs``) and Julia
``Provider`` (``julia/src/provider.jl``); the decoded native arrays are equal
across all three tracks (conformance ``esio-9nb.9``).
"""

from __future__ import annotations

import dataclasses
import datetime as _dt
import inspect
import re
from collections import OrderedDict
from collections.abc import Sequence
from dataclasses import dataclass, field
from typing import Any, Callable, NamedTuple, Union

import numpy as np

from .cache import Cache, CacheEntry
from .calendar import CalendarPeriod, CalendarPeriodError
from .errors import TimeOriginInvalid, UnknownReaderOption, WindowNotCovered
from .esm import EsmTemplate
from .manifest import parse_rfc3339
from .native import NativeDataset, NativeField
from .registry import Registry, format_registry, supports_selection
from .selection import _as_dims_select, _WindowUnion

__all__ = [
    "DataLoader",
    "DataSource",
    "LoaderTemporal",
    "Provider",
    "SourceTemporal",
    "TimeLike",
    "Window",
]

#: A time a provider takes: a :class:`datetime.datetime` (an instant; naive is
#: UTC), or a number of seconds from the provider's ``time_origin`` (the Unix
#: epoch when it has none), spec/esm-sources.md §4.
TimeLike = Union[_dt.datetime, float, int]

#: A run window ``(start, end)`` — half-open ``[start, end)``.
Window = tuple[TimeLike, TimeLike]

#: A URL spec: a literal URL, a ``strftime`` template (contains ``%``), or a
#: callable ``anchor -> url`` (the most general, per-file-anchor resolver).
UrlSpec = Union[str, Callable[[_dt.datetime], str]]

_EPOCH = _dt.datetime(1970, 1, 1, tzinfo=_dt.timezone.utc)
_ZERO = _dt.timedelta(0)


# The fraction of seconds of an ISO 8601 instant, as written.
_ORIGIN_FRACTION = re.compile(r"(?<=:\d\d)\.(\d+)")


def time_origin_instant(origin: _dt.datetime | str | None) -> _dt.datetime | None:
    """A provider's ``time_origin`` as an aware UTC datetime, or ``None``.

    ``origin`` is a :class:`datetime.datetime` (naive is UTC; a subclass such
    as a pandas ``Timestamp`` may carry nanoseconds) or an ISO 8601 / RFC 3339
    string. It must be a whole second (spec/esm-sources.md §4): any nonzero
    fraction, however small, is :class:`~earthsciio.errors.TimeOriginInvalid`.
    The fraction of a string is checked as written, since parsing keeps only
    microseconds."""
    if origin is None:
        return None
    if isinstance(origin, str):
        try:
            d = parse_rfc3339(origin)
        except ValueError as exc:
            raise TimeOriginInvalid(
                f"time_origin_invalid: {origin!r} is not an ISO 8601 instant"
            ) from exc
        m = _ORIGIN_FRACTION.search(origin)
        fractional = m is not None and m.group(1).strip("0") != ""
    elif isinstance(origin, _dt.datetime):
        d = origin
        fractional = bool(getattr(origin, "nanosecond", 0))
    else:
        raise TimeOriginInvalid(
            "time_origin_invalid: a time origin is a datetime or an ISO 8601 string, "
            f"got {type(origin).__name__}"
        )
    d = d.replace(tzinfo=_dt.timezone.utc) if d.tzinfo is None else d.astimezone(_dt.timezone.utc)
    if fractional or d.microsecond:
        raise TimeOriginInvalid(
            f"time_origin_invalid: the time origin {origin!s} is not a whole second"
        )
    # A plain datetime (a pandas Timestamp is one, without its nanoseconds).
    return _dt.datetime(d.year, d.month, d.day, d.hour, d.minute, d.second, tzinfo=_dt.timezone.utc)


def _origin_units(origin: _dt.datetime | None) -> str:
    """The CF ``units`` of a time in seconds from ``origin`` (the Unix epoch
    when ``None``): ``seconds since YYYY-MM-DDTHH:MM:SSZ``, the year zero-padded
    to four digits."""
    o = origin if origin is not None else _EPOCH
    return (
        f"seconds since {o.year:04d}-{o.month:02d}-{o.day:02d}"
        f"T{o.hour:02d}:{o.minute:02d}:{o.second:02d}Z"
    )


@dataclass(frozen=True)
class SourceTemporal:
    """The temporal cadence of a DISCRETE loader (absent ⇒ CONST).

    ``frequency`` is the cadence step (e.g. 1 hour for ERA5) — it drives the
    refresh tstops and which record within a file is current. ``file_period`` is
    the span of one file (e.g. 1 day) — it drives URL resolution; a file holds
    ``file_period / frequency`` records along ``time_dim``. Anchors are aligned
    to ``start`` (the loader epoch). ``end`` (optional) is the exclusive end of
    available data and bounds :meth:`Provider.refresh_times` when no run window
    is given.

    ``records_per_sample`` is HOW MANY time records :meth:`Provider.refresh`
    returns per query time — pure I/O; the loader does not interpolate. ``None``
    or ``1`` (default) returns the single at-or-before record with ``time_dim``
    dropped (held piecewise-constant); ``2`` returns the two bracketing records
    (floor + successor) with ``time_dim`` retained at length 2 and a canonical
    2-element ``time_dim`` coordinate of Unix epoch seconds (seconds from the
    provider's ``time_origin`` when it has one), so a downstream model
    can interpolate in time. The successor is read across a file boundary when
    needed; at the last available record the bracket degenerates to ``[last, last]``
    so the downstream weight clamps. Only 1 and 2 are supported; higher-order
    temporal stencils are future work. (Distinct from a per-file record count.)
    """

    start: _dt.datetime
    frequency: _dt.timedelta | CalendarPeriod | str
    file_period: _dt.timedelta | CalendarPeriod | str
    end: _dt.datetime | None = None
    time_dim: str = "time"
    records_per_sample: int | None = None

    def __post_init__(self) -> None:
        for name in ("frequency", "file_period"):
            value = getattr(self, name)
            if isinstance(value, _dt.timedelta) and value <= _ZERO:
                raise ValueError(f"{name} must be positive, got {value!r}")
            try:
                period = CalendarPeriod.of(value)
            except CalendarPeriodError as exc:
                raise ValueError(f"{name}: {exc}") from exc
            object.__setattr__(self, f"_{name}", period)
        if self.records_per_sample not in (None, 1, 2):
            raise ValueError(f"records_per_sample must be 1 or 2, got {self.records_per_sample!r}")

    # -- calendar anchors (spec/esm-sources.md §2.3) ------------------------- #

    def record_anchor(self, t: _dt.datetime) -> _dt.datetime:
        """The frequency anchor at or before ``t``."""
        f = self._frequency
        return f.anchor(self.start, f.floor(self.start, t))

    def next_record_anchor(self, t: _dt.datetime) -> _dt.datetime:
        """The frequency anchor after the one at or before ``t``."""
        f = self._frequency
        return f.anchor(self.start, f.floor(self.start, t) + 1)

    def first_record_anchor_from(self, t: _dt.datetime) -> _dt.datetime:
        """The first frequency anchor at or after ``t``."""
        f = self._frequency
        return f.anchor(self.start, f.ceil(self.start, t))

    def file_anchor(self, t: _dt.datetime) -> _dt.datetime:
        """The file-period anchor at or before ``t`` (the URL is expanded here)."""
        p = self._file_period
        return p.anchor(self.start, p.floor(self.start, t))

    def next_file_anchor(self, t: _dt.datetime) -> _dt.datetime:
        """The file-period anchor after the one at or before ``t``."""
        p = self._file_period
        return p.anchor(self.start, p.floor(self.start, t) + 1)

    def _record_anchors(
        self, lower: _dt.datetime, upper: _dt.datetime, closed: bool = False
    ) -> list[_dt.datetime]:
        """The frequency anchors in ``[lower, upper)``: one ``ceil``, then each
        anchor by its index (no floor per step). With ``closed``, also the
        record at ``upper`` itself when there is one (:meth:`_closing_record`,
        spec/esm-sources.md §2.3)."""
        f = self._frequency
        k = f.ceil(self.start, lower)
        out: list[_dt.datetime] = []
        anchor = f.anchor(self.start, k)
        while anchor < upper:
            out.append(anchor)
            k += 1
            anchor = f.anchor(self.start, k)
        if closed and (closing := self._closing_record(upper)) is not None:
            out.append(closing)
        return out

    def _file_anchors(self, lower: _dt.datetime, upper: _dt.datetime) -> list[_dt.datetime]:
        """The file-period anchors from the one at or before ``lower`` while
        ``< upper``: one ``floor``, then each anchor by its index."""
        p = self._file_period
        k = p.floor(self.start, lower)
        out: list[_dt.datetime] = []
        anchor = p.anchor(self.start, k)
        while anchor < upper:
            out.append(anchor)
            k += 1
            anchor = p.anchor(self.start, k)
        return out

    def _check_window(self, window: Window) -> Window:
        """Refuse a run window some stretch of which no record serves
        (spec/esm-sources.md §2.6), with :class:`WindowNotCovered`.

        The records serving ``[a, b)`` are the one in effect at ``a``, every one
        whose anchor is inside the window, and, for a two-record bracket, the
        successor of the last of them. They cover it unless ``a`` precedes
        ``start`` (no record is in effect there yet) or ``b`` is past ``end``
        (the last record ends at ``end``). An empty or reversed window is
        refused too: no record serves it.

        Returns the window with its bounds made comparable with ``start``: a
        naive bound is UTC (as everywhere in this module), and is made aware
        when ``start`` is, or ``start`` naive makes an aware bound naive UTC."""
        a, b = (_like(window[0], self.start), _like(window[1], self.start))
        if b <= a:
            raise WindowNotCovered(
                f"esm_window_uncovered: the run window [{a.isoformat()}, {b.isoformat()}) "
                "is empty: its end must be after its start"
            )
        if a < self.start:
            raise WindowNotCovered(
                f"esm_window_uncovered: the run window [{a.isoformat()}, {b.isoformat()}) "
                f"starts before the source's first record, at {self.start.isoformat()}"
            )
        if self.end is not None and b > self.end:
            raise WindowNotCovered(
                f"esm_window_uncovered: the run window [{a.isoformat()}, {b.isoformat()}) "
                f"runs past the end of the source's data, at {self.end.isoformat()}"
            )
        return a, b

    def _window_records(self, lower: _dt.datetime, upper: _dt.datetime) -> list[_dt.datetime]:
        """The anchors of the records serving the run window from ``lower`` to
        ``upper`` (spec/esm-sources.md §2.6): the one in effect at ``lower``,
        each one after it while ``< upper``, then :meth:`_end_records`."""
        f = self._frequency
        k = f.floor(self.start, lower)
        out = [f.anchor(self.start, k)]
        while (anchor := f.anchor(self.start, k + 1)) < upper:
            out.append(anchor)
            k += 1
        return out + self._end_records(upper)

    def _end_records(self, upper: _dt.datetime) -> list[_dt.datetime]:
        """The records a run window ending at ``upper`` needs at or after
        ``upper`` (spec/esm-sources.md §2.6, items 3 and 4): the record at
        ``upper`` itself when there is one (:meth:`_closing_record`, the
        refresh at the window end that ``refresh_times_closed`` adds), then,
        for a two-record bracket, the successor of the last record, unless it
        is at or past ``end``."""
        closing = self._closing_record(upper)
        out = [] if closing is None else [closing]
        if self.records_per_sample == 2:
            after = upper if closing is None else self.next_record_anchor(closing)
            nxt = self._bracket_successor(after)
            if nxt is not None:
                out.append(nxt)
        return out

    def _closing_record(self, upper: _dt.datetime) -> _dt.datetime | None:
        """``upper`` when a record is anchored there — it is a cadence anchor
        before ``end`` — else ``None``: the refresh a closed window ``[lower,
        upper]`` adds (spec/esm-sources.md §2.3)."""
        return upper if self._bracket_successor(upper) == upper else None

    def _bracket_successor(self, upper: _dt.datetime) -> _dt.datetime | None:
        """The first record anchor at or after ``upper``, unless it is at or
        past ``end`` (no record is there): the record a two-record bracket
        needs past a window ending at ``upper`` (spec/esm-sources.md §2.6)."""
        nxt = self.first_record_anchor_from(upper)
        return nxt if self.end is None or nxt < self.end else None

    def record_in_file(self, anchor: _dt.datetime, file_anchor: _dt.datetime) -> int:
        """The 0-based record of frequency anchor ``anchor`` in the file that
        starts at ``file_anchor``: the frequency steps between them."""
        f = self._frequency
        return f.floor(self.start, anchor) - f.ceil(self.start, file_anchor)


@dataclass
class DataSource:
    """The I/O-relevant projection of an ESS ``DataSource`` the Provider needs.

    The full ESM contract (units, variable remap, grid family) lives upstream in
    ESS; this is only what resolves bytes and decodes them.

    Parameters
    ----------
    name:
        Loader name — provenance, recorded in the cache manifest.
    format:
        Format-registry key selecting the reader (e.g. ``"netcdf"``, ``"csv"``).
    url:
        A literal URL (CONST), a ``strftime`` template resolved at each file
        anchor (e.g. ``".../era5/%Y/%m/%Y%m%d.nc"``), or a callable
        ``anchor -> url``.
    variables:
        On-disk ``file_variable`` names to read; empty ⇒ all data variables
        (coordinates are always kept).
    temporal:
        The cadence (``None`` ⇒ CONST/static).
    mirrors:
        Failover URL candidates sharing the same cache identity.
    auth_realm:
        Auth realm to fetch under (resolved by the cache's auth registry).
    reader_kwargs:
        Extra keywords forwarded to the reader's ``read_native`` (e.g. the CSV
        reader's ``numeric_columns``).
    """

    name: str
    format: str
    url: UrlSpec
    variables: Sequence[str] = ()
    temporal: SourceTemporal | None = None
    mirrors: Sequence[str] = ()
    auth_realm: str | None = None
    reader_kwargs: dict[str, object] = field(default_factory=dict)

    def __post_init__(self) -> None:
        self._check_esm_mirrors()

    def _check_esm_mirrors(self) -> None:
        # An esm template's mirrors are esm templates too (spec/esm-sources.md
        # §1.5): refuse an unbound name in one now, as the primary is, rather
        # than at the first fetch.
        if isinstance(self.url, EsmTemplate):
            self.url.check_mirrors(self.mirrors)

    @property
    def is_const(self) -> bool:
        """True if the loader is time-invariant (no :class:`SourceTemporal`)."""
        return self.temporal is None

    def resolve_url(self, anchor: _dt.datetime) -> str:
        """Resolve the file URL for a cadence/file anchor."""
        u = self.url
        if callable(u):
            return u(anchor)
        if "%" in u:
            return anchor.strftime(u)
        return u

    def resolve_mirrors(self, anchor: _dt.datetime) -> list[str]:
        """The mirror URLs for a file anchor: expanded at ``anchor`` when the
        loader's ``url`` is an :class:`~earthsciio.esm.EsmTemplate`
        (spec/esm-sources.md §1.5), else the literal ``mirrors``."""
        if isinstance(self.url, EsmTemplate):
            return self.url.expand_mirrors(self.mirrors, anchor)
        return list(self.mirrors)


class _FileRef(NamedTuple):
    """A file to fetch: its primary URL and the mirrors resolved at the SAME
    anchor. Carried from :meth:`Provider._resolve` to the fetch, so the fetch
    never looks mirrors up by URL (one URL can cover many anchors)."""

    url: str
    mirrors: tuple[str, ...]


#: Decode-entry-point arguments that are NOT reader options: the blob/store
#: handle and the variable list, which every caller supplies from the loader.
_NOT_AN_OPTION = frozenset({"self", "handle", "cache", "base_url", "variables"})


def reader_option_names(reader: Any) -> set[str]:
    """The decode-option names ``reader`` recognises (``spec/registries.md`` §2.1).

    A Python reader **declares** its options as the keyword parameters of its
    decode entry point — ``read_store`` for a store-backed reader, else
    ``read_native`` — so that signature is the single source of truth and an
    option list cannot drift from the code that consumes it. (This is where the
    Python idiom parts company with Rust's ``Reader::configured``, which needs an
    explicit per-reader list because a trait method has no introspectable kwargs;
    the accepted SET is the same either way, which is what conformance compares.)

    The ``**_`` catch-all every reader carries is deliberately NOT read as
    "accepts anything": swallowing an unknown key is precisely the failure mode
    §2.1 forbids. A reader whose signature cannot be introspected at all (a C
    extension, a ``functools.partial``) reports every declared option as
    accepted rather than inventing a rejection it cannot justify.
    """
    fn = getattr(
        reader,
        "read_store" if getattr(reader, "store_backed", False) else "read_native",
        None,
    )
    if fn is None:
        return set()
    try:
        params = inspect.signature(fn).parameters
    except (TypeError, ValueError):  # unintrospectable — cannot police it
        return set()
    return {
        name
        for name, p in params.items()
        if p.kind in (p.POSITIONAL_OR_KEYWORD, p.KEYWORD_ONLY) and name not in _NOT_AN_OPTION
    }


def check_reader_options(reader: Any, loader: DataSource) -> None:
    """Reject a ``reader_kwargs`` key the bound ``reader`` does not recognise.

    Called once, when the :class:`Provider` is built, so a mis-typed decode
    option fails there rather than quietly selecting nothing (the Rust binding
    performs the same check in ``Reader::configured``; ``spec/registries.md``
    §2.1 requires it of every binding).
    """
    options = loader.reader_kwargs or {}
    if not options:
        return
    accepted = reader_option_names(reader)
    unknown = [k for k in options if k not in accepted]
    if unknown:
        raise UnknownReaderOption(loader.format, unknown, accepted)
    # A DISCRETE loader makes the record axis the PROVIDER's: it resolves each
    # cadence anchor to that file's own record (`_record_index`) and slices — or
    # brackets — there. A `records` baked into `reader_kwargs` narrows the very
    # same axis BEHIND that resolution, so the anchor is then located inside an
    # already-narrowed axis: with a one-record `records` the file's time
    # coordinate has a single value, every anchor resolves to record 0, and
    # `records_per_sample = 2` degenerates to `[r, r]` — a constant field where
    # the model expected to interpolate. No error anywhere, so it is refused
    # here (`spec/registries.md` §2.1, the rule that makes an unrecognised
    # option an error rather than an ignored key). `records = None` stays legal:
    # it asks only for the whole record axis, which is what this track reads.
    if loader.temporal is not None and options.get("records") is not None:
        raise ValueError(
            "reader option `records` may not be baked into a provider that owns "
            f"a record axis (time_dim={loader.temporal.time_dim!r}): the Provider "
            "resolves each cadence anchor to a file-local record, so a "
            "caller-supplied `records` would narrow the axis the anchor is "
            "located inside and every anchor would read the same record. Drop it "
            "— or pass `records=None` to state the whole record axis explicitly"
        )


class Provider:
    """A loader-bound provider of native-grid arrays, refreshed at the loader's
    cadence. See the module docstring for the CONST/DISCRETE contract.

    Parameters
    ----------
    loader:
        The :class:`DataSource` this provider serves.
    cache:
        The content-addressed :class:`~earthsciio.cache.Cache` (component (a)).
    window:
        Optional run window ``(start, end)`` bounding :meth:`refresh_times` /
        :meth:`prefetch` and priming :meth:`materialize` for a DISCRETE loader.
        It is served by the record in effect at its start, every record inside
        it and, for a two-record bracket, the record after it; a window that
        starts before the source's first record or runs past its ``end`` is
        refused with :class:`~earthsciio.errors.WindowNotCovered`
        (spec/esm-sources.md §2.6).
    formats:
        The format registry to resolve the reader from (defaults to the global
        :data:`~earthsciio.registry.format_registry`) — the seam that lets a new
        format plug in with no Provider change.
    time_origin:
        Optional instant (a datetime, naive is UTC, or an ISO 8601 string; a
        whole second) that the provider counts time from (spec/esm-sources.md
        §4) — an esm model's time origin. With one, every time the provider
        takes may be a number of seconds from it (a datetime is still read as
        an instant), and every time it returns is one: :meth:`refresh_times`,
        :meth:`window_records`, a prefetch group's boundaries and anchors, and
        a two-record bracket's time coordinate (``units`` ``seconds since
        <origin>``). Without one, a number is Unix seconds and the times it
        returns are datetimes, as before.

    Raises :class:`~earthsciio.errors.BackendNotRegistered` if no reader is
    registered for ``loader.format``.
    """

    def __init__(
        self,
        loader: DataSource,
        cache: Cache,
        window: Window | None = None,
        *,
        formats: Registry | None = None,
        time_origin: _dt.datetime | str | None = None,
    ) -> None:
        self._set_time_origin(time_origin_instant(time_origin))
        self.loader = loader
        # A window some stretch of which no record serves is refused here, not
        # mid-run (spec/esm-sources.md §2.6).
        if window is not None and loader.temporal is not None:
            window = loader.temporal._check_window(self._window_instants(window))
        self.cache = cache
        self.window = window
        registry = formats if formats is not None else format_registry
        # Resolve (and construct) the reader by name now, so an unknown format
        # fails at construction, not mid-solve.
        self._reader = registry.create(loader.format)
        # ... and resolve the loader's DECLARED decode options against it, for
        # the same reason: an unrecognised reader_kwarg is an error here, never
        # a key the decode silently ignores (spec/registries.md §2.1).
        check_reader_options(self._reader, loader)
        # The loader may have been changed since it was built.
        loader._check_esm_mirrors()
        self._init_buffers()

    def _init_buffers(self) -> None:
        """Empty the per-instance decode state.

        The ONLY mutable state a Provider has: :meth:`sample_at` reads none of
        it, :meth:`refresh` and :meth:`materialize` own it, and a copy made by
        :meth:`with_window` or by pickling starts with its own, empty."""
        # Current state — a file-read cache so stepping within one file decodes
        # it once, and the buffer the solver reads between cadence boundaries.
        self._current: NativeDataset | None = None
        self._current_anchor: _dt.datetime | None = None
        self._current_file_anchor: _dt.datetime | None = None
        self._current_file: NativeDataset | None = None
        # Tiny LRU of decoded files keyed by file anchor — bracket mode may need
        # two adjacent files open at a file-period seam (the "after" record of the
        # last record in a file lives in the next file). Cap 2.
        self._files: OrderedDict[_dt.datetime, NativeDataset] = OrderedDict()

    def __getstate__(self) -> dict[str, Any]:
        # A pickled provider (a `PrefetchGroup(executor="process")` member)
        # travels WITHOUT its decoded buffers: they are a per-process cache that
        # is rebuilt on first use, not state, and shipping them would copy whole
        # decoded files to every worker for nothing.
        state = self.__dict__.copy()
        for k in ("_current", "_current_anchor", "_current_file_anchor", "_current_file", "_files"):
            state.pop(k, None)
        return state

    def __setstate__(self, state: dict[str, Any]) -> None:
        self.__dict__.update(state)
        self._init_buffers()

    # -- introspection ------------------------------------------------------ #

    @property
    def is_const(self) -> bool:
        """True if the bound loader is time-invariant (CONST)."""
        return self.loader.temporal is None

    @property
    def coords(self) -> dict[str, NativeField]:
        """Native coordinates of the current buffer (lat/lon/…); empty until the
        first :meth:`materialize`/:meth:`refresh`."""
        return self._current.coords if self._current is not None else {}

    # -- materialize / refresh --------------------------------------------- #

    def materialize(self, select: Any | None = None) -> NativeDataset:
        """Materialize the loader's native arrays into the buffer and return them.

        CONST: reads the single file once. DISCRETE: primes the buffer at the
        first cadence anchor of the window (≡ ``refresh(window.start)``), so a
        caller can read an initial state before stepping.

        ``select`` is an optional PER-CALL projection pushdown (in EarthSciIO's
        native select shape, e.g. ``{"axes": [...]}`` with 0-based indices). When
        supplied it OVERRIDES any baked ``reader_kwargs["select"]`` for this call
        only, letting a caller (EarthSciAST) push a projection down at sample time
        without rebuilding the provider. Any reader that answers
        :attr:`supports_selection` can honour it — ``zarr`` by fetching only the
        intersecting chunk objects, ``netcdf`` by materialising only the requested
        hyperslab of the blob it already fetched; passing ``select`` to a reader
        that cannot is a :class:`ValueError`. A per-call ``select`` is a projection
        **peek** — it does NOT disturb the cadence buffer / file cache the solver
        reads.
        """
        if self.loader.temporal is None:
            ds = self._read_file(self._resolve(_EPOCH), select=select)
            if select is None:
                self._current = ds
            return ds
        return self.refresh(self._lower_bound(), select=select)

    def refresh(self, t: TimeLike, select: Any | None = None) -> NativeDataset:
        """Refresh the buffer to the cadence anchor for time ``t`` and return it.

        Snaps ``t`` down to the loader's cadence anchor, re-reads the covering
        file only when the **file** anchor changed (stepping within one file
        decodes it once), slices the current record on ``time_dim``, and returns
        the native arrays. ``t`` is a datetime or seconds from the
        ``time_origin`` (spec/esm-sources.md §4). For a CONST loader this returns the constant data
        (materializing once if needed). Raises :class:`ValueError` if ``t``
        precedes the loader epoch, :class:`IndexError` if the snapped record is
        absent from its file.

        ``select`` is the per-call projection pushdown override (see
        :meth:`materialize`) — a peek that reads fresh and leaves the buffer intact.

        This is :meth:`sample_at` followed by the buffer update — the same
        :meth:`_sample`, fed from the decoded-file buffer instead of a fresh read
        (``spec/prefetch.md`` §1). Decoding a file is deterministic, so the two
        return the same arrays.
        """
        temporal = self.loader.temporal
        if temporal is None:
            if select is None and self._current is not None:
                return self._current
            return self.materialize(select=select)
        if select is not None:
            # A per-call `select` override reads fresh and does NOT disturb the
            # cadence buffer / file cache (a projection peek for this call only).
            return self._sample(t, self._fresh_files(select))

        anchor = self._anchor(t)
        # rps 1 steps through one file at a time; rps 2 may need two adjacent
        # files open at a file-period seam, hence the 2-entry LRU.
        files = self._file_for if temporal.records_per_sample == 2 else self._buffered_file
        sliced = self._sample(t, files)
        self._current = sliced
        self._current_anchor = anchor
        return sliced

    def sample_at(self, t: TimeLike) -> NativeDataset:
        """The dataset :meth:`refresh` would return for ``t`` — data variables
        AND coordinates — computed without touching any provider buffer
        (``spec/prefetch.md`` §1).

        Same snap-down to the cadence anchor, same file-local record, same
        ``records_per_sample = 2`` bracket and end-of-data clamp, and the same
        errors ``refresh(t)`` raises (a ``CacheMiss`` offline included). It reads
        and writes no current record, no current anchor and no decoded-file LRU,
        so it is safe to call from several threads at once on one provider — the
        reader and cache it shares are stateless or locked (NetCDF decodes take
        one process-wide lock, :data:`earthsciio.readers._NETCDF_LOCK`). It
        depends on ``t`` only through the anchor ``t`` snaps to. A CONST
        provider's ``sample_at(t)`` is its :meth:`materialize` result.

        Every call decodes its file afresh: the buffer that amortises one decode
        over every tick of a file is exactly the state this method may not
        touch. A :class:`~earthsciio.prefetch.PrefetchGroup` brings its own
        shared buffer instead.
        """
        return self._sample(t, self._fresh_files())

    # -- named-dimension windows (spec/prefetch.md §2) ---------------------- #

    def with_window(self, w: Any) -> Provider:
        """A NEW provider with the window ``w`` baked in as its ``select``.

        ``w`` is a :class:`~earthsciio.selection.DimWindow` or the wire dict
        ``{"dims": {...}}``. The new provider shares this one's cache and reader
        INSTANCE (and its loader, run window and decode options); this one is
        unchanged. Raised at once, before any I/O (``spec/prefetch.md`` §2.3):

        * this provider already bakes a ``select`` — two windows do not compose;
        * the reader does not answer ``supports_selection``;
        * ``w`` names the loader's ``time_dim`` — records are the Provider's.

        A window is bound at construction, never per call: a baked window keeps
        the decoded-file buffer, so each windowed file decodes once rather than
        once per tick, while a per-call ``select`` stays a peek that reads fresh.
        """
        select = self._window_select(w)
        clone = type(self).__new__(type(self))
        clone.loader = dataclasses.replace(
            self.loader,
            reader_kwargs={**(self.loader.reader_kwargs or {}), "select": select},
        )
        clone.cache = self.cache
        clone.window = self.window
        clone._set_time_origin(self.time_origin)
        clone._reader = self._reader
        check_reader_options(clone._reader, clone.loader)
        clone._init_buffers()
        return clone

    def sample_windows_at(self, t: TimeLike, windows: Sequence[Any]) -> list[NativeDataset]:
        """K windows of :meth:`sample_at` ``(t)``, from ONE fetch and decode.

        Dataset ``i`` is identical — bitwise, coordinates included — to
        ``with_window(windows[i]).sample_at(t)`` (``spec/prefetch.md`` §2.4). The
        bounding union is decoded once — per dimension the sorted distinct union
        of the windows' indices, or ``"all"`` when some window leaves the
        dimension unnamed or names it ``"all"`` — and each window is then sliced
        back out of it by name, in its own order with its own repetitions. Every
        window is checked against :meth:`with_window`'s preconditions first; an
        empty list returns ``[]`` without fetching anything. Like
        :meth:`sample_at` it touches no provider buffer.

        For chunk layouts a window cannot shrink (one global level per chunk),
        one rank per node decodes its neighbours' windows in a single pass and
        scatters them.
        """
        windows = list(windows)
        if not windows:
            return []
        for w in windows:
            self._window_select(w)
        union = _WindowUnion(windows)
        return self._sample_windows(t, union, self._fresh_files(union.select))

    # -- projection-pushdown capability ------------------------------------ #

    @property
    def supports_selection(self) -> bool:
        """True when the bound reader can honour an orthogonal ``select``
        **without materialising the whole array**. A caller uses this to decide
        whether to push a projection down (``materialize(..., select=…)``) or to
        read whole and slice on its own side.

        It says nothing about what is FETCHED — pair it with
        :attr:`store_backed` for that: ``zarr`` (store-backed) fetches only the
        intersecting chunk objects, so a selection shrinks the download too;
        ``netcdf`` (whole-file) fetches the same blob under the same cache key
        and only materialises the requested hyperslab."""
        return supports_selection(self._reader)

    @property
    def store_backed(self) -> bool:
        """True when the bound reader reads a directory-like STORE (a Zarr v2
        store, each object its own fetch) rather than one blob. Read with
        :attr:`supports_selection` it tells a caller whether a pushed-down
        ``select`` shrinks the DOWNLOAD or only the decode."""
        return bool(getattr(self._reader, "store_backed", False))

    def array_shape(self, var: str) -> tuple[int, ...] | None:
        """The full native (dims-order) shape of on-disk array ``var``, for a
        honour/refuse pushdown decision, or ``None``.

        For a store-backed zarr provider this reads ONLY the array's ``.zarray``
        metadata (never a chunk); ``None`` for a whole-file reader (whose shape is
        not knowable without reading the blob). Mirrors the Julia/Rust
        ``array_shape``."""
        reader = self._reader
        if not getattr(reader, "store_backed", False):
            return None
        shape_fn = getattr(reader, "array_shape", None)
        if shape_fn is None:
            return None
        anchor = _EPOCH if self.loader.temporal is None else self.loader.temporal.start
        return shape_fn(self.cache, self.loader.resolve_url(anchor), var)

    def refresh_times_closed(self) -> list[Any]:
        """:meth:`refresh_times` over the CLOSED window ``[lower, upper]``: the
        same anchors plus the one at the window end itself, when the window
        end is a cadence anchor before ``temporal.end`` (spec/esm-sources.md
        §2.3). The tstops of a solver that integrates over ``[t0, tf]`` and
        must refresh at ``tf`` when ``tf`` lands on a record. With no window
        (``upper`` is ``temporal.end``, where no record is) it equals
        :meth:`refresh_times`.
        """
        return self._refresh_times(closed=True)

    def refresh_times(self) -> list[Any]:
        """The cadence anchors at which the data changes and the solver must
        :meth:`refresh` — the solver tstops.

        Empty for a CONST loader, or for an unbounded DISCRETE loader with no run
        window and no ``temporal.end``. Otherwise the aligned anchors in
        ``[lower, upper)`` where ``lower`` is the window start (else the loader
        epoch) and ``upper`` is the window end (else ``temporal.end``) — none
        for a window inside one record's interval, which that record serves
        (:meth:`window_records`). Each is a timezone-aware
        :class:`datetime.datetime`, or, for a provider with a ``time_origin``,
        the seconds from it (a ``float``, spec/esm-sources.md §4). A refresh at
        exactly the window end is not among them;
        :meth:`refresh_times_closed` includes it.
        """
        return self._refresh_times(closed=False)

    def _refresh_times(self, closed: bool) -> list[Any]:
        temporal = self.loader.temporal
        if temporal is None:
            return []
        upper = self.window[1] if self.window is not None else temporal.end
        if upper is None:
            return []  # unbounded — no enumerable schedule
        lower = self._lower_bound()
        # First aligned anchor >= lower, then each next one (spec §2.3).
        return [self._out(a) for a in temporal._record_anchors(lower, upper, closed)]

    def window_records(self) -> list[Any]:
        """The anchors of the records that serve the run window, in order
        (spec/esm-sources.md §2.6): the record in effect at the window start,
        every record whose anchor is inside the window, the record at the
        window end itself when there is one (the refresh
        :meth:`refresh_times_closed` adds) and, with ``records_per_sample =
        2``, the record after the last of these that its bracket reads (unless
        that is at or past ``temporal.end``).

        Unlike :meth:`refresh_times` it is never empty for a bounded DISCRETE
        provider: a window inside one record's interval is served by that
        record. Empty for a CONST loader, or an unbounded DISCRETE one with no
        run window and no ``temporal.end``. Datetimes, or seconds from the
        ``time_origin``, as :meth:`refresh_times`.
        """
        temporal = self.loader.temporal
        if temporal is None:
            return []
        upper = self.window[1] if self.window is not None else temporal.end
        if upper is None:
            return []
        return [self._out(a) for a in temporal._window_records(self._lower_bound(), upper)]

    # -- prefetch ----------------------------------------------------------- #

    def prefetch(self, window: Window | None = None) -> list[CacheEntry]:
        """Warm the cache for every file the provider will need, WITHOUT decoding.

        CONST: the single file. DISCRETE: each unique file covering the window
        (``window`` arg, else the provider's window), and the files of the
        records past it that the window needs: the record at its end, which
        :meth:`refresh_times_closed` refreshes at, and a two-record bracket's
        successor (spec/esm-sources.md §2.6). Window bounds may be datetimes or
        seconds from the ``time_origin``. Lets a caller pull all
        blobs up front (e.g. before a solve, or while online) so later
        :meth:`materialize`/:meth:`refresh` hit a warm, offline-readable cache.
        Returns the :class:`~earthsciio.cache.CacheEntry` for each unique file.
        """
        temporal = self.loader.temporal
        if temporal is None:
            return [self._fetch(self._resolve(_EPOCH))]

        # A window passed here is checked as the constructor checks its own
        # (spec/esm-sources.md §2.6): never silently clamped to the data.
        win = (
            temporal._check_window(self._window_instants(window))
            if window is not None
            else self.window
        )
        upper = win[1] if win is not None else temporal.end
        if upper is None:
            raise ValueError(
                "prefetch needs a bounded window: pass window=(start, end) or set "
                "SourceTemporal.end"
            )
        start = win[0] if win is not None else temporal.start
        file_anchors = temporal._file_anchors(start, upper)
        # The record at the window end (a refresh over the closed window) and a
        # two-record bracket's successor may sit in a later file (§2.6).
        file_anchors += [temporal.file_anchor(r) for r in temporal._end_records(upper)]
        entries: list[CacheEntry] = []
        seen: set = set()
        for file_anchor in file_anchors:
            ref = self._resolve(file_anchor)
            if ref.url not in seen:
                seen.add(ref.url)
                entries.append(self._fetch(ref))
        return entries

    # -- internals ---------------------------------------------------------- #

    def _window_select(self, w: Any) -> dict[str, Any]:
        """``w`` as a wire select, or the :meth:`with_window` precondition it
        breaks — checked before any I/O."""
        baked = (self.loader.reader_kwargs or {}).get("select")
        if baked is not None:
            raise ValueError(
                f"provider {self.loader.name!r} already bakes a select ({baked!r}); "
                "two windows do not compose — build the window from the unwindowed "
                "provider"
            )
        if not supports_selection(self._reader):
            raise ValueError(
                f"format {self.loader.format!r} (reader "
                f"{type(self._reader).__name__}) does not support selection, so it "
                "cannot take a window; read it whole and slice afterwards"
            )
        select = _as_dims_select(w)
        temporal = self.loader.temporal
        if temporal is not None and temporal.time_dim in select["dims"]:
            raise ValueError(
                f"window names the provider's time dimension {temporal.time_dim!r}; "
                "records are the Provider's (it owns the cadence), so a window "
                "must leave the time dimension unnamed"
            )
        return select

    # -- time in and out (spec/esm-sources.md §4) --------------------------- #
    # Every time the provider takes goes through `_instant`, and every time it
    # returns through `_out` / `_out_seconds`: the one place the origin applies.

    def _set_time_origin(self, origin: _dt.datetime | None) -> None:
        """Bind the (validated) ``time_origin`` and what follows from it once."""
        self.time_origin = origin
        self._origin_s = 0.0 if origin is None else _epoch_seconds(origin)
        self._time_units = _origin_units(origin)

    def _instant(self, t: TimeLike) -> _dt.datetime:
        """``t`` as an instant: a datetime as given, a number as that many
        seconds from the ``time_origin`` (the Unix epoch when there is none)."""
        if isinstance(t, _dt.datetime):
            return t
        if isinstance(t, bool) or not isinstance(t, (int, float, np.integer, np.floating)):
            raise TypeError(
                f"a provider time is a datetime or a number of seconds, got {type(t).__name__}"
            )
        origin = self.time_origin if self.time_origin is not None else _EPOCH
        d = origin + _dt.timedelta(seconds=float(t))
        temporal = self.loader.temporal
        return _like(d, temporal.start) if temporal is not None else d

    def _window_instants(self, window: Window) -> tuple[_dt.datetime, _dt.datetime]:
        return self._instant(window[0]), self._instant(window[1])

    def _out(self, d: _dt.datetime) -> Any:
        """An instant as this provider returns it: the datetime itself, or with
        a ``time_origin`` the seconds from it."""
        return d if self.time_origin is None else self._out_seconds(d)

    def _out_seconds(self, d: _dt.datetime) -> float:
        """Seconds from the ``time_origin`` (the Unix epoch when none): the Unix
        seconds of ``d`` minus those of the origin, as every track computes it."""
        return _epoch_seconds(d) - self._origin_s

    def _anchor_of(self, t: TimeLike) -> _dt.datetime:
        """The cadence anchor ``t`` snaps to, UNVALIDATED (it may precede the
        loader start; :meth:`_anchor` is the validating spelling)."""
        temporal = self.loader.temporal
        assert temporal is not None
        return temporal.record_anchor(self._instant(t))

    def _anchor(self, t: TimeLike) -> _dt.datetime:
        anchor = self._anchor_of(t)
        temporal = self.loader.temporal
        if anchor < temporal.start:
            raise ValueError(f"t={t!r} precedes the loader start {temporal.start!r}")
        return anchor

    def _sample(self, t: TimeLike, files: Callable[[_dt.datetime], NativeDataset]) -> NativeDataset:
        """The ONE sampling path behind :meth:`refresh`, :meth:`sample_at` and a
        prefetch group's decode (``spec/prefetch.md`` §1).

        ``files(file_anchor)`` returns the DECODED file covering ``file_anchor``
        (the CONST file at the epoch anchor). Who caches it is the caller's
        business — the provider's buffers, nobody, or a group's shared LRU —
        and this method touches no provider state itself, which is what makes
        :meth:`sample_at` thread-safe.
        """
        temporal = self.loader.temporal
        if temporal is None:
            return files(_EPOCH)
        anchor = self._anchor(t)
        if temporal.records_per_sample == 2:
            return self._sample_bracket(temporal, anchor, files)
        file_anchor = temporal.file_anchor(anchor)
        file_ds = files(file_anchor)
        rec = _record_index(file_ds, temporal, anchor, file_anchor)
        return _slice_record(file_ds, temporal.time_dim, rec)

    def _sample_windows(
        self, t: TimeLike, union: _WindowUnion, files: Callable[[_dt.datetime], NativeDataset]
    ) -> list[NativeDataset]:
        """:meth:`_sample` over files decoded under ``union.select``, split back
        into its windows. Record slicing and window slicing are both pure
        gathers, so their order does not change a value."""
        return union.split(self._sample(t, files))

    def _fresh_files(self, select: Any | None = None) -> Callable[[_dt.datetime], NativeDataset]:
        """A file source that decodes afresh on every call (no buffer)."""

        def files(file_anchor: _dt.datetime) -> NativeDataset:
            return self._read_file(self._resolve(file_anchor), select=select)

        return files

    def _buffered_file(self, file_anchor: _dt.datetime) -> NativeDataset:
        """The ``records_per_sample = 1`` buffer: the one file being stepped
        through, re-decoded only when the FILE anchor changes."""
        if self._current_file is None or self._current_file_anchor != file_anchor:
            self._current_file = self._read_file(self._resolve(file_anchor))
            self._current_file_anchor = file_anchor
        return self._current_file

    def _sample_urls(self, t: TimeLike) -> list[_FileRef]:
        """The files a sample at ``t`` reads (the successor's file too, for a
        bracket) — what a prefetch group's ``fetch_ahead`` warms. Best-effort:
        computed from the cadence grid, never from a decode."""
        temporal = self.loader.temporal
        if temporal is None:
            return [self._resolve(_EPOCH)]
        anchor = self._anchor_of(t)
        anchors = [anchor]
        nxt = temporal.next_record_anchor(anchor)
        if temporal.records_per_sample == 2 and (temporal.end is None or nxt < temporal.end):
            anchors.append(nxt)
        refs: list[_FileRef] = []
        for a in anchors:
            ref = self._resolve(temporal.file_anchor(a))
            if all(r.url != ref.url for r in refs):
                refs.append(ref)
        return refs

    def _lower_bound(self) -> _dt.datetime:
        """The effective lower bound: the window start, else the loader epoch (a
        DISCRETE provider always has a temporal). The constructor has refused a
        window that starts before the epoch (spec/esm-sources.md §2.6)."""
        temporal = self.loader.temporal
        assert temporal is not None
        return self.window[0] if self.window is not None else temporal.start

    def _epoch_starts(self) -> list[Any]:
        """Where this provider's sample can change over its run window: its
        :meth:`refresh_times_closed` and the window start, where the record in
        effect there takes over (spec/esm-sources.md §2.6) — the schedule a
        :class:`~earthsciio.prefetch.PrefetchGroup` builds its epochs from
        (spec/prefetch.md §3.2). Over the closed window, so a run that ends on
        a record gets an epoch at its end. Empty for a CONST or unbounded
        provider."""
        times = self.refresh_times_closed()
        if self.window is None or self.loader.temporal is None:
            return times
        lower = self._out(self._lower_bound())
        return times if times and times[0] == lower else [lower, *times]

    def _resolve(self, anchor: _dt.datetime) -> _FileRef:
        """The file for a file anchor: its primary URL and its mirrors, both
        resolved at ``anchor`` (an esm template's mirrors are expanded at the
        primary's anchor, spec/esm-sources.md §1.5)."""
        return _FileRef(self.loader.resolve_url(anchor), tuple(self.loader.resolve_mirrors(anchor)))

    def _fetch(self, ref: _FileRef) -> CacheEntry:
        return self.cache.fetch(
            ref.url,
            source_loader=self.loader.name,
            auth_realm=self.loader.auth_realm,
            mirrors=ref.mirrors,
        )

    def _read_file(self, ref: _FileRef, select: Any | None = None) -> NativeDataset:
        url = ref.url
        variables = list(self.loader.variables) if self.loader.variables else None
        reader_kwargs = self.loader.reader_kwargs
        # Store-backed readers (e.g. zarr) are handed (cache, base_url, variables,
        # select) — a Zarr `url` is a directory-like prefix, not a fetchable blob,
        # so the reader fetches individual objects on demand. Additive + default-
        # off: active whole-file readers never define `store_backed` and take the
        # existing path.
        #
        # Effective select: a per-call `select` OVERRIDES the baked
        # reader_kwargs["select"] for this call only. Forward it explicitly and
        # splat the REST of reader_kwargs (with "select" removed, so `select` is
        # never passed twice).
        if getattr(self._reader, "store_backed", False):
            effective = select if select is not None else reader_kwargs.get("select")
            rest = {k: v for k, v in reader_kwargs.items() if k != "select"}
            return self._reader.read_store(self.cache, url, variables, select=effective, **rest)
        # Whole-file reader. A `select` — per-call, else the baked one — reaches
        # it only if it declares `supports_selection`; the netcdf reader does, and
        # honours it at DECODE time (same blob, same cache key, only the requested
        # hyperslab materialised). A reader that cannot is a clear error (the
        # fetch-full fallback belongs to the EarthSciAST caller, not the reader),
        # raised before any fetch.
        effective = select if select is not None else reader_kwargs.get("select")
        if effective is not None and not supports_selection(self._reader):
            raise ValueError(
                f"reader {type(self._reader).__name__} does not support select/pushdown"
            )
        rest = {k: v for k, v in reader_kwargs.items() if k != "select"}
        entry = self._fetch(ref)
        handle = self._reader.open(entry.path)
        if effective is None:
            return self._reader.read_native(handle, variables, **rest)
        return self._reader.read_native(handle, variables, select=effective, **rest)

    def _file_for(self, file_anchor: _dt.datetime, select: Any | None = None) -> NativeDataset:
        """Decode the file covering ``file_anchor``, via a 2-entry LRU so a
        file-period seam (two adjacent files) decodes each at most once.

        A per-call ``select`` override reads fresh and bypasses the decoded-file
        LRU (the projected decode must not be cached as the plain buffer).

        **Why this Provider does not push its records into the decode.** The
        netcdf reader honours a ``records`` option in every track
        (``spec/registries.md`` §2.1) and the Julia Provider uses it, because that
        one keeps no decoded-file buffer and chooses its records inside the
        reader's one open: there, a whole-file decode per sample is pure waste. Here the buffer IS
        the optimisation — one whole-file decode is amortised over every anchor in
        the file — so pushing down would replace one decode per FILE with one per
        TICK. Measured on this stack (xarray 2024.7.0 / netCDF4): an A1-shaped
        file (24 records, 47 2-D variables) decodes whole in 30.0 ms, i.e. 1.25 ms
        per tick, against 32.1 ms for a narrowed 2-record decode — 25.7x worse per
        tick; an A3dyn-shaped file (8 records, 6 3-D variables) 26.5 ms whole =
        3.3 ms per tick against 10.0 ms narrowed, 3.0x worse. Record location
        would also need the file's own time axis first (:func:`_record_index`
        matches it), i.e. a second read of what the pushdown was avoiding. A
        caller that wants the narrowed decode can have it directly from the
        reader; a track is not made slower for symmetry.
        """
        if select is not None:
            return self._read_file(self._resolve(file_anchor), select=select)
        ds = self._files.get(file_anchor)
        if ds is None:
            ds = self._read_file(self._resolve(file_anchor))
            self._files[file_anchor] = ds
            while len(self._files) > 2:
                self._files.popitem(last=False)
        else:
            self._files.move_to_end(file_anchor)
        return ds

    def _sample_bracket(
        self,
        temporal: SourceTemporal,
        anchor: _dt.datetime,
        files: Callable[[_dt.datetime], NativeDataset],
    ) -> NativeDataset:
        """Return the records of ``anchor`` and of the next anchor (floor +
        successor) with ``time_dim`` retained at length 2 and a canonical
        epoch-seconds ``time`` coordinate. Handles the cross-file successor and
        the end-of-data clamp.

        Reads its files through ``files`` and touches no provider state (see
        :meth:`_sample`); :meth:`refresh` passes the 2-entry LRU, a per-call
        ``select`` a fresh read."""
        time_dim = temporal.time_dim
        file0_anchor = temporal.file_anchor(anchor)
        file0 = files(file0_anchor)
        rec0 = _record_index(file0, temporal, anchor, file0_anchor)

        # The successor is the record of the next anchor, found the same way as
        # the floor (spec/esm-sources.md §2.5), so its record and its time agree:
        # in a file with a gap, or an unsorted axis, the next record in file
        # order is not the next anchor's.
        next_anchor = temporal.next_record_anchor(anchor)
        has_succ = temporal.end is None or next_anchor < temporal.end
        succ: tuple[NativeDataset, int] | None = None
        if has_succ:
            # The successor's file is read OUTSIDE any guard: a file the source
            # declares (its anchor is before ``end``) that is absent or
            # unreadable is a read failure, never an end of data. Holding the
            # floor record there would hand the consumer a constant field it
            # cannot tell from real data (esm-spec §8.2.1).
            n_anchor = temporal.file_anchor(next_anchor)
            file1 = file0 if n_anchor == file0_anchor else files(n_anchor)
            r1 = _record_index(file1, temporal, next_anchor, n_anchor)
            if 0 <= r1 < _time_len(file1, time_dim):
                succ = (file1, r1)
        if succ is None:  # end-of-data: degenerate bracket, hold the last record
            next_anchor = anchor
            succ = (file0, rec0)

        return _bracket_record(
            file0,
            rec0,
            succ[0],
            succ[1],
            time_dim,
            self._out_seconds(anchor),
            self._out_seconds(next_anchor),
            self._time_units,
        )


def _slice_record(ds: NativeDataset, time_dim: str, rec: int) -> NativeDataset:
    """Slice cadence record ``rec`` out of every field carrying ``time_dim``.

    Non-temporal fields pass through whole; the sliced ``time_dim`` coordinate is
    dropped (its value for this record is implied by the anchor). Mirrors the
    Julia ``_slice_dim`` / Rust ``select_leading``.
    """
    variables = {name: _slice_field(f, time_dim, rec) for name, f in ds.variables.items()}
    coords = {
        name: _slice_field(f, time_dim, rec) for name, f in ds.coords.items() if name != time_dim
    }
    return NativeDataset(variables, coords)


def _slice_field(f: NativeField, time_dim: str, rec: int) -> NativeField:
    if time_dim not in f.dims:
        return f  # non-temporal field unchanged
    axis = f.dims.index(time_dim)
    length = f.data.shape[axis]
    if rec < 0 or rec >= length:
        raise IndexError(
            f"cadence record {rec} out of range for dimension {time_dim!r} (length {length})"
        )
    sliced = np.take(f.data, rec, axis=axis)
    new_dims = tuple(d for d in f.dims if d != time_dim)
    return NativeField(sliced, new_dims, f.attrs)


def _time_len(ds: NativeDataset, time_dim: str) -> int:
    """Length of ``ds`` along ``time_dim`` (from the time coord, else the first
    variable carrying it); 0 if no field carries it."""
    coord = ds.coords.get(time_dim)
    if coord is not None and time_dim in coord.dims:
        return int(coord.data.shape[coord.dims.index(time_dim)])
    for f in ds.variables.values():
        if time_dim in f.dims:
            return int(f.data.shape[f.dims.index(time_dim)])
    return 0


def _stack_two(
    f0: NativeField, f1: NativeField, time_dim: str, rec0: int, rec1: int
) -> NativeField:
    """Stack record ``rec0`` of ``f0`` and ``rec1`` of ``f1`` along ``time_dim``,
    keeping ``time_dim`` at length 2. Non-temporal fields pass through unchanged."""
    if time_dim not in f0.dims:
        return f0
    axis = f0.dims.index(time_dim)
    a = np.take(f0.data, rec0, axis=axis)
    b = np.take(f1.data, rec1, axis=axis)
    return NativeField(np.stack([a, b], axis=axis), f0.dims, f0.attrs)


def _bracket_record(
    file0: NativeDataset,
    rec0: int,
    file1: NativeDataset,
    rec1: int,
    time_dim: str,
    t0_epoch: float,
    t1_epoch: float,
    units: str = "seconds since 1970-01-01T00:00:00Z",
) -> NativeDataset:
    """Assemble the 2-record bracket dataset: every temporal variable stacked to a
    size-2 ``time_dim`` axis, non-temporal coords passed through, and a canonical
    2-element ``time_dim`` coordinate ``[t0, t1]`` in seconds from the
    provider's time origin (Unix epoch seconds without one), with those
    ``units``."""
    variables = {
        name: _stack_two(f, file1.variables[name], time_dim, rec0, rec1)
        for name, f in file0.variables.items()
    }
    coords = {name: f for name, f in file0.coords.items() if name != time_dim}
    coords[time_dim] = NativeField(
        np.array([t0_epoch, t1_epoch], dtype=np.float64),
        (time_dim,),
        {"units": units, "calendar": "standard"},
    )
    return NativeDataset(variables, coords)


_EPOCH_NAIVE = _dt.datetime(1970, 1, 1)


def _epoch_seconds(d: _dt.datetime) -> float:
    """Unix epoch seconds for a datetime (tz-aware normalized to UTC; naive
    assumed UTC — matching :func:`_record_index`'s comparison convention)."""
    return (_to_naive_utc(d) - _EPOCH_NAIVE).total_seconds()


def _like(d: _dt.datetime, ref: _dt.datetime) -> _dt.datetime:
    """``d`` made comparable with ``ref``: aware (a naive ``d`` taken as UTC)
    when ``ref`` is aware, else naive UTC."""
    if getattr(ref, "tzinfo", None) is None:
        return _to_naive_utc(d)
    return d if d.tzinfo is not None else d.replace(tzinfo=_dt.timezone.utc)


def _to_naive_utc(d: _dt.datetime) -> _dt.datetime:
    """Drop tz to naive UTC so decoded file times and cadence anchors compare."""
    if getattr(d, "tzinfo", None) is not None:
        return d.astimezone(_dt.timezone.utc).replace(tzinfo=None)
    return d


def _decode_file_times(coord: NativeField) -> list[_dt.datetime] | None:
    """Decode a raw CF time coordinate to naive-UTC datetimes, or ``None``.

    The netcdf reader returns the time axis undecoded (raw integers + a CF
    ``units`` like ``"seconds since 1970-01-01"``); decode it here so the record
    is selected by real timestamp. ``None`` for an undecodable axis (no
    ``units``, or a non-standard cftime calendar) — the caller falls back to the
    cadence-grid offset."""
    attrs = getattr(coord, "attrs", None) or {}
    units = attrs.get("units")
    if not units or "since" not in str(units):
        return None
    try:
        from xarray.coding.times import decode_cf_datetime

        decoded = np.asarray(
            decode_cf_datetime(
                np.asarray(coord.data), str(units), attrs.get("calendar", "standard")
            )
        )
        if not np.issubdtype(decoded.dtype, np.datetime64):
            return None  # cftime (non-standard calendar) — fall back
        if np.isnat(decoded).any():
            return None  # a missing entry (NaN, or a masked _FillValue) — fall back
        objs = decoded.astype("datetime64[s]").astype(object).ravel().tolist()
        return [_to_naive_utc(d) for d in objs]
    except Exception:
        return None


def decode_time_axis(
    values: Any, units: str | None, calendar: str | None = None
) -> list[int] | None:
    """The Unix seconds (UTC, floored to the second) of a raw CF time axis, or
    ``None`` when it cannot be decoded (``spec/esm-sources.md`` §2.5).

    This is the decode :class:`Provider` uses to find a record in a file by the
    file's own time axis. ``None`` means the provider falls back to the
    cadence offset: no ``units``, units without ``since``, a calendar other
    than ``standard``/``gregorian``/``proleptic_gregorian``, a missing entry,
    or a date that is not representable — outside 1677-09-21 to 2262-04-11
    when pandas decodes it, outside the years 1678 to 2261 when cftime does
    (spec/esm-sources.md §2.5 says which decodes which)."""
    attrs: dict[str, Any] = {}
    if units is not None:
        attrs["units"] = units
    if calendar is not None:
        attrs["calendar"] = calendar
    times = _decode_file_times(NativeField(np.asarray(values), ("time",), attrs))
    if times is None:
        return None
    return [int((d - _EPOCH_NAIVE).total_seconds()) for d in times]


def _record_at_or_before(times: list[_dt.datetime], anchor: _dt.datetime) -> int | None:
    """Index of the latest record at or before ``anchor`` (clamped to the
    earliest record when ``anchor`` precedes them all). Order-independent."""
    if not times:
        return None
    a = _to_naive_utc(anchor)
    best: int | None = None
    for i, ti in enumerate(times):
        if ti <= a and (best is None or ti > times[best]):
            best = i
    if best is not None:
        return best
    return min(range(len(times)), key=lambda i: times[i])


def _record_index(
    file_ds: NativeDataset, temporal: Any, anchor: _dt.datetime, file_anchor: _dt.datetime
) -> int:
    """The record index for ``anchor`` within ``file_ds``.

    Prefer the file's REAL time axis (``temporal.time_dim`` coordinate): robust to
    a trimmed file (fewer records than ``file_period / frequency``) and to a
    ``file_period`` that only approximates a calendar month (so the computed
    offset can land in the wrong file / out of range — e.g. ERA5's ``P1M`` from a
    1940 epoch). Fall back to the cadence-grid offset when the axis can't be
    decoded."""
    coord = file_ds.coords.get(temporal.time_dim)
    if coord is not None:
        times = _decode_file_times(coord)
        if times:
            a = _to_naive_utc(anchor)
            # Use the real axis only when the anchor falls within the file's
            # actual span; an anchor beyond it is genuinely absent, so fall
            # through to the cadence-grid offset (which raises — the documented
            # out-of-range contract).
            if min(times) <= a <= max(times):
                idx = _record_at_or_before(times, a)
                if idx is not None:
                    return int(idx)
    return temporal.record_in_file(anchor, file_anchor)


# --- 0.1.1 compatibility -------------------------------------------------
# From `.esm` 1.0.0 the declaration is a `data_sources` entry, not a
# `data_loaders` one, and the consumers spell it `DataSource`. These aliases
# keep 0.1.1 source-compatible; they will be dropped in 0.2.0.
DataLoader = DataSource
LoaderTemporal = SourceTemporal
