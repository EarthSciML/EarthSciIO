//! The cadence-aware **Provider** (component (b); plan §4.1–4.6).
//!
//! A `Provider` is bound to one loader and created once per simulation. It holds
//! the parsed loader, a cache handle, the run window, the format reader resolved
//! by the loader's declared format, and a **current native-grid buffer** per
//! variable. The solver reads the buffer as a constant between cadence
//! boundaries; at a boundary the solver's callback calls [`Provider::refresh`].
//!
//! It returns **raw native-grid arrays** keyed by the on-disk `file_variable`
//! name. Variable-name remap and `unit_conversion` stay in ESS; regrid is
//! ESD/C4's job (plan §4.3) — the Provider is the sanctioned impure I/O boundary
//! and nothing more.
//!
//! # CONST vs DISCRETE (plan §4.2)
//!
//! - **CONST** — no `temporal`: [`materialize`](Provider::materialize) reads the
//!   single file once and drops a recognized singleton time axis from its
//!   data variables; [`refresh`](Provider::refresh) is a no-op (`None`);
//!   [`refresh_times`](Provider::refresh_times) is empty.
//! - **DISCRETE** — has `temporal`: `refresh(t)` snaps `t` to the loader's
//!   cadence anchor and, when the anchor changed, re-reads the matching record
//!   into the buffer. `refresh_times()` is the cadence schedule over the window —
//!   the solver tstops the callback fires on.
//!
//! # Time type
//!
//! The plan sketches `DateTime<Utc>`, but this crate already standardizes on the
//! `time` crate (see `validate.rs`, the manifest's RFC 3339 stamps); the Provider
//! uses [`time::OffsetDateTime`] for one consistent time type across the core.
//!
//! A time the provider takes is a [`ProviderTime`]: an `OffsetDateTime`, or a
//! number of seconds (`f64`) from the loader's
//! [`time_origin`](DataSource::time_origin) — the Unix epoch when it has none.
//! The times it returns ([`refresh_times`](Provider::refresh_times),
//! [`window_records`](Provider::window_records), a prefetch group's boundaries
//! and anchors, a two-record bracket's time coordinate) are seconds from that
//! same origin (`spec/esm-sources.md` §4).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use time::{Duration, OffsetDateTime, UtcOffset};

use crate::cache::{Cache, FetchRequest};
use crate::calendar::CalendarPeriod;
use crate::error::{Error, Result};
use crate::format::{
    is_cf_time_units, ArrayData, AxisSelect, Coord, DType, FormatRegistry, NativeDataset,
    NativeField, Reader, Selection,
};
use crate::time_axis::AxisMemo;

/// A run window `(start, end)` — half-open `[start, end)`.
pub type Window = (OffsetDateTime, OffsetDateTime);

/// A time a [`Provider`] takes (`spec/esm-sources.md` §4): an instant, or a
/// number of seconds from the loader's [`time_origin`](DataSource::time_origin)
/// (the Unix epoch when it has none). `OffsetDateTime` and `f64` convert into
/// it, so `p.sample_at(t)` takes either.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ProviderTime {
    /// An instant.
    Instant(OffsetDateTime),
    /// Seconds from the provider's time origin.
    Seconds(f64),
}

impl From<OffsetDateTime> for ProviderTime {
    fn from(t: OffsetDateTime) -> Self {
        ProviderTime::Instant(t)
    }
}

impl From<f64> for ProviderTime {
    fn from(t: f64) -> Self {
        ProviderTime::Seconds(t)
    }
}

/// The Unix seconds of `t`, to the microsecond, correctly rounded: the value
/// Python's `(t - epoch).total_seconds()` and Julia's `datetime2unix` give for
/// the same instant, so the times the tracks return agree to the bit.
fn unix_seconds(t: OffsetDateTime) -> f64 {
    let micros = t.unix_timestamp_nanos().div_euclid(1_000);
    match i64::try_from(micros) {
        // Exact below 2^53 microseconds (some 285 years either side of 1970),
        // then one correctly rounded division.
        Ok(m) if m.unsigned_abs() < (1 << 53) => m as f64 / 1e6,
        _ => t.unix_timestamp() as f64 + f64::from(t.microsecond()) / 1e6,
    }
}

/// The temporal nature of a loader that refreshes at a cadence (plan §4.2).
///
/// `frequency` is the cadence step (e.g. 1 hour for ERA5) — it drives the
/// refresh tstops and which record within a file is current. `file_period` is
/// the granularity of one file (e.g. 1 day) — it drives URL resolution. Both
/// are [`CalendarPeriod`]s anchored at `start`, so a monthly (`P1M`) or yearly
/// (`P1Y`) cadence lands on the calendar's months and years exactly
/// (`spec/esm-sources.md` §2); a record's index in its file is the number of
/// frequency anchors between the file's anchor and the record's.
#[derive(Debug, Clone)]
pub struct SourceTemporal {
    /// The loader's epoch — cadence anchors are aligned to this instant.
    pub start: OffsetDateTime,
    /// Exclusive end of available data, if known (open-ended otherwise).
    pub end: Option<OffsetDateTime>,
    /// Cadence step between successive records.
    pub frequency: CalendarPeriod,
    /// Time span covered by one file (drives which URL/file is fetched).
    pub file_period: CalendarPeriod,
    /// Name of the two-record sample axis (default `"time"`). A different
    /// name also specifies the on-disk dimension. Use [`time_dim`](Self::time_dim)
    /// to specify the exact on-disk name `"time"`.
    pub time_dim: String,
    infer_time_dim: bool,
    /// Number of records [`Provider::refresh`] returns per sample. `None` or
    /// `Some(1)` (default) returns the single at-or-before record with `time_dim`
    /// dropped (held piecewise-constant); `Some(2)` returns the two bracketing
    /// records (floor + successor) with `time_dim` retained at length 2 and a
    /// canonical 2-element `time` coordinate (Unix seconds, or seconds from the
    /// time origin, `spec/esm-sources.md` §4), so a downstream model
    /// interpolates in time. The successor is read across a file boundary when
    /// needed; at the last available record the bracket degenerates to
    /// `[last, last]` so the downstream weight clamps. Only `1` / `2` are
    /// supported (validated in [`Provider::refresh`]); higher-order temporal
    /// stencils are future work.
    pub records_per_sample: Option<u32>,
}

impl SourceTemporal {
    /// A temporal block with `frequency` cadence and `file_period` files,
    /// anchored at `start`, open-ended, detecting the file's time dimension. Each
    /// period is a [`CalendarPeriod`] or a fixed [`time::Duration`].
    pub fn new(
        start: OffsetDateTime,
        frequency: impl Into<CalendarPeriod>,
        file_period: impl Into<CalendarPeriod>,
    ) -> Self {
        Self {
            start,
            end: None,
            frequency: frequency.into(),
            file_period: file_period.into(),
            time_dim: "time".to_string(),
            infer_time_dim: true,
            records_per_sample: None,
        }
    }

    /// Set the exclusive end of available data.
    pub fn end(mut self, end: OffsetDateTime) -> Self {
        self.end = Some(end);
        self
    }

    /// Use this exact dimension in the file and in two-record samples.
    pub fn time_dim(mut self, dim: impl Into<String>) -> Self {
        self.time_dim = dim.into();
        self.infer_time_dim = false;
        self
    }

    fn infer_time_dim(&self) -> bool {
        self.infer_time_dim && self.time_dim == "time"
    }

    /// Set the number of records returned per sample. `1` (piecewise-constant
    /// single record) or `2` (the 2-record bracket); any other value is
    /// rejected when [`Provider::refresh`] validates the cadence.
    pub fn records_per_sample(mut self, n: u32) -> Self {
        self.records_per_sample = Some(n);
        self
    }

    /// The record anchor at or before `t` (the frequency anchor `t` snaps to).
    pub fn record_anchor(&self, t: OffsetDateTime) -> OffsetDateTime {
        self.frequency.floor(self.start, t)
    }

    /// The frequency anchor after the one at or before `t`.
    pub fn next_record_anchor(&self, t: OffsetDateTime) -> OffsetDateTime {
        let k = self.frequency.floor_index(self.start, t);
        self.frequency.anchor(self.start, k + 1)
    }

    /// The first record anchor at or after `t`.
    pub fn first_record_anchor_from(&self, t: OffsetDateTime) -> OffsetDateTime {
        self.frequency
            .anchor(self.start, self.frequency.ceil_index(self.start, t))
    }

    /// The anchor of the file holding the time `t` (the file-period anchor at
    /// or before it), which the URL is expanded at.
    pub fn file_anchor(&self, t: OffsetDateTime) -> OffsetDateTime {
        self.file_period.floor(self.start, t)
    }

    /// The anchor of the file after the one holding `t`.
    pub fn next_file_anchor(&self, t: OffsetDateTime) -> OffsetDateTime {
        let k = self.file_period.floor_index(self.start, t);
        self.file_period.anchor(self.start, k + 1)
    }

    /// The 0-based index, in the file anchored at `file_anchor`, of the record
    /// anchored at `anchor`: the frequency anchors from `file_anchor` up to it.
    /// Negative when `anchor` precedes `file_anchor` (as in the Python and Julia
    /// tracks); never so for `file_anchor = self.file_anchor(anchor)`.
    pub fn record_in_file(&self, anchor: OffsetDateTime, file_anchor: OffsetDateTime) -> i64 {
        let k = self.frequency.floor_index(self.start, anchor);
        k - self.frequency.ceil_index(self.start, file_anchor)
    }

    /// Refuse a run window some stretch of which no record serves
    /// (`spec/esm-sources.md` §2.6), with [`Error::WindowNotCovered`].
    ///
    /// The records serving `[a, b)` are the one in effect at `a`, every one
    /// whose anchor is inside the window and, for a two-record bracket, the
    /// successor of the last of them. They cover it unless `a` precedes
    /// `start` (no record is in effect there yet) or `b` is past `end` (the
    /// last record ends at `end`). An empty or reversed window is refused too:
    /// no record serves it.
    fn check_run_window(&self, (a, b): Window) -> Result<()> {
        let span = format!("the run window [{a}, {b})");
        let detail = if b <= a {
            format!("{span} is empty: its end must be after its start")
        } else if a < self.start {
            format!(
                "{span} starts before the source's first record, at {}",
                self.start
            )
        } else if let Some(end) = self.end.filter(|&e| b > e) {
            format!("{span} runs past the end of the source's data, at {end}")
        } else {
            return Ok(());
        };
        Err(Error::WindowNotCovered { detail })
    }

