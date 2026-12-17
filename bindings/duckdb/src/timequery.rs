//! Reading time cubes (`cell_time_values`): the period filter, file pruning by period and
//! the roll-up in time.
//!
//! Labels of one period type sort in time order as text, and a coarser label is a prefix of
//! the finer labels inside it, so a period range is a plain text range on the `period`
//! column: `period >= from AND period < to`. Data files carry their period bounds (Iceberg
//! manifest metrics) or their period chunk in the file name (partitioned), and are skipped
//! when they cannot hold a period of the range.
//!
//! The `quarter` and `week` labels (`2026-Q4`, `2026-W47`) are not prefixes of the months or
//! days inside them: a coarser label read against such a cube, or a quarter or week label read
//! against a finer cube, is turned into a range of the cube's own labels first.
//!
//! Cubes written with `period_bounds := true` carry `period_start` / `period_end`; cubes written
//! with `vintages := true` keep every vintage of a (cell, period) (`vintage_date`, `ingested_at`,
//! `is_revision`). A read picks one vintage per (cell, period) (`vintage := 'latest'`, the
//! default, or `vintage_as_of := DATE`) unless it asks for `vintage := 'all'`.

use crate::sql::{self, lit, Params, Plan, E};
use crate::timecube::{
    interval, is_extension, label_containing, nest_error, nests, next_label, parse_label, rank,
    rollup_sql, time_rule, Grain, Kind,
};

impl TimeQuery {
    /// Period type of the rows the read returns (after `time_rollup`); None without periods.
    pub fn out_grain(&self) -> Option<Grain> {
        match &self.rollup {
            Some(None) => None,
            Some(Some(g)) => Some(*g),
            None => Some(self.grain),
        }
    }
}
use serde_json::Value as Json;

/// The period type of a time cube manifest; None for cell_values datasets.
pub fn grain_of(manifest: Option<&Json>) -> Result<Option<Grain>, E> {
    let Some(m) = manifest else { return Ok(None) };
    if m.get("dataset_type").and_then(Json::as_str) != Some("cell_time_values") {
        return Ok(None);
    }
    Grain::new(
        m.get("period_type").and_then(Json::as_str).unwrap_or(""),
        m.get("bucket_hours").and_then(Json::as_i64),
    )
    .map(Some)
}

/// The grain of a label written at any period type, from its form (hours as 1-hour buckets).
fn label_grain(label: &str) -> Result<Grain, E> {
    match label.len() {
        4 => Grain::new("year", None),
        7 if label.as_bytes()[5] == b'Q' => Grain::new("quarter", None),
        7 => Grain::new("month", None),
        8 => Grain::new("week", None),
        10 => Grain::new("day", None),
        13 => Grain::new("hour", Some(1)),
        _ => Err(format!(
            "{label:?} is not a period label (YYYY, YYYY-Qn, YYYY-MM, YYYY-Www, YYYY-MM-DD or YYYY-MM-DDTHH)"
        )
        .into()),
    }
}

/// The grain of `label` read against a cube of `cube`: the cube's own grain (with its hour
/// bucket) when the label is of the cube's type.
fn grain_against(label: &str, cube: &Grain) -> Result<Grain, E> {
    let g = label_grain(label)?;
    Ok(if g.kind == cube.kind { *cube } else { g })
}

/// `[from, to)` of a coarser `label` (of grain `g`) as labels of the cube grain `cube`, which
/// nests in `g` exactly (so both ends are period starts of the cube).
fn as_cube_range(label: &str, g: &Grain, cube: &Grain) -> Result<(String, Option<String>), E> {
    let (start, end) = interval(label, g)?;
    let to = interval(&label_containing(end, cube), cube)
        .ok()
        .map(|_| label_containing(end, cube));
    Ok((label_containing(start, cube), to))
}

/// Check a label of any period type (YYYY, YYYY-Qn, YYYY-MM, YYYY-Www, YYYY-MM-DD or YYYY-MM-DDTHH).
pub fn check_any_label(label: &str) -> Result<(), E> {
    parse_label(label, &label_grain(label)?).map(|_| ())
}

/// A half-open period range `[from, to)`; either end may be open.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PeriodRange {
    pub from: Option<String>,
    pub to: Option<String>,
}