    /// The anchors of the records serving the run window from `lower` to
    /// `upper` (`spec/esm-sources.md` §2.6): the one in effect at `lower`, each
    /// one after it while `< upper`, then [`end_records`](Self::end_records).
    fn window_records(&self, lower: OffsetDateTime, upper: OffsetDateTime) -> Vec<OffsetDateTime> {
        let f = self.frequency;
        let mut k = f.floor_index(self.start, lower);
        let mut out = vec![f.anchor(self.start, k)];
        loop {
            k += 1;
            let a = f.anchor(self.start, k);
            if a >= upper {
                break;
            }
            out.push(a);
        }
        out.extend(self.end_records(upper));
        out
    }

    /// The records a run window ending at `upper` needs at or after `upper`
    /// (`spec/esm-sources.md` §2.6, items 3 and 4): the record at `upper`
    /// itself when there is one ([`closing_record`](Self::closing_record), the
    /// refresh at the window end that `refresh_times_closed` adds), then, for
    /// a two-record bracket, the successor of the last record, unless it is at
    /// or past `end`.
    fn end_records(&self, upper: OffsetDateTime) -> Vec<OffsetDateTime> {
        let closing = self.closing_record(upper);
        let mut out: Vec<OffsetDateTime> = closing.into_iter().collect();
        if self.records_per_sample == Some(2) {
            let after = closing.map_or(upper, |c| self.next_record_anchor(c));
            out.extend(self.bracket_successor(after));
        }
        out
    }

    /// `upper` when a record is anchored there — it is a cadence anchor before
    /// `end` — else `None`: the refresh a closed window `[lower, upper]` adds
    /// (`spec/esm-sources.md` §2.3).
    fn closing_record(&self, upper: OffsetDateTime) -> Option<OffsetDateTime> {
        self.bracket_successor(upper).filter(|&a| a == upper)
    }

    /// The first record anchor at or after `upper`, unless it is at or past
    /// `end` (no record is there): the record a two-record bracket needs past
    /// a window ending at `upper` (`spec/esm-sources.md` §2.6).
    fn bracket_successor(&self, upper: OffsetDateTime) -> Option<OffsetDateTime> {
        let nxt = self.first_record_anchor_from(upper);
        self.end.is_none_or(|e| nxt < e).then_some(nxt)
    }

    /// Both periods positive, else the `esm_period_invalid` error naming the
    /// one that is not (a zero, negative or fractional-second step).
    fn check_periods(&self) -> Result<()> {
        for (name, p) in [
            ("frequency", self.frequency),
            ("file_period", self.file_period),
        ] {
            if !p.is_positive() {
                return Err(Error::BadPeriod {
                    period: format!("{name} {p:?}"),
                    detail: "a cadence step must be a positive whole number of months \
                             or seconds"
                        .to_string(),
                });
            }
        }
        Ok(())
    }
}

/// Environment variable setting the process-wide default for [`StoreAccess`]:
/// `direct` or `cached` (case-insensitive). See [`StoreAccess::from_env`].
pub const STORE_ACCESS_ENV: &str = "EARTHSCIIO_STORE_ACCESS";

/// How a **store-backed** loader (zarr) gets at its objects.
///
/// # Why this is a choice and not a fix
///
/// The content-addressed cache is what makes a *repeated* read cheap: a second
/// run, a second variable out of the same store, a DISCRETE loader stepping back
/// over a file it already has. That is most loaders, which is why
/// [`Cached`](StoreAccess::Cached) is the default and stays the default.
///
/// It earns nothing on a **cold, single-pass, in-region** read, and there it is
/// pure cost: the whole fetched slab is written to disk, read back once, and
/// discarded with the task. The InMAP ISRM source-receptor read is the case in
/// point — ~15–25 GB of gated chunks from a public bucket in the same region as
/// the compute, every chunk touched exactly once. Caching it buys nothing, costs
/// a full write-then-read on the critical path, and on AWS Fargate (20 GiB
/// ephemeral storage by default) may simply not fit.
///
/// # Who decides
///
/// The **caller** does, because the caller is the only one who knows the access
/// pattern. The cache cannot infer it: "will anyone read this object again?" is
/// a fact about the future, and the two cases are indistinguishable at the
/// moment of the first read. Size is not a proxy either — a small store read a
/// thousand times wants the cache more than a huge one read once.
///
/// The alternatives were considered and rejected:
///
/// * **A URL scheme** (`s3+direct://`) — the URL is also the *cache identity*
///   and the document's declared source of truth. A scheme says where bytes
///   live; overloading it to say how we buffer them makes two different URLs
///   name the same object.
/// * **An environment variable alone** — process-global, so a run with one
///   single-pass 20 GB store and one small repeatedly-read store cannot express
///   both. It is still supported ([`from_env`](StoreAccess::from_env)) as a
///   *deployment* override, because a runner that receives documents it did not
///   author has no other way to ask; it is a default, not the decision.
///
/// Precedence is therefore: an explicit [`DataSource::store_access`] wins; then
/// [`STORE_ACCESS_ENV`]; then [`Cached`](StoreAccess::Cached).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StoreAccess {
    /// Every store object is fetched through the content-addressed [`Cache`]:
    /// staged to a temp file, committed to disk, then read back. Integrity
    /// checking, offline replay, mirror failover and cross-process locking all
    /// come with it. **The default** — a warm-cache workflow must never become
    /// mysteriously slow because something changed underneath it.
    #[default]
    Cached,
    /// Store objects are read straight from object storage and decoded in
    /// memory. **Nothing is written to disk.** Selection pushdown is unchanged:
    /// only the chunk objects the selection intersects are fetched.
    ///
    /// The trade is real — no integrity record, no offline replay, no reuse
    /// across runs, and a re-read costs a second download. Choose it when the
    /// read is cold, single-pass, and near the data.
    Direct,
}

impl StoreAccess {
    /// The process-wide default from [`STORE_ACCESS_ENV`] (`direct` / `cached`),
    /// or [`StoreAccess::Cached`] when unset or unrecognised.
    ///
    /// An unrecognised value falls back to the safe default rather than
    /// erroring: a typo'd deployment variable should not take a run down, and
    /// the consequence of ignoring it is a slower run, never a wrong one.
    #[must_use]
    pub fn from_env() -> Self {
        match std::env::var(STORE_ACCESS_ENV) {
            Ok(v) if v.trim().eq_ignore_ascii_case("direct") => StoreAccess::Direct,
            _ => StoreAccess::Cached,
        }
    }
}

/// The minimal parsed `DataSource` the Provider needs: where the bytes are, how
/// to decode them, which variables to read, and the temporal cadence (absent ⇒
/// CONST). This is the I/O-relevant projection of the ESM `DataSource` contract —
/// the full contract (units, remap, grid family) lives upstream in ESS.
#[derive(Debug, Clone)]
pub struct DataSource {
    /// Loader name (provenance, recorded in the cache manifest).
    pub name: String,
    /// Format-registry key selecting the reader (e.g. `"netcdf"`).
    pub format: String,
    /// On-disk `file_variable` names to read; empty ⇒ all data variables.
    pub variables: Vec<String>,
    /// Cadence (absent ⇒ CONST/static).
    pub temporal: Option<SourceTemporal>,
    /// URL template in `time` format-description syntax (e.g.
    /// `".../era5/[year]/[month]/[year][month][day].nc"`). A template with no
    /// `[` placeholders is a literal URL (the CONST case).
    pub url_template: String,
    /// Failover mirrors sharing the same cache identity.
    pub mirrors: Vec<String>,
    /// `Some` when `url_template` and every mirror are **esm templates**
    /// (`spec/esm-sources.md` §1): the substitutions their `{name}` tokens are
    /// bound to. Each is expanded at the file anchor, the mirrors at the same
    /// anchor as the primary URL. `None` keeps the `time` format-description
    /// syntax and literal mirrors.
    pub esm_substitutions: Option<BTreeMap<String, String>>,
    /// Auth realm to fetch under (resolved by the cache's auth registry).
    pub auth_realm: Option<String>,
    /// The instant the provider counts time from (`spec/esm-sources.md` §4),
    /// usually an esm model's time origin; a whole second. `None` is the Unix
    /// epoch, so times in and out are Unix seconds, as before.
    pub time_origin: Option<OffsetDateTime>,
    /// Spatial/orthogonal selection for any reader that answers
    /// [`Reader::supports_selection`] — the store-backed `zarr` one (which fetches
    /// only the intersecting chunk objects) and the whole-file `netcdf` one (which
    /// fetches the same blob under the same cache key and materialises only the
    /// requested hyperslab). Default [`Selection::All`]; ignored by a reader that
    /// can honour neither. The Provider still owns temporal record slicing, so a
    /// selection's time axis must be `All`.
    pub select: Selection,
    /// Format-specific decode options, resolved against the registered reader
    /// by [`Reader::configured`] when the Provider is built — the Rust spelling
    /// of the Python/Julia `reader_kwargs`.
    ///
    /// This is how a *declaration* (an `.esm` data loader) says how its format
    /// is decoded, instead of a caller hand-injecting a configured reader
    /// through [`Provider::with_formats`]: `{"member_glob": "*egu*",
    /// "skip_header_row": true}` on an `ff10` loader is the FF10 zip case that
    /// motivated it. An option the bound reader does not recognise is an error
    /// at construction, never a silently-ignored key.
    pub reader_options: serde_json::Map<String, serde_json::Value>,
    /// Whether a **store-backed** read goes through the cache. `None` ⇒ not
    /// stated, so [`StoreAccess::from_env`] decides (which defaults to
    /// [`StoreAccess::Cached`]). Ignored by whole-file readers, which have no
    /// direct path. See [`StoreAccess`] for who decides and why.
    pub store_access: Option<StoreAccess>,
    /// Backend config for a [`StoreAccess::Direct`] read — `object_store`'s own
    /// option keys (`endpoint`, `region`, `aws_skip_signature`, credentials, …).
    /// Empty ⇒ environment defaults. These override the environment per loader,
    /// which is what a process-global variable cannot express when two loaders
    /// read two different stores.
    ///
    /// They are also the only place a *read* can say it should be **signed**:
    /// an `s3://` read defaults to anonymous no matter what credentials the
    /// process environment is carrying, because a platform-injected role is not
    /// this document asking for anything. So a public bucket needs nothing here,
    /// and a private one needs credentials or `aws_skip_signature=false`. See
    /// `format::zarr_object_store::read_store_options`.
    pub store_options: Vec<(String, String)>,
}