impl PeriodRange {
    /// SQL condition on the `period` column.
    pub fn sql(&self, col: &str) -> String {
        let mut c = Vec::new();
        if let Some(f) = &self.from {
            c.push(format!("{col} >= {}", lit(f)));
        }
        if let Some(t) = &self.to {
            c.push(format!("{col} < {}", lit(t)));
        }
        if c.is_empty() {
            "TRUE".into()
        } else {
            c.join(" AND ")
        }
    }

    /// Whether a file whose periods lie in `[lo, hi]` can hold a period of the range.
    pub fn overlaps(&self, lo: &str, hi: &str) -> bool {
        self.to.as_deref().is_none_or(|t| lo < t) && self.from.as_deref().is_none_or(|f| hi >= f)
    }

    /// Whether the chunk of labels starting with `prefix` can hold a period of the range.
    pub fn overlaps_chunk(&self, prefix: &str) -> bool {
        let from_ok = self.from.as_deref().is_none_or(|f| {
            let n = prefix.len().min(f.len());
            prefix >= &f[..n]
        });
        from_ok && self.to.as_deref().is_none_or(|t| prefix < t)
    }
}

/// What a read asks of a time cube: the period range and the roll-up in time.
#[derive(Debug, Clone)]
pub struct TimeQuery {
    pub grain: Grain,
    pub range: Option<PeriodRange>,
    /// Target grain of `time_rollup`; `Some(None)` is `time_rollup := 'all'`.
    pub rollup: Option<Option<Grain>>,
    pub rule: Option<String>,
    /// The cube stores `period_start` / `period_end` (`period_bounds` in the manifest).
    pub bounds: bool,
    /// Which vintages a cube that keeps them (`vintages_kept`) returns; None for other cubes.
    pub vintage: Option<Vintage>,
    /// No period parameter, no stored default and `vintage_as_of`: the read returns the latest
    /// period visible as of that date among the rows it covers (resolved in SQL).
    pub default_visible: bool,
}

/// Vintage selection of a read of a cube that keeps vintages.
#[derive(Debug, Clone, PartialEq)]
pub enum Vintage {
    /// One row per (cell, period): the newest vintage (`vintage := 'latest'`, the default).
    Latest,
    /// Every stored vintage (`vintage := 'all'`).
    All,
    /// One row per (cell, period): the newest vintage with `vintage_date` not after the date.
    AsOf(String),
}

/// Columns a cube with period bounds adds next to `period`.
pub const BOUND_COLUMNS: [&str; 2] = ["period_start", "period_end"];
/// Columns a cube that keeps vintages adds (`vintage_date` is part of the row key).
pub const VINTAGE_COLUMNS: [&str; 3] = ["vintage_date", "ingested_at", "is_revision"];

/// Whether a time cube manifest says its rows carry `period_start` / `period_end`.
pub fn has_bounds(manifest: Option<&Json>) -> bool {
    manifest
        .and_then(|m| m.get("period_bounds"))
        .and_then(Json::as_bool)
        == Some(true)
}

/// Whether a time cube manifest says the cube keeps vintages (`vintages_kept`).
pub fn keeps_vintages(manifest: Option<&Json>) -> bool {
    manifest
        .and_then(|m| m.get("vintages_kept"))
        .and_then(Json::as_bool)
        == Some(true)
}

/// A `YYYY-MM-DD` date (as `vintage_date` / `vintage_as_of` take it), checked.
pub fn check_date(name: &str, text: &str) -> Result<String, E> {
    let t = text.trim();
    parse_label(t, &Grain::new("day", None)?)
        .map_err(|_| format!("{name} must be a date (YYYY-MM-DD); received {text:?}"))?;
    Ok(t.to_string())
}

/// `vintage := 'latest' | 'all'` and `vintage_as_of := DATE` of a read.
fn vintage_params(p: &Params, keeps: bool, static_ok: bool) -> Result<Option<Vintage>, E> {
    let word = p.text("vintage").map(|v| v.trim().to_ascii_lowercase());
    let as_of = p.text("vintage_as_of");
    match word.as_deref() {
        None | Some("latest") | Some("all") => {}
        Some(o) => {
            return Err(format!(
                "vintage must be 'latest' or 'all' (or pass vintage_as_of := DATE); received {o:?}"
            )
            .into())
        }
    }
    if !keeps {
        if as_of.is_some() && !static_ok {
            return Err("vintage_as_of is for time cubes that keep vintages (written with vintages := true)".into());
        }
        return Ok(None);
    }
    Ok(Some(match (word.as_deref(), as_of) {
        (Some("all"), Some(_)) => {
            return Err("pass vintage := 'all' or vintage_as_of, not both".into())
        }
        (Some("all"), None) => Vintage::All,
        (_, Some(d)) => Vintage::AsOf(check_date("vintage_as_of", &d)?),
        _ => Vintage::Latest,
    }))
}