impl DataSource {
    /// A loader named `name`, decoded by `format`, resolving `url_template`.
    /// CONST by default — add [`temporal`](DataSource::temporal) for cadence.
    pub fn new(
        name: impl Into<String>,
        format: impl Into<String>,
        url_template: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            format: format.into(),
            variables: Vec::new(),
            temporal: None,
            url_template: url_template.into(),
            mirrors: Vec::new(),
            esm_substitutions: None,
            auth_realm: None,
            time_origin: None,
            select: Selection::All,
            reader_options: serde_json::Map::new(),
            store_access: None,
            store_options: Vec::new(),
        }
    }

    /// Set the spatial/orthogonal selection for a store-backed reader (zarr).
    pub fn select(mut self, select: Selection) -> Self {
        self.select = select;
        self
    }

    /// Declare the format-specific decode options (see
    /// [`DataSource::reader_options`]). Resolved against the reader when the
    /// [`Provider`] is built, so an unrecognised option fails there.
    pub fn reader_options(mut self, options: serde_json::Map<String, serde_json::Value>) -> Self {
        self.reader_options = options;
        self
    }

    /// State whether this loader's store objects go through the cache,
    /// overriding [`STORE_ACCESS_ENV`]. See [`StoreAccess`].
    ///
    /// [`StoreAccess::Direct`] on a loader whose reader has no direct path is a
    /// named error at [`Provider::new`], never a silent fall back to the cache.
    pub fn store_access(mut self, access: StoreAccess) -> Self {
        self.store_access = Some(access);
        self
    }

    /// Backend config for a [`StoreAccess::Direct`] read (`object_store` option
    /// keys). Overrides the environment for this loader only — an S3-compatible
    /// endpoint, a region, or credentials / `aws_skip_signature=false` to ask for
    /// a **signed** read. An unsigned public read needs nothing here: see
    /// [`DataSource::store_options`](struct.DataSource.html#structfield.store_options).
    pub fn store_options<I, K, V>(mut self, options: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        self.store_options = options
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .collect();
        self
    }

    /// Restrict to specific on-disk variable names (empty keeps "all").
    pub fn variables<I, S>(mut self, vars: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.variables = vars.into_iter().map(Into::into).collect();
        self
    }

    /// Make the loader DISCRETE with the given cadence.
    pub fn temporal(mut self, temporal: SourceTemporal) -> Self {
        self.temporal = Some(temporal);
        self
    }

    /// Set failover mirror templates.
    pub fn mirrors<I, S>(mut self, mirrors: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.mirrors = mirrors.into_iter().map(Into::into).collect();
        self
    }

    /// Read `url_template` and the mirrors as **esm templates**
    /// (`spec/esm-sources.md` §1), with `substitutions` binding their `{name}`
    /// tokens. An unbound or reserved name is refused when the [`Provider`] is
    /// built.
    pub fn esm_template<I, K, V>(mut self, substitutions: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        self.esm_substitutions = Some(
            substitutions
                .into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .collect(),
        );
        self
    }

    /// Fetch under an auth realm.
    pub fn auth_realm(mut self, realm: impl Into<String>) -> Self {
        self.auth_realm = Some(realm.into());
        self
    }

    /// Count time from `origin` (`spec/esm-sources.md` §4): every `f64` time
    /// the provider takes is seconds from it, and every time it returns is.
    /// It must be a whole second, which [`Provider::new`] checks
    /// ([`Error::Time`], `time_origin_invalid`).
    pub fn time_origin(mut self, origin: OffsetDateTime) -> Self {
        self.time_origin = Some(origin);
        self
    }

    /// `t` as an instant: an `OffsetDateTime` as given, an `f64` as that many
    /// seconds from the [`time_origin`](Self::time_origin) (the Unix epoch
    /// when there is none). [`Error::Time`] (`time_invalid`) for a number that
    /// names no representable instant.
    pub fn instant(&self, t: impl Into<ProviderTime>) -> Result<OffsetDateTime> {
        match t.into() {
            ProviderTime::Instant(t) => Ok(t),
            ProviderTime::Seconds(s) => {
                let origin = self.time_origin.unwrap_or(OffsetDateTime::UNIX_EPOCH);
                Duration::checked_seconds_f64(s)
                    .and_then(|d| origin.checked_add(d))
                    .ok_or_else(|| Error::Time {
                        code: "time_invalid",
                        detail: format!("{s} seconds from {origin} is not a representable instant"),
                    })
            }
        }
    }

    /// A run window from two times, each an `OffsetDateTime` or seconds from
    /// the [`time_origin`](Self::time_origin) (see [`instant`](Self::instant)).
    pub fn run_window(
        &self,
        start: impl Into<ProviderTime>,
        end: impl Into<ProviderTime>,
    ) -> Result<Window> {
        Ok((self.instant(start)?, self.instant(end)?))
    }

    /// The seconds from the time origin (the Unix epoch when none) to `t`, as
    /// the provider returns a time: the Unix seconds of `t` minus those of the
    /// origin, a fraction of a second included, as every track computes it
    /// (the inverse of [`instant`](Self::instant)).
    pub(crate) fn seconds(&self, t: OffsetDateTime) -> f64 {
        unix_seconds(t) - self.time_origin.map_or(0.0, unix_seconds)
    }

    /// The CF `units` of a time from the origin: `seconds since
    /// YYYY-MM-DDTHH:MM:SSZ`.
    pub(crate) fn time_units(&self) -> String {
        let o = self
            .time_origin
            .unwrap_or(OffsetDateTime::UNIX_EPOCH)
            .to_offset(UtcOffset::UTC);
        format!(
            "seconds since {:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
            o.year(),
            u8::from(o.month()),
            o.day(),
            o.hour(),
            o.minute(),
            o.second()
        )
    }
}

/// A loader-bound provider of native-grid arrays, refreshed at the loader's
/// cadence. See the module-level documentation for the CONST/DISCRETE contract.
pub struct Provider {
    loader: DataSource,
    cache: Arc<Cache>,
    window: Option<Window>,
    reader: Arc<dyn Reader>,
    /// Current native-grid buffer per variable (the slice the solver reads).
    buffers: HashMap<String, NativeField>,
    /// Native coordinates of the current file.
    coords: HashMap<String, Coord>,
    /// The cadence anchor currently in the buffer (DISCRETE).
    current_anchor: Option<OffsetDateTime>,
    /// Tiny LRU of whole decoded files keyed by file anchor, most-recently-used
    /// at the tail: the buffer [`refresh`](Self::refresh) re-slices as the record
    /// moves, so one whole-file decode is amortised over every tick in the file.
    /// Capacity 1 for a single-record cadence (the open file) and 2 for
    /// `records_per_sample = 2`, whose successor of a file's last record lives in
    /// the next file, so the bracket may hold two adjacent files at a seam.
    /// [`sample_at`](Self::sample_at) never touches it.
    files: Vec<(OffsetDateTime, Arc<NativeDataset>)>,
    /// The store-access decision, resolved ONCE at construction (loader → env →
    /// [`StoreAccess::Cached`]) so it cannot change mid-run and so the
    /// environment is read once rather than per object.
    store_access: StoreAccess,
    /// The decoded time axes of the files being read, so a file's axis is
    /// decoded once, not once per anchor (`spec/esm-sources.md` §2.5).
    axis_memo: AxisMemo,
}

/// A file to fetch: its primary URL and the mirrors resolved at the SAME anchor
/// (`spec/esm-sources.md` §1.5). Carried from [`Provider::resolve`] to the
/// fetch, so the fetch never has to look the mirrors up by URL — one primary
/// URL can cover many anchors, and its mirrors need not.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct FileRef {
    pub(crate) url: String,
    pub(crate) mirrors: Vec<String>,
}

impl Provider {
    /// Bind a provider to `loader`, resolving its format reader from the built-in
    /// [`FormatRegistry`]. Errors with [`Error::UnknownFormat`] if no reader is
    /// registered for the loader's format, and with [`Error::WindowNotCovered`]
    /// when a DISCRETE loader's data does not cover all of `window`: it starts
    /// before the source's first record, runs past its `end`, or is empty
    /// (`spec/esm-sources.md` §2.6).
    pub fn new(loader: DataSource, cache: Arc<Cache>, window: Option<Window>) -> Result<Self> {
        Self::with_formats(loader, cache, window, &FormatRegistry::with_builtins())
    }

    /// [`Provider::new`] but resolving the reader from a caller-supplied registry
    /// — the seam that lets a new format plug in without any Provider change.
    pub fn with_formats(
        loader: DataSource,
        cache: Arc<Cache>,
        window: Option<Window>,
        formats: &FormatRegistry,
    ) -> Result<Self> {
        let reader = formats
            .get(&loader.format)
            .ok_or_else(|| Error::UnknownFormat {
                name: loader.format.clone(),
            })?;
        // The loader's declared decode options configure the registered reader
        // (an unrecognised option errors here, not mid-decode).
        let reader = match reader.configured(&loader.reader_options)? {
            Some(configured) => configured,
            None => reader,
        };
        // Resolve the cached/direct decision once, and refuse an impossible one
        // HERE rather than at the first read. Falling back to the cache would
        // silently restore the disk cost the caller explicitly asked to avoid —
        // which on a 20 GiB ephemeral disk is a failure, not a slow success.
        // A cadence step that is not a positive whole number of months or
        // seconds (a zero, negative or fractional-second `Duration`) is refused
        // here, as the Python track refuses it when the temporal is built.
        if let Some(o) = loader.time_origin.filter(|o| o.nanosecond() != 0) {
            return Err(Error::Time {
                code: "time_origin_invalid",
                detail: format!("the time origin {o} is not a whole second"),
            });
        }
        if let Some(t) = &loader.temporal {
            t.check_periods()?;
            // A window some stretch of which no record serves is refused here,
            // not mid-run (`spec/esm-sources.md` §2.6).
            if let Some(w) = window {
                t.check_run_window(w)?;
            }
        }
        if let Some(subs) = &loader.esm_substitutions {
            for t in std::iter::once(&loader.url_template).chain(loader.mirrors.iter()) {
                crate::esm::check_esm_template(t, subs)?;
            }
        }
        let store_access = loader.store_access.unwrap_or_else(StoreAccess::from_env);
        if store_access == StoreAccess::Direct
            && reader.store_backed()
            && !reader.supports_direct_read()
        {
            return Err(Error::Format {
                format: loader.format.clone(),
                detail: format!(
                    "loader '{}' asked for uncached (direct) store reads, but the '{}' \
                     reader has no direct path in this build — rebuild earthsciio with \
                     the `object-store` feature, or use StoreAccess::Cached",
                    loader.name, loader.format
                ),
            });
        }
        Ok(Self {
            loader,
            cache,
            window,
            reader,
            store_access,
            buffers: HashMap::new(),
            coords: HashMap::new(),
            current_anchor: None,
            files: Vec::new(),
            axis_memo: AxisMemo::default(),
        })
    }

    /// The native coordinates of the current grid (latitude/longitude/time, …).
    /// Populated after the first [`materialize`](Self::materialize) /
    /// [`refresh`](Self::refresh).
    pub fn coords(&self) -> &HashMap<String, Coord> {
        &self.coords
    }

    /// True when the bound reader can honour an orthogonal `select` **without
    /// materialising the whole array**. A caller uses this to decide whether to
    /// push a projection down (via
    /// [`materialize_with_select`](Self::materialize_with_select)) or read whole
    /// and slice on its own side. Mirrors the Julia/Python `supports_selection`.
    ///
    /// It says nothing about what is FETCHED — pair it with
    /// [`store_backed`](Self::store_backed): `zarr` fetches only the intersecting
    /// chunk objects, so a selection shrinks the download too; `netcdf` fetches
    /// the same blob under the same cache key and only materialises the requested
    /// hyperslab.
    pub fn supports_selection(&self) -> bool {
        self.reader.supports_selection()
    }

    /// True when the bound reader reads a directory-like STORE (a Zarr v2 store,
    /// each object its own fetch) rather than one blob. Read with
    /// [`supports_selection`](Self::supports_selection) it tells a caller whether
    /// a pushed-down `select` shrinks the DOWNLOAD or only the decode.
    #[must_use]
    pub fn store_backed(&self) -> bool {
        self.reader.store_backed()
    }

    /// The full native (dims-order) shape of on-disk array `var`, for a
    /// honour/refuse pushdown decision, or `None`.
    ///
    /// For a store-backed zarr provider this reads ONLY the array's `.zarray`
    /// metadata (never a chunk); `None` for a whole-file reader (whose shape is not
    /// knowable without reading the blob). Mirrors the Julia/Python `array_shape`.
    pub fn array_shape(&self, var: &str) -> Result<Option<Vec<usize>>> {
        if !self.reader.store_backed() {
            return Ok(None);
        }
        let anchor = match &self.loader.temporal {
            None => OffsetDateTime::UNIX_EPOCH,
            Some(t) => t.start,
        };
        let url = self.resolve_url(anchor)?;
        match self.store_access {
            StoreAccess::Direct => {
                self.reader
                    .array_shape_direct(&url, var, &self.loader.store_options)
            }
            StoreAccess::Cached => self.reader.array_shape(self.cache.clone(), &url, var),
        }
    }

    /// How this provider reaches a store-backed loader's objects, after the
    /// loader → environment → default resolution. See [`StoreAccess`].
    #[must_use]
    pub fn store_access(&self) -> StoreAccess {
        self.store_access
    }

    /// Materialize the loader's native arrays into the buffer.
    ///
    /// CONST: reads the single file once. DISCRETE: primes the buffer at the
    /// first cadence anchor of the window (equivalent to `refresh(window.start)`),
    /// so a caller can read an initial state before stepping.
    pub fn materialize(&mut self) -> Result<HashMap<String, NativeField>> {
        self.materialize_with_select(None)
    }

    /// [`materialize`](Self::materialize) with an optional PER-CALL projection
    /// pushdown that OVERRIDES the loader's baked [`DataSource::select`] for this
    /// call only — the seam a caller (EarthSciAST) uses to push a projection down
    /// at sample time without rebuilding the provider. Mirrors the Julia/Python
    /// per-call `select` override.
    ///
    /// Only a store-backed reader that [`supports_selection`](Self::supports_selection)
    /// can honour a per-call `select`; passing one to a whole-file reader is an
    /// error. A per-call `select` is a projection **peek**: it reads fresh and
    /// returns the selected arrays WITHOUT disturbing the cadence buffer the solver
    /// reads (so a subsequent plain `materialize()` restores the baked projection).
    pub fn materialize_with_select(
        &mut self,
        sel: Option<&Selection>,
    ) -> Result<HashMap<String, NativeField>> {
        if sel.is_some() && !self.reader.supports_selection() {
            return Err(Error::Format {
                format: self.loader.format.clone(),
                detail: format!(
                    "reader for format '{}' does not support select/pushdown",
                    self.loader.format
                ),
            });
        }
        match self.loader.temporal.clone() {
            None => {
                let effective = sel.unwrap_or(&self.loader.select);
                let ds =
                    self.sample_from(OffsetDateTime::UNIX_EPOCH, effective, &mut FreshFiles)?;
                if sel.is_none() {
                    self.coords = ds.coords;
                    self.buffers = ds.variables;
                    Ok(self.buffers.clone())
                } else {
                    // Per-call override: a projection peek; leave the buffer intact.
                    Ok(ds.variables)
                }
            }
            Some(t) => {
                let first = self.lower_bound(&t);
                match self.refresh_with_select(first, sel)? {
                    Some(buffers) => Ok(buffers),
                    None => Ok(self.buffers.clone()),
                }
            }
        }
    }

    /// Refresh the buffer to the cadence anchor for time `t`.
    ///
    /// Returns `Some(buffer)` when the anchor changed (the solver must re-read),
    /// `None` when `t` falls in the same cadence interval as the last refresh, and
    /// `None` for a CONST loader (nothing refreshes). `t` is an `OffsetDateTime`
    /// or seconds from the time origin ([`ProviderTime`]).
    pub fn refresh(
        &mut self,
        t: impl Into<ProviderTime>,
    ) -> Result<Option<HashMap<String, NativeField>>> {
        self.refresh_with_select(t, None)
    }

    /// [`refresh`](Self::refresh) with an optional PER-CALL projection pushdown
    /// override (see [`materialize_with_select`](Self::materialize_with_select)).
    ///
    /// With `sel = None` this is exactly [`refresh`](Self::refresh): it consults
    /// the file cache, slices the current record, and updates the cadence buffer.
    /// With `sel = Some(_)` it is a cache-bypassing projection **peek**: it reads
    /// the covering file(s) fresh under `sel`, returns `Some(selected_arrays)` for
    /// `t`'s anchor, and does NOT disturb the buffer / file caches. A per-call
    /// `select` on a reader that cannot honour it is an error.
    pub fn refresh_with_select(
        &mut self,
        t: impl Into<ProviderTime>,
        sel: Option<&Selection>,
    ) -> Result<Option<HashMap<String, NativeField>>> {
        let t = self.loader.instant(t)?;
        if sel.is_some() && !self.reader.supports_selection() {
            return Err(Error::Format {
                format: self.loader.format.clone(),
                detail: format!(
                    "reader for format '{}' does not support select/pushdown",
                    self.loader.format
                ),
            });
        }
        let Some(cadence) = self.cadence()? else {
            return Ok(None); // CONST: refresh is a no-op
        };
        let anchor = cadence.anchor(t);

        // PER-CALL override: a fresh, cache-bypassing projection peek. It returns
        // the selected arrays for `anchor` WITHOUT touching the buffer / caches, so
        // it never short-circuits on `current_anchor` and never evicts a cached file.
        if let Some(select) = sel {
            let ds = self.sample_anchor(&cadence, anchor, select, &mut FreshFiles)?;
            return Ok(Some(ds.variables));
        }

        if self.current_anchor == Some(anchor) {
            return Ok(None); // same cadence interval — unchanged (bracket too)
        }
        // `sample_at` and the buffer update, sharing the one sampling path
        // (`spec/prefetch.md` §1) — fed from this provider's own decoded-file LRU
        // rather than a fresh decode. The LRU is lent out for the call so the
        // sampler can stay `&self`, which is what lets `sample_at` run on a worker.
        let mut files = std::mem::take(&mut self.files);
        let lru = &mut LruFiles {
            files: &mut files,
            cap: if cadence.bracket() { 2 } else { 1 },
        };
        let sampled = self.sample_anchor(&cadence, anchor, &self.loader.select, lru);
        self.files = files;
        let ds = sampled?;
        self.coords = ds.coords;
        self.buffers = ds.variables;
        self.current_anchor = Some(anchor);
        Ok(Some(self.buffers.clone()))
    }

    /// The dataset [`refresh`](Self::refresh) would produce at `t`, computed
    /// without touching any provider buffer (`spec/prefetch.md` §1).
    ///
    /// `variables` are what `refresh(t)` returns when it returns `Some`, and
    /// `coords` are what [`coords`](Self::coords) holds after that `refresh(t)`:
    /// the covering file's whole coordinates for a single-record cadence (its
    /// time coordinate included), and for `records_per_sample = 2` the floor
    /// file's with `time_dim` replaced by the 2-element epoch-seconds bracket. The
    /// same snap-down, record resolution, bracket and end-of-data clamp apply,
    /// and it fails with what `refresh(t)` would. A CONST provider's sample is its
    /// [`materialize`](Self::materialize) result, coordinates included.
    ///
    /// It reads and writes no buffer — no current record, no current anchor, no
    /// decoded-file LRU — so it takes `&self`, may run concurrently on several
    /// threads (`Provider` is `Send + Sync`), and depends on `t` only through the
    /// cadence anchor `t` snaps to. The price is a fresh decode of the covering
    /// file(s) per call; a caller sampling many ticks of one file wants
    /// [`refresh`](Self::refresh) or a [`PrefetchGroup`](crate::PrefetchGroup),
    /// which share decoded files.
    pub fn sample_at(&self, t: impl Into<ProviderTime>) -> Result<NativeDataset> {
        let t = self.loader.instant(t)?;
        self.sample_from(t, &self.loader.select, &mut FreshFiles)
    }

    /// A NEW provider sharing this one's cache and reader, with `w` baked in as
    /// its [`DataSource::select`] (`spec/prefetch.md` §2.3). This provider is
    /// unchanged.
    ///
    /// A window is bound at construction, never per call: the windowed provider
    /// keeps the decoded-file reuse of [`refresh`](Self::refresh) — each windowed
    /// file decoded once, not once per tick — where a per-call `select`
    /// ([`refresh_with_select`](Self::refresh_with_select)) stays a peek that
    /// reads fresh.
    ///
    /// Refused at once, before any I/O, when this provider already bakes a
    /// `select` (two windows do not compose), when its reader does not answer
    /// [`supports_selection`](Self::supports_selection), when `w` is not a
    /// [`Selection::Named`] window (a positional one cannot be applied by name),
    /// or when it names the loader's `time_dim` at all (records are the
    /// Provider's). `w` is a [`DimWindow`](crate::DimWindow) or the
    /// [`Selection::Named`] it converts to.
    pub fn with_window(&self, w: impl Into<Selection>) -> Result<Provider> {
        let w = w.into();
        self.check_window(&w)?;
        let mut loader = self.loader.clone();
        loader.select = w;
        Ok(Provider {
            loader,
            cache: self.cache.clone(),
            window: self.window,
            reader: self.reader.clone(),
            store_access: self.store_access,
            buffers: HashMap::new(),
            coords: HashMap::new(),
            current_anchor: None,
            files: Vec::new(),
            axis_memo: AxisMemo::default(),
        })
    }