impl TimeQuery {
    /// Whether the rows the read returns have a `period` column.
    pub fn has_period(&self) -> bool {
        !matches!(self.rollup, Some(None))
    }
}

const PARAMS: [&str; 6] = [
    "period",
    "period_from",
    "period_to",
    "time_rollup",
    "time_rule",
    "vintage_as_of",
];

/// The time parameters of a read: `period` (one label, of the dataset's period type or
/// coarser: '2026-02' is every day of February; 'all' for every period), `period_from`
/// (inclusive) and `period_to` (exclusive), `time_rollup` ('year', 'month', 'day', 'hour:N'
/// or 'all') and `time_rule` (one of sum, mean, min, max, or `{column: rule}`).
///
/// Without any period parameter and without `time_rollup`, a read of a time cube returns its
/// latest period only (the period before the manifest's exclusive `period_end`), so the same
/// query works on cell values and on a cube and gives one row per cell. `period := 'all'`
/// returns the whole cube; `time_rollup` without a range rolls up the whole cube.
///
/// `static_ok` (several datasets in one query): a dataset without periods ignores them
/// (query_cell_datasets joins it to every period) instead of refusing them. Without period
/// parameters each cube returns its own default period (`default_period`, else the latest).
/// With `time_join := 'asof'` (several datasets) each cube also reads the parameters at its own
/// period type: a finer label selects the period that contains it (`period := '2026-11-19'` is
/// `'2026'` on a yearly cube; `period_from` rounds down, `period_to` up), and a `time_rollup` to
/// a type finer than the cube's leaves the cube as it is.
pub fn parse(p: &Params, manifest: Option<&Json>, static_ok: bool) -> Result<Option<TimeQuery>, E> {
    parse_inner(p, manifest, static_ok, false)
}

/// How several datasets in one query join in time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimeJoin {
    /// Time cubes join on (cell, period), equal labels.
    Exact,
    /// The finest cubes join on equal labels; coarser cubes join ASOF.
    Asof,
    /// Every cube reads its own default period (stored `default_period`, else its latest) and
    /// the datasets join on the cell alone: one row per cell.
    Latest,
}

/// The period parameters that select periods; with any of them the default join is `exact`.
const PERIOD_SELECTORS: [&str; 4] = ["period", "period_from", "period_to", "time_rollup"];

/// `time_join := 'latest' | 'exact' | 'asof'`. Default: `'latest'` when the query passes no
/// period parameter (`period`, `period_from`, `period_to`, `time_rollup`), else `'exact'`.
/// `'latest'` with a period parameter is refused (it would read one period of each cube, which
/// `'exact'` or `'asof'` already do).
pub fn time_join(p: &Params) -> Result<TimeJoin, E> {
    let selects = PERIOD_SELECTORS.iter().any(|k| p.get(k).is_some());
    match p
        .text("time_join")
        .map(|t| t.to_ascii_lowercase())
        .as_deref()
    {
        None if selects => Ok(TimeJoin::Exact),
        None => Ok(TimeJoin::Latest),
        Some("exact") => Ok(TimeJoin::Exact),
        Some("asof") => Ok(TimeJoin::Asof),
        Some("latest") if selects => Err(
            "time_join := 'latest' reads each cube's own default period: drop period, period_from, period_to and time_rollup, or use time_join := 'exact' or 'asof'"
                .into(),
        ),
        Some("latest") => Ok(TimeJoin::Latest),
        Some(o) => Err(
            format!("time_join must be 'latest', 'exact' or 'asof'; received {o:?}").into(),
        ),
    }
}

/// `time_join := 'asof'`.
pub fn asof_join(p: &Params) -> Result<bool, E> {
    Ok(time_join(p)? == TimeJoin::Asof)
}