    /// `K` windows at `t` from ONE fetch and decode (`spec/prefetch.md` §2.4):
    /// dataset `i` is bitwise identical — coordinates, dims, dtypes and NaN cells
    /// included — to `self.with_window(windows[i])?.sample_at(t)`.
    ///
    /// The read is the windows' bounding union by name: per dimension the sorted
    /// distinct union of their indices, or the whole dimension when any window
    /// leaves it unnamed or names it [`AxisSelect::All`]. Each window is then
    /// gathered back out of that one decode by dimension name, in its own order
    /// with its own repeats. This is for chunk layouts a window cannot shrink —
    /// GEOS-FP 0.25° A3dyn is one global level per chunk — where one rank per node
    /// decodes its neighbours' windows in a single pass.
    ///
    /// [`with_window`](Self::with_window)'s preconditions apply to every window,
    /// raised before any I/O; an empty list returns an empty list without
    /// fetching anything.
    pub fn sample_windows_at(
        &self,
        t: impl Into<ProviderTime>,
        windows: &[Selection],
    ) -> Result<Vec<NativeDataset>> {
        let t = self.loader.instant(t)?;
        if windows.is_empty() {
            return Ok(Vec::new());
        }
        let plan = self.plan_windows(windows)?;
        self.sample_windows_from(t, &plan, &mut FreshFiles)
    }

    /// The cadence schedule over the window: the solver tstops the refresh
    /// callback fires on, as seconds (`f64`) from the loader's
    /// [`time_origin`](DataSource::time_origin) — **Unix epoch seconds** when
    /// it has none (`spec/esm-sources.md` §4). Empty for a CONST loader, or when
    /// the loader is open-ended and no window bounds it.
    /// The window is half-open `[lower, upper)`: a refresh at exactly the
    /// window end is not among them;
    /// [`refresh_times_closed`](Self::refresh_times_closed) includes it.
    pub fn refresh_times(&self) -> Vec<f64> {
        self.refresh_times_over(false)
    }

    /// [`refresh_times`](Self::refresh_times) over the **closed** window
    /// `[lower, upper]` (`spec/esm-sources.md` §2.3): the same anchors plus the
    /// one at the window end itself, when the window end is a cadence anchor
    /// before [`SourceTemporal::end`]. The tstops of a solver that integrates
    /// over `[t0, tf]` and must refresh at `tf` when `tf` lands on a record.
    /// With no window (`upper` is the source's end, where no record is) it
    /// equals [`refresh_times`](Self::refresh_times).
    pub fn refresh_times_closed(&self) -> Vec<f64> {
        self.refresh_times_over(true)
    }

    fn refresh_times_over(&self, closed: bool) -> Vec<f64> {
        let Some(temporal) = &self.loader.temporal else {
            return Vec::new(); // CONST: no refreshes
        };
        let freq = temporal.frequency;
        if !freq.is_positive() {
            return Vec::new();
        }
        let lower = self.lower_bound(temporal);
        let Some(upper) = self.window.map(|(_, b)| b).or(temporal.end) else {
            return Vec::new(); // unbounded — no enumerable schedule
        };

        // First aligned anchor >= lower (lower is already >= start, so ceil ≥ 0).
        let mut k = freq.ceil_index(temporal.start, lower);
        let mut out = Vec::new();
        loop {
            let anchor = freq.anchor(temporal.start, k);
            if anchor >= upper {
                break;
            }
            out.push(self.loader.seconds(anchor));
            k += 1;
        }
        // The closed end: the record at `upper` itself, when there is one.
        if let Some(a) = temporal.closing_record(upper).filter(|_| closed) {
            out.push(self.loader.seconds(a));
        }
        out
    }

    /// The anchors of the records that serve the run window, in order, as
    /// seconds from the time origin, as [`refresh_times`](Self::refresh_times)
    /// (`spec/esm-sources.md` §2.6): the record in effect
    /// at the window start, every record whose anchor is inside the window and,
    /// with `records_per_sample = 2`, the record after the window that the
    /// bracket of its last interval reads (unless that is at or past
    /// [`SourceTemporal::end`]).
    ///
    /// Unlike [`refresh_times`](Self::refresh_times) it is never empty for a
    /// bounded DISCRETE provider: a window inside one record's interval is
    /// served by that record. Empty for a CONST loader, or an unbounded one with
    /// no window and no end.
    pub fn window_records(&self) -> Vec<f64> {
        let Some(temporal) = &self.loader.temporal else {
            return Vec::new();
        };
        let Some(upper) = self.window.map(|(_, b)| b).or(temporal.end) else {
            return Vec::new();
        };
        temporal
            .window_records(self.lower_bound(temporal), upper)
            .into_iter()
            .map(|a| self.loader.seconds(a))
            .collect()
    }

    /// The instant this provider counts time from, if not the Unix epoch
    /// (`spec/esm-sources.md` §4): the loader's
    /// [`time_origin`](DataSource::time_origin).
    #[must_use]
    pub fn time_origin(&self) -> Option<OffsetDateTime> {
        self.loader.time_origin
    }

    /// [`DataSource::instant`]: `t` as an instant, a number being seconds from
    /// this provider's time origin.
    pub fn instant(&self, t: impl Into<ProviderTime>) -> Result<OffsetDateTime> {
        self.loader.instant(t)
    }

    /// [`DataSource::run_window`]: a window for [`prefetch`](Self::prefetch)
    /// from two times, each an instant or seconds from the time origin.
    pub fn run_window(
        &self,
        start: impl Into<ProviderTime>,
        end: impl Into<ProviderTime>,
    ) -> Result<Window> {
        self.loader.run_window(start, end)
    }

    /// Seconds from this provider's time origin to `t`, as it returns times.
    pub(crate) fn seconds(&self, t: OffsetDateTime) -> f64 {
        self.loader.seconds(t)
    }

    /// Warm the cache for every file covering `window`, so an offline/HPC run
    /// never blocks on the network mid-integration (plan §4.5). Offline, this
    /// asserts each file is already present (a miss is [`Error::CacheMiss`]).
    /// That includes the files of the records past the window that it needs
    /// (`spec/esm-sources.md` §2.6): the record at the window end, which
    /// [`refresh_times_closed`](Self::refresh_times_closed) refreshes at, and,
    /// with `records_per_sample = 2`, the successor its bracket reads. A window some stretch of which no record
    /// serves is refused with [`Error::WindowNotCovered`], as at construction.
    pub fn prefetch(&mut self, window: Window) -> Result<()> {
        match self.loader.temporal.clone() {
            None => {
                self.fetch_blob(&self.resolve(OffsetDateTime::UNIX_EPOCH)?)?;
                Ok(())
            }
            Some(t) => {
                t.check_periods()?;
                t.check_run_window(window)?;
                let period = t.file_period;
                let mut k = period.floor_index(t.start, window.0);
                let mut last = None;
                loop {
                    let fa = period.anchor(t.start, k);
                    if fa >= window.1 {
                        break;
                    }
                    self.fetch_blob(&self.resolve(fa)?)?;
                    last = Some(fa);
                    k += 1;
                }
                // The record at the window end (a refresh over the closed
                // window) and a two-record bracket's successor may sit in a
                // later file (`spec/esm-sources.md` §2.6).
                for r in t.end_records(window.1) {
                    let fa = t.file_anchor(r);
                    if last != Some(fa) {
                        self.fetch_blob(&self.resolve(fa)?)?;
                        last = Some(fa);
                    }
                }
                Ok(())
            }
        }
    }

    // --- internals ----------------------------------------------------------

    /// The effective lower bound: the window start, else the loader epoch. The
    /// constructor has refused a window that starts before the epoch
    /// (`spec/esm-sources.md` §2.6).
    fn lower_bound(&self, temporal: &SourceTemporal) -> OffsetDateTime {
        self.window.map_or(temporal.start, |(a, _)| a)
    }

    /// Where this provider's sample can change over its run window, as seconds
    /// from its time origin: its [`refresh_times_closed`](Self::refresh_times_closed) and the
    /// window start, where the record in effect there takes over
    /// (`spec/esm-sources.md` §2.6) — the schedule a `PrefetchGroup` builds its
    /// epochs from (`spec/prefetch.md` §3.2). Over the closed window, so a run
    /// that ends on a record gets an epoch at its end. Empty for a CONST or
    /// unbounded provider.
    pub(crate) fn epoch_starts(&self) -> Vec<f64> {
        let mut times = self.refresh_times_closed();
        if let (Some(_), Some((a, _))) = (&self.loader.temporal, self.window) {
            let lo = self.loader.seconds(a);
            if times.first() != Some(&lo) {
                times.insert(0, lo);
            }
        }
        times
    }

    /// Resolve a file URL for an anchor. A template without `[` is a literal URL,
    /// as is a `cds://` URL — that scheme carries a fully-resolved CDS request
    /// whose canonical JSON legitimately contains `[...]` arrays (e.g. `area`,
    /// `variable`) that must NOT be read as `time` format components.
    fn resolve_url(&self, anchor: OffsetDateTime) -> Result<String> {
        if let Some(subs) = &self.loader.esm_substitutions {
            return Ok(crate::esm::expand_esm_template(
                &self.loader.url_template,
                Some(anchor),
                subs,
            )?);
        }
        let tmpl = &self.loader.url_template;
        if !tmpl.contains('[') || tmpl.starts_with("cds://") {
            return Ok(tmpl.clone());
        }
        let desc =
            time::format_description::parse_borrowed::<2>(tmpl).map_err(|e| Error::BadUrl {
                url: tmpl.clone(),
                detail: format!("invalid url_template: {e}"),
            })?;
        anchor.format(&desc).map_err(|e| Error::BadUrl {
            url: tmpl.clone(),
            detail: format!("formatting url_template at {anchor}: {e}"),
        })
    }