/// The cube's stored default period (`default_period` in the manifest), checked.
pub fn stored_default(manifest: Option<&Json>) -> Option<String> {
    manifest?
        .get("default_period")?
        .as_str()
        .map(str::to_string)
}

/// The period a read without period parameters returns: the stored `default_period`, else the
/// latest period. None for datasets without periods (or without a declared range).
pub fn resolved_default(manifest: Option<&Json>) -> Result<Option<String>, E> {
    let Some(grain) = grain_of(manifest)? else {
        return Ok(None);
    };
    if let Some(d) = stored_default(manifest) {
        return Ok(Some(d));
    }
    Ok(latest_period(manifest, &grain)?.and_then(|r| r.from))
}

/// Check a `default_period` for a cube of `grain` declared over `[start, end)`.
pub fn check_default(
    label: &str,
    grain: &Grain,
    start: Option<&str>,
    end: Option<&str>,
) -> Result<(), E> {
    parse_label(label, grain).map_err(|e| format!("default_period: {e}"))?;
    if start.is_some_and(|s| label < s) || end.is_some_and(|e| label >= e) {
        return Err(format!(
            "default_period {label:?} is outside the cube's range [{}, {})",
            start.unwrap_or(""),
            end.unwrap_or("")
        )
        .into());
    }
    Ok(())
}

/// The period type of a cube's rows after this read's `time_rollup` (several datasets: a cube
/// coarser than the target stays as it is); None without periods.
pub fn out_grain(p: &Params, manifest: Option<&Json>) -> Result<Option<Grain>, E> {
    let Some(grain) = grain_of(manifest)? else {
        return Ok(None);
    };
    Ok(match p.text("time_rollup") {
        None => Some(grain),
        Some(t) if t.eq_ignore_ascii_case("all") => None,
        Some(t) => {
            let to = Grain::parse(&t, None)?;
            if nests(&grain, &to) {
                Some(to)
            } else {
                Some(grain)
            }
        }
    })
}

/// `parse`, and for a cube that joins a finer one ASOF (`asof`, several datasets): the range
/// starts one period earlier, so a row after the cube's last selected period still finds the
/// latest one before it (a 2026 day takes the 2025 value of a yearly cube that has no 2026).
pub fn parse_with(
    p: &Params,
    manifest: Option<&Json>,
    static_ok: bool,
    coarsen: bool,
    asof: bool,
) -> Result<Option<TimeQuery>, E> {
    let mut q = parse_inner(p, manifest, static_ok, coarsen)?;
    if let Some(t) = q.as_mut().filter(|_| asof) {
        if let Some(r) = t.range.as_mut() {
            if let Some(f) = r.from.clone() {
                let g = grain_against(&f, &t.grain)?;
                let (start, _) = interval(&f, &g)?;
                let prev = start - 1;
                if prev > 0 {
                    r.from = Some(label_containing(prev, &g));
                }
            }
        }
    }
    Ok(q)
}

fn parse_inner(
    p: &Params,
    manifest: Option<&Json>,
    static_ok: bool,
    coarsen_labels: bool,
) -> Result<Option<TimeQuery>, E> {
    let all_periods = p
        .text("period")
        .is_some_and(|l| l.eq_ignore_ascii_case("all"));
    let Some(grain) = grain_of(manifest)? else {
        // `period := 'all'` and `vintage := ...` are valid on any dataset (internal whole-table
        // reads use them).
        let given = PARAMS
            .iter()
            .find(|k| p.get(k).is_some() && !(**k == "period" && all_periods));
        if let Some(k) = given.filter(|_| !static_ok) {
            return Err(format!(
                "{k} is for time cubes (cell_time_values); this dataset has no periods"
            )
            .into());
        }
        vintage_params(p, false, true)?;
        return Ok(None);
    };
    let vintage = vintage_params(p, keeps_vintages(manifest), static_ok)?;
    // Several datasets: a label finer than this cube's periods becomes the period holding it
    // (`up`: the period after it unless the label starts a period, for exclusive ends).
    let coarsen = |label: Option<String>, up: bool| -> Result<Option<String>, E> {
        let Some(l) = label else { return Ok(None) };
        if !coarsen_labels || l.eq_ignore_ascii_case("all") {
            return Ok(Some(l));
        }
        let g = label_grain(&l)?;
        // A label of the cube's type (hour labels: of its bucket) or of a longer type is kept.
        if (g.kind == grain.kind && (g.kind != Kind::Hour || g == grain)) || rank(&g) > rank(&grain)
        {
            return Ok(Some(l));
        }
        let start = parse_label(&l, &g)?;
        let floor = label_containing(start, &grain);
        if up && parse_label(&floor, &grain)? != start {
            return Ok(Some(next_label(&floor, &grain)?));
        }
        Ok(Some(floor))
    };
    let (period, period_from, period_to) = (
        coarsen(p.text("period"), false)?,
        coarsen(p.text("period_from"), false)?,
        coarsen(p.text("period_to"), true)?,
    );
    let check = |name: &str, label: &str| -> Result<Grain, E> {
        // A label of the dataset's own type must be one of its periods (hour buckets).
        let g = grain_against(label, &grain).map_err(|e| format!("{name}: {e}"))?;
        if g != grain && nests(&g, &grain) {
            return Err(format!(
                "{name} {label:?} is finer than the dataset's {} periods",
                grain.spec()
            )
            .into());
        }
        if g != grain && !nests(&grain, &g) {
            // Name the week first: "week periods do not nest in month periods".
            let (f, k) = if g.kind == Kind::Week {
                (&g, &grain)
            } else {
                (&grain, &g)
            };
            return Err(format!(
                "{name} {label:?}: {}; select the cube's {} periods with {} labels",
                nest_error(f, k),
                grain.spec(),
                grain.name()
            )
            .into());
        }
        parse_label(label, &g).map_err(|e| format!("{name}: {e}"))?;
        Ok(g)
    };
    // Quarter and week labels are no prefixes: a coarser label becomes a range of cube labels.
    let convert = |g: &Grain| g != &grain && (is_extension(g) || is_extension(&grain));
    let range = match (period, period_from, period_to) {
        (Some(_), Some(_), _) | (Some(_), _, Some(_)) => {
            return Err("pass period, or period_from / period_to, not both".into())
        }
        (Some(_), None, None) if all_periods => None,
        (Some(l), None, None) => {
            let g = check("period", &l)?;
            if convert(&g) {
                let (from, to) = as_cube_range(&l, &g, &grain)?;
                Some(PeriodRange {
                    from: Some(from),
                    to,
                })
            } else {
                Some(PeriodRange {
                    to: next_label(&l, &g).ok(),
                    from: Some(l),
                })
            }
        }
        (None, mut from, mut to) => {
            if let Some(f) = from.clone() {
                let g = check("period_from", &f)?;
                if convert(&g) {
                    from = Some(as_cube_range(&f, &g, &grain)?.0);
                }
            }
            if let Some(t) = to.clone() {
                let g = check("period_to", &t)?;
                if convert(&g) {
                    to = Some(as_cube_range(&t, &g, &grain)?.0);
                }
            }
            if let (Some(f), Some(t)) = (&from, &to) {
                if f >= t {
                    return Err(format!(
                        "period_from {f} must be before period_to {t} (the range is half-open)"
                    )
                    .into());
                }
            }
            (from.is_some() || to.is_some()).then_some(PeriodRange { from, to })
        }
    };
    let rollup = match p.text("time_rollup") {
        None => None,
        Some(t) if t.eq_ignore_ascii_case("all") => Some(None),
        Some(t) => {
            let to = Grain::parse(&t, None)?;
            if coarsen_labels && !nests(&grain, &to) && nests(&to, &grain) {
                // Several datasets: a cube already coarser than the target stays as it is.
                None
            } else if !nests(&grain, &to) {
                return Err(format!(
                    "time_rollup {} does not hold whole {} periods ({}): pick a coarser period type that the dataset's periods nest in",
                    to.spec(),
                    grain.spec(),
                    nest_error(&grain, &to)
                )
                .into());
            } else {
                Some(Some(to))
            }
        }
    };
    let rule = p.text("time_rule");
    if rule.is_some() && rollup.is_none() {
        return Err("time_rule needs time_rollup".into());
    }
    if vintage == Some(Vintage::All) && rollup.is_some() {
        return Err("time_rollup needs one vintage per cell and period: use vintage := 'latest' (default) or vintage_as_of, not vintage := 'all'".into());
    }
    // Default, when the read names no period and rolls nothing up: the stored default_period,
    // else the latest period (as of vintage_as_of: the latest one visible on that date).
    let mut default_visible = false;
    let range = match range {
        None if !all_periods && rollup.is_none() => match stored_default(manifest) {
            Some(d) => Some(PeriodRange {
                to: next_label(&d, &grain).ok(),
                from: Some(d),
            }),
            None if matches!(vintage, Some(Vintage::AsOf(_))) => {
                default_visible = true;
                None
            }
            None => latest_period(manifest, &grain)?,
        },
        r => r,
    };
    Ok(Some(TimeQuery {
        grain,
        range,
        rollup,
        rule,
        bounds: has_bounds(manifest),
        vintage,
        default_visible,
    }))
}