    /// The file for an anchor: its primary URL and its mirrors. An esm
    /// template's mirrors are esm templates too, expanded at the SAME anchor
    /// (`spec/esm-sources.md` §1.5); other mirrors are literal.
    fn resolve(&self, anchor: OffsetDateTime) -> Result<FileRef> {
        let url = self.resolve_url(anchor)?;
        let mirrors = match &self.loader.esm_substitutions {
            Some(subs) => self
                .loader
                .mirrors
                .iter()
                .map(|m| crate::esm::expand_esm_template(m, Some(anchor), subs))
                .collect::<std::result::Result<Vec<_>, _>>()?,
            None => self.loader.mirrors.clone(),
        };
        Ok(FileRef { url, mirrors })
    }

    /// Fetch (or reuse) the blob for `file` through the cache, with the loader's
    /// provenance and auth realm and the file's mirrors.
    fn fetch_blob(&self, file: &FileRef) -> Result<crate::CachedBlob> {
        let mirrors: Vec<&str> = file.mirrors.iter().map(String::as_str).collect();
        let mut req = FetchRequest::new(&file.url)
            .loader(&self.loader.name)
            .mirrors(&mirrors);
        if let Some(realm) = &self.loader.auth_realm {
            req = req.auth_realm(realm);
        }
        self.cache.fetch(&req)
    }

    /// Fetch + decode a file into a native dataset under the effective `select`
    /// (the per-call override, else the loader's baked [`DataSource::select`]).
    fn read_file(&self, file: &FileRef, select: &Selection) -> Result<NativeDataset> {
        let url = &file.url;
        // Store-backed readers (e.g. zarr) are handed (cache, base_url, variables,
        // select): a Zarr `url` is a directory-like prefix, not a fetchable blob,
        // so the reader fetches individual objects on demand. Additive + default-
        // off: whole-file readers inherit `store_backed() == false` and read whole.
        if self.reader.store_backed() {
            return match self.store_access {
                // Straight from object storage, nothing written to disk. The
                // `select` travels unchanged, so pushdown is identical.
                StoreAccess::Direct => self.reader.read_store_direct(
                    url,
                    &self.loader.variables,
                    select,
                    &self.loader.store_options,
                ),
                StoreAccess::Cached => {
                    self.reader
                        .read_store(self.cache.clone(), url, &self.loader.variables, select)
                }
            };
        }
        // Whole-file reader. The `select` reaches it too: a reader that declares
        // `supports_selection` without being store-backed (the `netcdf` one)
        // honours it at DECODE time — the same blob under the same cache key,
        // with only the requested hyperslab materialised. A reader that declares
        // neither is a clear error, raised BEFORE the fetch — the per-call
        // override is already refused at the call site, and a BAKED
        // `DataSource::select` must be refused here rather than silently ignored
        // (that is what the Julia and Python tracks do, and a selection quietly
        // dropped is a caller reading the whole array believing it is a window).
        if !matches!(select, Selection::All) && !self.reader.supports_selection() {
            return Err(Error::Format {
                format: self.loader.format.clone(),
                detail: format!(
                    "reader for format '{}' does not support select/pushdown",
                    self.loader.format
                ),
            });
        }
        let blob = self.fetch_blob(file)?;
        self.reader
            .read_native(&blob.path, &self.loader.variables, select)
    }

    /// Fetch + decode the file covering `file_anchor` under `select`: the one
    /// read every [`FileSource`] bottoms out in.
    pub(crate) fn read_file_at(
        &self,
        file_anchor: OffsetDateTime,
        select: &Selection,
    ) -> Result<NativeDataset> {
        self.read_file(&self.resolve(file_anchor)?, select)
    }

    /// The validated cadence of a DISCRETE loader, or `None` for a CONST one.
    /// The checks [`refresh`](Self::refresh) has always made before touching a
    /// file, so [`sample_at`](Self::sample_at) fails exactly where it does.
    fn cadence(&self) -> Result<Option<Cadence>> {
        let Some(temporal) = self.loader.temporal.clone() else {
            return Ok(None);
        };
        temporal.check_periods()?;
        if !matches!(temporal.records_per_sample, None | Some(1) | Some(2)) {
            return Err(Error::Format {
                format: self.loader.format.clone(),
                detail: format!(
                    "records_per_sample must be 1 or 2, got {}",
                    temporal.records_per_sample.unwrap()
                ),
            });
        }
        Ok(Some(Cadence { temporal }))
    }

    /// The sample at `t` under `select`, its files drawn from `files`: the ONE
    /// sampling path behind [`sample_at`](Self::sample_at) (fresh files),
    /// [`refresh`](Self::refresh) (this provider's LRU) and a
    /// [`PrefetchGroup`](crate::PrefetchGroup) worker (a decoded-file cache shared
    /// across workers). Decoding a file is deterministic, so which source fed it
    /// cannot change the result.
    pub(crate) fn sample_from(
        &self,
        t: OffsetDateTime,
        select: &Selection,
        files: &mut dyn FileSource,
    ) -> Result<NativeDataset> {
        match self.cadence()? {
            None => {
                let ds = files.file(self, OffsetDateTime::UNIX_EPOCH, select)?;
                let singleton = self.static_time_dim(&ds, select)?.map(str::to_owned);
                let mut ds = Arc::try_unwrap(ds).unwrap_or_else(|shared| (*shared).clone());
                if let Some(dim) = singleton {
                    for field in ds.variables.values_mut().filter(|f| f.dims.contains(&dim)) {
                        *field = select_record(field, &dim, 0)?;
                    }
                }
                Ok(ds)
            }
            Some(cadence) => self.sample_anchor(&cadence, cadence.anchor(t), select, files),
        }
    }