/// The cube's latest period as a range `[latest, period_end)`: the period before the manifest's
/// exclusive `period_end` (which the writer keeps at the period after the last one written).
/// None (whole cube) when the manifest has no `period_end`.
pub fn latest_period(manifest: Option<&Json>, grain: &Grain) -> Result<Option<PeriodRange>, E> {
    let Some(end) = manifest
        .and_then(|m| m.get("period_end"))
        .and_then(Json::as_str)
    else {
        return Ok(None);
    };
    let (start, _) = interval(end, grain).map_err(|e| format!("manifest period_end: {e}"))?;
    // The period holding the instant just before period_end.
    let latest = label_containing(start - 1, grain);
    Ok(Some(PeriodRange {
        from: Some(latest),
        to: Some(end.to_string()),
    }))
}

/// Keep the rows of the period range (`SELECT * FROM (plan) WHERE period ...`), and of a cube
/// that keeps vintages the selected vintage per (cell, period).
pub fn filter(plan: Plan, q: &TimeQuery) -> Plan {
    let mut conds: Vec<String> = q.range.iter().map(|r| r.sql("period")).collect();
    if let Some(Vintage::AsOf(d)) = &q.vintage {
        conds.push(format!("vintage_date <= DATE {}", lit(d)));
    }
    let pick = matches!(q.vintage, Some(Vintage::Latest | Vintage::AsOf(_)));
    if conds.is_empty() && !pick {
        return plan;
    }
    let cond = if conds.is_empty() {
        "TRUE".to_string()
    } else {
        conds.join(" AND ")
    };
    let visible = q.default_visible;
    let wrap = |inner: &str| {
        // The newest vintage per (cell, period) is picked by a semi join, not a QUALIFY window:
        // DuckDB 1.5.0 fails to bind a QUALIFY when the outer query selects some columns.
        // shortcut: the cube is read twice; upgrade to a QUALIFY once DuckDB 1.5.0 is off the matrix.
        let s = if pick {
            format!(
                "SELECT * FROM ({inner}) WHERE {cond} AND (gid, period, vintage_date) IN \
                 (SELECT gid, period, max(vintage_date) FROM ({inner}) WHERE {cond} GROUP BY gid, period)"
            )
        } else {
            format!("SELECT * FROM ({inner}) WHERE {cond}")
        };
        if visible {
            format!("SELECT * FROM ({s}) QUALIFY period = max(period) OVER ()")
        } else {
            s
        }
    };
    match plan {
        Plan::Query(s) => Plan::Query(wrap(&s)),
        Plan::Typed(s, probe) => Plan::Typed(wrap(&s), probe),
        other => other,
    }
}

/// `time_rollup`: one row per cell and coarser period (or per cell for 'all'). COUNT and
/// TOTAL are summed; MEASUREMENT takes its declared `time_aggregation` (mean, min, max) or
/// `time_rule`; CATEGORICAL cannot be rolled up. Adds `period_count`, the number of dataset
/// periods in each row.
pub fn rollup(
    plan: Plan,
    q: &TimeQuery,
    manifest: Option<&Json>,
    present: Option<&[String]>,
) -> Result<Plan, E> {
    let Some(target) = &q.rollup else {
        return Ok(plan);
    };
    let over = crate::metadata::PerColumn::parse(q.rule.clone(), "time_rule")?;
    let mut names = Vec::new();
    let mut aggs = Vec::new();
    for f in manifest
        .and_then(|m| m.get("value_fields"))
        .and_then(Json::as_array)
        .into_iter()
        .flatten()
    {
        let name = f.get("name").and_then(Json::as_str).unwrap_or("");
        if name.is_empty() || present.is_some_and(|p| !p.iter().any(|c| c == name)) {
            continue;
        }
        let semantics = f.get("semantics").and_then(Json::as_str).unwrap_or("");
        let rule = match over.get(name) {
            Some(r) => match r {
                "sum" | "mean" | "min" | "max" => r.to_string(),
                other => {
                    return Err(format!(
                        "time_rule of {name} must be sum, mean, min or max; received {other:?}"
                    )
                    .into())
                }
            },
            None => time_rule(semantics, f.get("time_aggregation").and_then(Json::as_str))
                .map_err(|e| {
                    format!("column {name}: {e}; pass time_rule := '{{\"{name}\": \"mean\"}}'")
                })?
                .to_string(),
        };
        let c = format!("r.{}", sql::ident(name));
        let expr = match rule.as_str() {
            "sum" => format!("sum({c})"),
            "mean" => format!("CAST(avg({c}) AS DOUBLE)"),
            "min" => format!("min({c})"),
            _ => format!("max({c})"),
        };
        names.push(sql::ident(name));
        aggs.push(format!("{expr} AS {}", sql::ident(name)));
    }
    let has = |c: &str| match present {
        Some(p) => p.iter().any(|x| x == c),
        None => {
            (q.bounds && BOUND_COLUMNS.contains(&c))
                || (q.vintage.is_some() && VINTAGE_COLUMNS.contains(&c))
        }
    };
    let mut period = match target {
        Some(to) => format!("{} AS period, ", rollup_sql("r.period", &q.grain, to)?),
        None => String::new(),
    };
    let mut exclude: Vec<String> = std::iter::once("period".to_string()).chain(names).collect();
    // Period bounds of the rolled-up period (time_rollup 'all': the span of the periods read).
    if has("period_start") && has("period_end") {
        exclude.extend(BOUND_COLUMNS.iter().map(|c| c.to_string()));
        period.push_str(&match target {
            Some(to) => {
                let e = format!(
                    "period_interval({}, {})",
                    rollup_sql("r.period", &q.grain, to)?,
                    lit(&to.spec())
                );
                format!("{e}.start AS period_start, {e}.end AS period_end, ")
            }
            None => "min(r.period_start) AS period_start, max(r.period_end) AS period_end, ".into(),
        });
    }
    // Knowledge time of the rows rolled up: the newest vintage and write, any revision.
    if VINTAGE_COLUMNS.iter().all(|c| has(c)) {
        exclude.extend(VINTAGE_COLUMNS.iter().map(|c| c.to_string()));
        aggs.push("max(r.vintage_date) AS vintage_date".into());
        aggs.push("max(r.ingested_at) AS ingested_at".into());
        aggs.push("bool_or(r.is_revision) AS is_revision".into());
    }
    let order = if target.is_some() {
        "gid, period"
    } else {
        "gid"
    };
    let exclude = exclude.join(", ");
    let aggs = if aggs.is_empty() {
        String::new()
    } else {
        format!("{}, ", aggs.join(", "))
    };
    let wrap = |inner: &str| {
        format!(
            "SELECT r.* EXCLUDE ({exclude}), {period}{aggs}count(*) AS period_count \
             FROM ({inner}) AS r GROUP BY ALL ORDER BY {order}"
        )
    };
    Ok(match plan {
        Plan::Query(s) => Plan::Query(wrap(&s)),
        Plan::Typed(s, probe) => Plan::Typed(wrap(&s), wrap(&probe)),
        other => other,
    })
}