    fn static_time_dim<'a>(
        &self,
        ds: &'a NativeDataset,
        select: &Selection,
    ) -> Result<Option<&'a str>> {
        let &[dim] = time_dims(ds).as_slice() else {
            return Ok(None);
        };
        let fields = ds.variables.iter().filter_map(|(name, field)| {
            let axis = field.dims.iter().position(|d| d == dim)?;
            Some((name, field, axis))
        });
        if fields
            .clone()
            .any(|(_, field, axis)| field.shape[axis] != 1)
        {
            return Ok(None);
        }
        // Zarr positional selection can turn a longer record axis into a
        // singleton. Check its full shape through metadata, without fetching
        // the remaining records. NetCDF refuses a subset of a time axis.
        if let Selection::Orthogonal(axes) = select {
            if self.store_backed() {
                for (name, field, axis) in fields {
                    if axes.len() == field.dims.len()
                        && !matches!(axes[axis], AxisSelect::All)
                        && self
                            .array_shape(name)?
                            .and_then(|shape| shape.get(axis).copied())
                            != Some(1)
                    {
                        return Ok(None);
                    }
                }
            }
        }
        Ok(Some(dim))
    }

    /// The DISCRETE sample at cadence anchor `anchor`: the at-or-before record
    /// with `time_dim` dropped and the covering file's coordinates, or for
    /// `records_per_sample = 2` the bracket ([`sample_bracket`](Self::sample_bracket)).
    fn sample_anchor(
        &self,
        cadence: &Cadence,
        anchor: OffsetDateTime,
        select: &Selection,
        files: &mut dyn FileSource,
    ) -> Result<NativeDataset> {
        if cadence.bracket() {
            return self.sample_bracket(cadence, anchor, select, files);
        }
        let temporal = &cadence.temporal;
        let file_anchor = temporal.file_anchor(anchor);
        let file = files.file(self, file_anchor, select)?;
        let time_dim = self
            .file_time_dim(temporal, &file)?
            .ok_or_else(|| self.record_dim_error("no time dimension found"))?;
        let rec = file_record(
            self.axis_memo
                .record_index(&file, temporal, time_dim, anchor, file_anchor),
            file_anchor,
        )?;
        Ok(NativeDataset {
            variables: slice_record_buffers(&file, time_dim, rec)?,
            coords: file.coords.clone(),
        })
    }

    /// The `records_per_sample = 2` sample: the records of `anchor` and of the
    /// next anchor (floor + successor), retaining `time_dim` at length 2, plus a
    /// canonical 2-element epoch-seconds `time` coordinate. Handles the
    /// cross-file successor and the end-of-data clamp (a degenerate `[last, last]` bracket with equal
    /// timestamps). A successor file that cannot be read is an error, never a clamp.
    fn sample_bracket(
        &self,
        cadence: &Cadence,
        anchor: OffsetDateTime,
        select: &Selection,
        files: &mut dyn FileSource,
    ) -> Result<NativeDataset> {
        let temporal = &cadence.temporal;

        // rec0 = the floor (at-or-before) record in file0, as the single path does:
        // by the file's own time axis when it decodes (spec/esm-sources.md §2.5).
        let file0_anchor = temporal.file_anchor(anchor);
        let file0 = files.file(self, file0_anchor, select)?;
        let dim0 = self
            .file_time_dim(temporal, &file0)?
            .ok_or_else(|| self.record_dim_error("no time dimension found"))?;
        let rec0 = file_record(
            self.axis_memo
                .record_index(&file0, temporal, dim0, anchor, file0_anchor),
            file0_anchor,
        )?;

        // Successor rec1: the record of the next anchor, found the same way, in
        // the file covering it — so its record and its time agree even in a file
        // with a gap or an unsorted axis. None => no reachable successor (end
        // clamp): degenerate [rec0, rec0].
        let next_anchor = temporal.next_record_anchor(anchor);
        let has_succ = temporal.end.is_none_or(|end| next_anchor < end);
        let mut succ = None;
        if has_succ {
            let next_file_anchor = temporal.file_anchor(next_anchor);
            // The successor's file is declared (its anchor is before `end`), so
            // one that is absent or unreadable is a read failure, raised — never
            // an end of data. Holding the floor record there would hand the
            // consumer a constant field it cannot tell from real data
            // (esm-spec §8.2.1).
            let file1 = if next_file_anchor == file0_anchor {
                file0.clone()
            } else {
                files.file(self, next_file_anchor, select)?
            };
            let dim1 = self.file_time_dim(temporal, &file1)?;
            if next_file_anchor != file0_anchor {
                for (name, field) in &file0.variables {
                    if !field.dims.iter().any(|d| d == dim0) {
                        continue;
                    }
                    // Check for missing fields even when there is no inferred
                    // successor axis and the bracket will hold the floor record.
                    let has_field = file1
                        .variables
                        .get(name)
                        .is_some_and(|f| dim1.is_none_or(|dim| f.dims.iter().any(|d| d == dim)));
                    if !has_field {
                        return Err(Error::Format {
                            format: self.loader.format.clone(),
                            detail: format!(
                                "source '{}': variable {name:?} is missing from the file of the \
                                 bracket successor or lacks its record dimension",
                                self.loader.name
                            ),
                        });
                    }
                }
            }
            if let Some(dim1) = dim1 {
                let r1 = file_record(
                    self.axis_memo.record_index(
                        &file1,
                        temporal,
                        dim1,
                        next_anchor,
                        next_file_anchor,
                    ),
                    next_file_anchor,
                );
                if let Some(r1) = r1
                    .ok()
                    .filter(|&r| axis_len(&file1, dim1).is_some_and(|n| r < n))
                {
                    succ = Some((dim1.to_owned(), file1, r1));
                }
            }
        }
        let (dim1, file1, rec1, t1_epoch) = match &succ {
            Some((dim, file, rec)) => (dim.as_str(), file, *rec, self.loader.seconds(next_anchor)),
            // Degenerate bracket: hold the last record, equal timestamps.
            None => (dim0, &file0, rec0, self.loader.seconds(anchor)),
        };
        let t0_epoch = self.loader.seconds(anchor);

        // Keep the advertised sample axis name when the source leaves the
        // on-disk name implicit (e.g. WRF's `Time` becomes `time`).
        let time_dim = temporal.time_dim.as_str();
        if dim0 != time_dim && axis_len(&file0, time_dim).is_some() {
            return Err(self.record_dim_error(format!(
                "cannot use {time_dim:?} for a bracket over {dim0:?}: the file already has a {time_dim:?} dimension"
            )));
        }

        // Stack rec0 (file0) and rec1 (successor file) along the leading time axis.
        let mut variables = HashMap::with_capacity(file0.variables.len());
        for (name, field) in &file0.variables {
            let stacked = if field.dims.iter().any(|d| d == dim0) {
                let a = select_record(field, dim0, rec0)?;
                let b = select_record(&file1.variables[name], dim1, rec1)?;
                stack_two_records(a, b, time_dim)?
            } else {
                field.clone() // non-temporal variables pass through whole
            };
            variables.insert(name.clone(), stacked);
        }
        // Carry file0's coords, but replace the time coord with the 2-element
        // bracket timestamps, in seconds from the time origin (the seam the ESS
        // adapter reads).
        let mut coords = file0.coords.clone();
        coords.remove(dim0);
        coords.insert(
            time_dim.to_string(),
            Coord {
                field: NativeField {
                    dtype: DType::Float64,
                    dims: vec![time_dim.to_string()],
                    shape: vec![2],
                    data: ArrayData::F64(vec![t0_epoch, t1_epoch]),
                    fill_value: None,
                },
                units: Some(self.loader.time_units()),
                calendar: Some("standard".to_string()),
            },
        );
        Ok(NativeDataset { variables, coords })
    }

    /// The on-disk dimension for this file, which may differ from the axis
    /// name advertised to a two-record consumer before any file is opened.
    /// A successor without an inferred axis has no records to contribute.
    fn file_time_dim<'a>(
        &self,
        temporal: &'a SourceTemporal,
        file: &'a NativeDataset,
    ) -> Result<Option<&'a str>> {
        if !temporal.infer_time_dim() {
            return Ok(Some(&temporal.time_dim));
        }
        match time_dims(file).as_slice() {
            [dim] => Ok(Some(dim)),
            [] => Ok(None),
            dims => Err(self.record_dim_error(format!("ambiguous time dimensions {dims:?}"))),
        }
    }

    fn record_dim_error(&self, detail: impl std::fmt::Display) -> Error {
        Error::Format {
            format: self.loader.format.clone(),
            detail: format!(
                "source '{}': {detail}; set temporal.time_variable to the file's record dimension",
                self.loader.name
            ),
        }
    }

    /// [`with_window`](Self::with_window)'s preconditions for one window, all
    /// decidable before any I/O.
    fn check_window(&self, w: &Selection) -> Result<()> {
        let refuse = |detail: String| Error::Format {
            format: self.loader.format.clone(),
            detail,
        };
        if !matches!(self.loader.select, Selection::All) {
            return Err(refuse(format!(
                "loader '{}' already bakes a select, and two windows do not compose; \
                 window the provider that has none",
                self.loader.name
            )));
        }
        if !self.reader.supports_selection() {
            return Err(refuse(format!(
                "reader for format '{}' does not support select/pushdown, so a \
                 window cannot be bound to loader '{}'",
                self.loader.format, self.loader.name
            )));
        }
        let Selection::Named(named) = w else {
            return Err(refuse(format!(
                "a window is a NAMED-dimension select (a DimWindow / \"dims\"), got \
                 {w:?}: a positional select cannot be applied by name, nor checked \
                 against loader '{}''s time_dim without opening the file",
                self.loader.name
            )));
        };
        if let Some(temporal) = &self.loader.temporal {
            if let Some(dim) = named.keys().find(|d| {
                *d == &temporal.time_dim
                    || (temporal.infer_time_dim() && d.eq_ignore_ascii_case("time"))
            }) {
                return Err(refuse(format!(
                    "the window names '{}', loader '{}''s time_dim: records are the \
                     Provider's (it owns the cadence), so a window never names the \
                     record axis",
                    dim, self.loader.name
                )));
            }
        }
        Ok(())
    }

    /// Check every window and compute their bounding union by name — what
    /// [`sample_windows_at`](Self::sample_windows_at) reads once and slices back.
    ///
    /// Every dimension any window names appears in the union, as the sorted
    /// distinct union of the windows' indices when ALL of them narrow it and as
    /// [`AxisSelect::All`] otherwise. Keeping the `All` entries (rather than
    /// leaving the dimension unnamed) is what makes the union read refuse a
    /// dimension no field carries even when only one window named it — exactly
    /// the error that window's own read would raise.
    pub(crate) fn plan_windows(&self, windows: &[Selection]) -> Result<WindowPlan> {
        for w in windows {
            self.check_window(w)?;
        }
        let named: Vec<&BTreeMap<String, AxisSelect>> = windows
            .iter()
            .map(|w| match w {
                Selection::Named(m) => m,
                _ => unreachable!("check_window refuses every non-named window"),
            })
            .collect();
        let dims: BTreeSet<&String> = named.iter().flat_map(|m| m.keys()).collect();
        let mut union = BTreeMap::new();
        for dim in dims {
            let mut acc: Option<BTreeSet<usize>> = Some(BTreeSet::new());
            for m in &named {
                let narrowed = match m.get(dim) {
                    Some(axis) => axis.unbounded_indices(&self.loader.format)?,
                    None => None,
                };
                match (narrowed, acc.as_mut()) {
                    (Some(idx), Some(set)) => set.extend(idx),
                    _ => acc = None,
                }
            }
            union.insert(
                dim.clone(),
                match acc {
                    Some(set) => AxisSelect::Indices(set.into_iter().collect()),
                    None => AxisSelect::All,
                },
            );
        }
        Ok(WindowPlan {
            windows: windows.to_vec(),
            union: Selection::Named(union),
        })
    }

    /// The windows of `plan` at `t`, the union's files drawn from `files`.
    pub(crate) fn sample_windows_from(
        &self,
        t: OffsetDateTime,
        plan: &WindowPlan,
        files: &mut dyn FileSource,
    ) -> Result<Vec<NativeDataset>> {
        if plan.windows.is_empty() {
            return Ok(Vec::new());
        }
        let union = &plan.union;
        let ds = self.sample_from(t, union, files)?;
        plan.windows
            .iter()
            .map(|w| slice_window(&ds, w, union, &self.loader.format))
            .collect()
    }

    /// Whether the loader is DISCRETE (has a cadence).
    pub(crate) fn is_discrete(&self) -> bool {
        self.loader.temporal.is_some()
    }

    /// The baked [`DataSource::select`].
    pub(crate) fn baked_select(&self) -> &Selection {
        &self.loader.select
    }

    /// The cadence anchor `t` snaps to, or `None` for a CONST loader or a
    /// non-positive frequency (which [`refresh_times`](Self::refresh_times)
    /// already turns into an empty schedule).
    pub(crate) fn cadence_anchor(&self, t: OffsetDateTime) -> Option<OffsetDateTime> {
        let temporal = self.loader.temporal.as_ref()?;
        let freq = temporal.frequency;
        freq.is_positive().then(|| freq.floor(temporal.start, t))
    }

    /// The files a sample at `t` reads — the covering file and, for a bracket
    /// whose successor may sit across a seam, the next one — for a disk-cache
    /// warm-up that decodes nothing. Empty for a store-backed loader, whose
    /// objects are known only once a decode resolves the chunk keys. Best-effort:
    /// an unresolvable URL is simply left out (the decode raises the real error).
    pub(crate) fn warm_files(&self, t: OffsetDateTime) -> Vec<FileRef> {
        if self.reader.store_backed() {
            return Vec::new();
        }
        let Ok(Some(cadence)) = self.cadence() else {
            return self
                .resolve(OffsetDateTime::UNIX_EPOCH)
                .into_iter()
                .collect();
        };
        let temporal = &cadence.temporal;
        let anchor = cadence.anchor(t);
        let mut anchors = vec![temporal.file_anchor(anchor)];
        if cadence.bracket() {
            let next = temporal.next_record_anchor(anchor);
            let next_file = temporal.file_anchor(next);
            if temporal.end.is_none_or(|end| next < end) && next_file != anchors[0] {
                anchors.push(next_file);
            }
        }
        anchors
            .into_iter()
            .filter_map(|a| self.resolve(a).ok())
            .collect()
    }

    /// Fetch (or reuse) `file` into the disk cache, decoding nothing.
    pub(crate) fn warm(&self, file: &FileRef) -> Result<()> {
        self.fetch_blob(file).map(|_| ())
    }
}

/// [`SourceTemporal::record_in_file`] as an index, or the error for a record
/// before its file (a negative index is never wrapped into a huge one).
fn file_record(rec: i64, file_anchor: OffsetDateTime) -> Result<usize> {
    usize::try_from(rec).map_err(|_| Error::Format {
        format: "cadence".to_string(),
        detail: format!("record {rec} of the file anchored at {file_anchor} precedes it"),
    })
}

/// The validated cadence of a DISCRETE loader (see [`Provider::cadence`]).
struct Cadence {
    temporal: SourceTemporal,
}

impl Cadence {
    /// The cadence anchor `t` snaps down to.
    fn anchor(&self, t: OffsetDateTime) -> OffsetDateTime {
        self.temporal.frequency.floor(self.temporal.start, t)
    }

    /// `records_per_sample = 2`: a sample is a two-record bracket.
    fn bracket(&self) -> bool {
        self.temporal.records_per_sample == Some(2)
    }
}