/// time_values(query, period_type := 'day' | 'hour:N' | ..., value_semantics := ...,
///   time_aggregation := ..., period / period_from / period_to, time_rollup, time_rule)
///
/// The time cube reads of read_cell_dataset on any query with a cell (`gid` or `packed_id`),
/// a `period` column and value columns: CSV, Parquet without a manifest, Delta, a database,
/// read_raster(..., period := ...). Every label must be of the period type.
pub fn plan_time_values(p: &Params) -> Result<Plan, E> {
    let query = p.pos_text(0, "query")?;
    let spec = p
        .text("period_type")
        .ok_or("time_values needs period_type := 'day' (or year, month, hour:N)")?;
    let grain = Grain::parse(&spec, p.int("bucket_hours"))?;
    let lease = sql::lease()?;
    let cols: Vec<String> = sql::query_text_on(
        &lease,
        &format!("SELECT column_name FROM (DESCRIBE {query})"),
    )?
    .into_iter()
    .filter_map(|r| r.into_iter().next().flatten())
    .collect();
    if !cols.iter().any(|c| c == "period") {
        return Err("time_values needs a period column".into());
    }
    let has_gid = cols.iter().any(|c| c == "gid");
    if !has_gid && !cols.iter().any(|c| c == "packed_id") {
        return Err("time_values needs a gid or packed_id column".into());
    }
    let semantics =
        crate::metadata::PerColumn::parse(p.text("value_semantics"), "value_semantics")?;
    let aggregation =
        crate::metadata::PerColumn::parse(p.text("time_aggregation"), "time_aggregation")?;
    const KEYS: [&str; 6] = ["gid", "packed_id", "x_idx", "y_idx", "period", "uri"];
    let fields: Vec<Json> = cols
        .iter()
        .filter(|c| !KEYS.contains(&c.as_str()))
        .map(|c| {
            serde_json::json!({
                "name": c,
                "semantics": semantics.get(c).unwrap_or("MEASUREMENT").to_ascii_uppercase(),
                "time_aggregation": aggregation.get(c),
            })
        })
        .collect();
    let manifest = serde_json::json!({
        "dataset_type": "cell_time_values",
        "period_type": grain.name(),
        "bucket_hours": grain.bucket,
        "value_fields": fields,
    });
    let q = parse(p, Some(&manifest), false)?.ok_or("not a time cube")?;
    let check = format!(
        "CASE WHEN period IS NULL OR NOT period_valid(CAST(period AS VARCHAR), {}) \
         THEN error('time_values: ' || coalesce(CAST(period AS VARCHAR), 'NULL') || ' is not a {} label') END",
        lit(&grain.spec()),
        grain.spec()
    );
    let gid = if has_gid {
        String::new()
    } else {
        "packed_to_gid(packed_id) AS gid, ".into()
    };
    let base = format!(
        "SELECT {gid}* REPLACE (CAST(period AS VARCHAR) AS period) FROM ({query}) WHERE {check} IS NULL"
    );
    rollup(filter(Plan::Query(base), &q), &q, Some(&manifest), None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        let r = PeriodRange {
            from: Some("2026-02".into()),
            to: Some("2026-03".into()),
        };
        assert!(r.overlaps("2026-01-30", "2026-02-01"));
        assert!(!r.overlaps("2026-03-01", "2026-03-05"));
        assert!(!r.overlaps("2026-01-01", "2026-01-31"));
        assert!(r.overlaps_chunk("2026-02"));
        assert!(!r.overlaps_chunk("2026-03"));
        assert!(!r.overlaps_chunk("2026-01"));
        assert!(r.overlaps_chunk("2026"));
        let d = PeriodRange {
            from: Some("2026-02-15".into()),
            to: None,
        };
        assert!(
            d.overlaps_chunk("2026-02") && !d.overlaps_chunk("2026-01") && d.overlaps_chunk("2027")
        );
    }

    #[test]
    fn latest_period_is_the_one_before_period_end() {
        let m =
            |end: &str| serde_json::json!({"dataset_type": "cell_time_values", "period_end": end});
        let latest = |end: &str, g: Grain| latest_period(Some(&m(end)), &g).unwrap().unwrap();
        assert_eq!(
            latest("2025", Grain::new("year", None).unwrap())
                .from
                .as_deref(),
            Some("2024")
        );
        assert_eq!(
            latest("2026-01", Grain::new("month", None).unwrap())
                .from
                .as_deref(),
            Some("2025-12")
        );
        assert_eq!(
            latest("2024-03-01", Grain::new("day", None).unwrap())
                .from
                .as_deref(),
            Some("2024-02-29")
        );
        assert_eq!(
            latest("2026-11-19T08", Grain::new("hour", Some(4)).unwrap())
                .from
                .as_deref(),
            Some("2026-11-19T04")
        );
        assert!(latest_period(
            Some(&serde_json::json!({})),
            &Grain::new("year", None).unwrap()
        )
        .unwrap()
        .is_none());
    }
}