/// Where the sampler ([`Provider::sample_from`]) gets the decoded file covering a
/// file anchor. The sampler is one function; what varies between
/// [`Provider::sample_at`], [`Provider::refresh`] and a prefetch worker is only
/// whether a decoded file is reused and with whom it is shared.
pub(crate) trait FileSource {
    /// The whole decoded file covering `file_anchor`, read under `select`.
    fn file(
        &mut self,
        provider: &Provider,
        file_anchor: OffsetDateTime,
        select: &Selection,
    ) -> Result<Arc<NativeDataset>>;
}

/// No reuse: every request is a fresh fetch + decode. What
/// [`Provider::sample_at`] uses, so it holds no state at all.
pub(crate) struct FreshFiles;

impl FileSource for FreshFiles {
    fn file(
        &mut self,
        provider: &Provider,
        file_anchor: OffsetDateTime,
        select: &Selection,
    ) -> Result<Arc<NativeDataset>> {
        provider.read_file_at(file_anchor, select).map(Arc::new)
    }
}

/// The Provider's own decoded-file LRU, lent to the sampler by
/// [`Provider::refresh`]; on a hit the entry moves to the tail (most recently
/// used), so a file-period seam decodes each adjacent file at most once.
///
/// **Why this Provider does not push its records into the decode.** The
/// netcdf reader honours a [`Records`](crate::Records) pushdown in every
/// track (`spec/registries.md` §2.1) and the Julia Provider uses it, because
/// that one keeps no decoded-file buffer and chooses its records inside the
/// reader's one open: there a whole-file decode per sample is pure waste. Here this LRU
/// IS the optimisation — one whole-file decode amortised over every tick in
/// the file — so pushing down would replace one decode per FILE with one per
/// TICK. Measured on this reader (release build, warm page cache): an
/// A1-shaped file (24 records, 47 2-D variables) decodes whole in 37.7 ms,
/// i.e. 1.57 ms per tick, against 8.3 ms for a narrowed 2-record decode —
/// 5.3x worse per tick; an A3dyn-shaped file (8 records, 6 3-D variables)
/// 104.0 ms whole = 13.0 ms per tick against 29.5 ms narrowed, 2.3x worse.
/// The narrowed decode is genuinely 3.5–4.6x cheaper *per decode*, which is
/// exactly why it is worth having on the reader and not worth wiring in
/// front of a buffer that already avoids most of them. A caller that wants it
/// calls [`Reader::read_native_records`](crate::Reader::read_native_records)
/// directly; a track is not made slower for symmetry.
struct LruFiles<'a> {
    files: &'a mut Vec<(OffsetDateTime, Arc<NativeDataset>)>,
    cap: usize,
}

impl FileSource for LruFiles<'_> {
    fn file(
        &mut self,
        provider: &Provider,
        file_anchor: OffsetDateTime,
        select: &Selection,
    ) -> Result<Arc<NativeDataset>> {
        if let Some(pos) = self.files.iter().position(|(a, _)| *a == file_anchor) {
            let entry = self.files.remove(pos);
            let ds = entry.1.clone();
            self.files.push(entry);
            return Ok(ds);
        }
        let ds = Arc::new(provider.read_file_at(file_anchor, select)?);
        self.files.push((file_anchor, ds.clone()));
        while self.files.len() > self.cap {
            self.files.remove(0); // evict the least-recently-used
        }
        Ok(ds)
    }
}

/// [`Provider::plan_windows`]'s result: the windows, and the by-name union they
/// are read through.
pub(crate) struct WindowPlan {
    windows: Vec<Selection>,
    union: Selection,
}

/// Window `w` gathered back out of `ds`, a decode under the by-name `union`.
///
/// Along a dimension the union narrowed, the window's indices are a subset of the
/// union's sorted list, so each is found by position. Along a dimension the
/// union left whole, the decoded axis IS the file axis and the window's indices
/// are its positions — bounds-checked here against that length, since the union
/// read never saw them (it is exactly the check the window's own read makes, in
/// its words).
fn slice_window(
    ds: &NativeDataset,
    w: &Selection,
    union: &Selection,
    format: &str,
) -> Result<NativeDataset> {
    let (Selection::Named(window), Selection::Named(union)) = (w, union) else {
        return Ok(ds.clone()); // `Selection::All`: the whole union, which is everything
    };
    let mut picks: HashMap<String, Vec<usize>> = HashMap::new();
    for (dim, axis) in window {
        let Some(wanted) = axis.unbounded_indices(format)? else {
            continue;
        };
        let positions = match union.get(dim) {
            Some(AxisSelect::Indices(held)) => wanted
                .iter()
                .map(|g| {
                    held.binary_search(g)
                        .expect("the union holds every window index")
                })
                .collect(),
            _ => match axis_len(ds, dim) {
                Some(len) if !is_time_dim(ds, dim) => axis.resolve_in(len, format)?,
                // The union read this dimension whole for some OTHER window, so
                // the reader never refused this window's subset of a time axis:
                // refuse it here, even if sampling already dropped or renamed
                // the file's record axis.
                _ => {
                    return Err(Error::Format {
                        format: format.to_string(),
                        detail: format!(
                            "select asks for a subset of the time dimension '{dim}'; record \
                             selection is the Provider's, not the reader's — a time \
                             dimension may only be \"all\""
                        ),
                    })
                }
            },
        };
        picks.insert(dim.clone(), positions);
    }
    Ok(ds.take_by_name(&picks))
}

/// Is `dim` protected from spatial selection by the readers' time-axis rules?
fn is_time_dim(ds: &NativeDataset, dim: &str) -> bool {
    dim.eq_ignore_ascii_case("time") || has_cf_time_coord(ds, dim)
}

fn has_cf_time_coord(ds: &NativeDataset, dim: &str) -> bool {
    ds.coords
        .get(dim)
        .and_then(|c| c.units.as_deref())
        .is_some_and(is_cf_time_units)
}

/// Rank dimensions carried by the projected data: CF coordinates first, then
/// names matching `time` in any case.
fn time_dims(ds: &NativeDataset) -> Vec<&str> {
    let dims: BTreeSet<&str> = ds
        .variables
        .values()
        .flat_map(|f| f.dims.iter().map(String::as_str))
        .filter(|d| is_time_dim(ds, d))
        .collect();
    let cf: Vec<_> = dims
        .iter()
        .copied()
        .filter(|d| has_cf_time_coord(ds, d))
        .collect();
    if cf.is_empty() {
        dims.into_iter().collect()
    } else {
        cf
    }
}

/// The length of `dim` in the first field (variable or coordinate) carrying it.
fn axis_len(ds: &NativeDataset, dim: &str) -> Option<usize> {
    ds.variables
        .values()
        .chain(ds.coords.values().map(|c| &c.field))
        .find_map(|f| f.dims.iter().position(|d| d == dim).map(|i| f.shape[i]))
}

// `sample_at` takes `&self` so a `PrefetchGroup` can call it from worker threads;
// that is only sound if every piece of a Provider — the cache, the reader, the
// loader — may be shared across threads. Asserted here, at compile time, so a
// field that is not `Sync` breaks the build rather than the prefetcher.
const _: () = {
    fn assert_send_sync<T: Send + Sync>() {}
    let _ = assert_send_sync::<Provider>;
};

/// Slice cadence record `rec` from variables carrying `time_dim`.
fn slice_record_buffers(
    ds: &NativeDataset,
    time_dim: &str,
    rec: usize,
) -> Result<HashMap<String, NativeField>> {
    let mut buffers = HashMap::with_capacity(ds.variables.len());
    for (name, field) in &ds.variables {
        let is_temporal = field.dims.iter().any(|d| d == time_dim);
        let slice = if is_temporal {
            select_record(field, time_dim, rec)?
        } else {
            field.clone()
        };
        buffers.insert(name.clone(), slice);
    }
    Ok(buffers)
}

/// Drop the record dimension, wherever it is stored in the file.
fn select_record(field: &NativeField, dim: &str, rec: usize) -> Result<NativeField> {
    let refuse = |detail: String| Error::Format {
        format: "native".to_string(),
        detail,
    };
    let axis = field.dims.iter().position(|d| d == dim).ok_or_else(|| {
        refuse(format!(
            "field dims {:?} do not carry record dimension {dim:?}",
            field.dims
        ))
    })?;
    if axis == 0 {
        return field.select_leading(rec);
    }
    let len = field.shape[axis];
    if rec >= len {
        return Err(refuse(format!(
            "record index {rec} out of range ({dim} = {len})"
        )));
    }
    let mut record = field.take_by_name(&HashMap::from([(dim.to_string(), vec![rec])]));
    record.dims.remove(axis);
    record.shape.remove(axis);
    Ok(record)
}

/// Stack the floor and successor records along the leading sample axis.
fn stack_two_records(mut a: NativeField, b: NativeField, time_dim: &str) -> Result<NativeField> {
    if a.dims != b.dims || a.shape != b.shape {
        return Err(Error::Format {
            format: "native".to_string(),
            detail: "cannot stack two records with different spatial dimensions".to_string(),
        });
    }
    a.dims.insert(0, time_dim.to_string());
    a.shape.insert(0, 2);
    a.data = concat_array(&a.data, &b.data)?;
    Ok(a)
}

/// Concatenate two same-dtype native arrays end-to-end (used to stack two records
/// into a size-2 leading axis).
fn concat_array(a: &ArrayData, b: &ArrayData) -> Result<ArrayData> {
    Ok(match (a, b) {
        (ArrayData::F64(x), ArrayData::F64(y)) => {
            let mut v = x.clone();
            v.extend_from_slice(y);
            ArrayData::F64(v)
        }
        (ArrayData::I64(x), ArrayData::I64(y)) => {
            let mut v = x.clone();
            v.extend_from_slice(y);
            ArrayData::I64(v)
        }
        (ArrayData::I32(x), ArrayData::I32(y)) => {
            let mut v = x.clone();
            v.extend_from_slice(y);
            ArrayData::I32(v)
        }
        (ArrayData::Str(x), ArrayData::Str(y)) => {
            let mut v = x.clone();
            v.extend_from_slice(y);
            ArrayData::Str(v)
        }
        (ArrayData::Bool(x), ArrayData::Bool(y)) => {
            let mut v = x.clone();
            v.extend_from_slice(y);
            ArrayData::Bool(v)
        }
        _ => {
            return Err(Error::Format {
                format: "native".to_string(),
                detail: "cannot stack bracket records of differing dtypes".to_string(),
            })
        }
    })
}
