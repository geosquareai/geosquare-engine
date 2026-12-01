//! Rules of the time cube (`cell_time_values`, geosquare-v2 docs/time-cube.md, reference
//! `geosquare_v2.timecube`): one row per (cell, period), one period type per dataset, every
//! label a half-open UTC interval.
//!
//! Labels: `YYYY` (year), `YYYY-Qn` (quarter), `YYYY-MM` (month), `YYYY-Www` (ISO week, Monday
//! 00:00 UTC to the next Monday; the year is the ISO week-year), `YYYY-MM-DD` (day),
//! `YYYY-MM-DDTHH` (hour, the start of a bucket of 1, 2, 3, 4, 6, 8 or 12 hours aligned to 00
//! UTC). Years 0001-9999, real dates only, ASCII digits, no offsets or short forms. Within one
//! period type the labels have a fixed width, so their text order is their time order.
//!
//! `quarter` and `week` are extensions of geosquare-v2 (whose time cube has year, month, day
//! and hour). Nesting is exact only along hour -> day -> month -> quarter -> year and
//! hour -> day -> week: a week does not lie inside one month, quarter or year.

use std::error::Error;

type E = Box<dyn Error>;

pub const BUCKET_HOURS: [u32; 7] = [1, 2, 3, 4, 6, 8, 12];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Year,
    Quarter,
    Month,
    Week,
    Day,
    Hour,
}

/// A period type with its bucket size (hours, only for `hour`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Grain {
    pub kind: Kind,
    pub bucket: Option<u32>,
}

impl Grain {
    pub fn new(period_type: &str, bucket_hours: Option<i64>) -> Result<Grain, E> {
        let kind = match period_type {
            "year" => Kind::Year,
            "quarter" => Kind::Quarter,
            "month" => Kind::Month,
            "week" => Kind::Week,
            "day" => Kind::Day,
            "hour" => Kind::Hour,
            other => {
                return Err(format!(
                    "unknown period_type {other:?} (year, quarter, month, week, day or hour)"
                )
                .into())
            }
        };
        let bucket = match (kind, bucket_hours) {
            (Kind::Hour, Some(b)) if BUCKET_HOURS.contains(&(b as u32)) && b > 0 => Some(b as u32),
            (Kind::Hour, b) => {
                return Err(
                    format!("bucket_hours must be one of {BUCKET_HOURS:?}; received {b:?}").into(),
                )
            }
            (_, Some(_)) => {
                return Err("bucket_hours is only allowed for period_type 'hour'".into())
            }
            (_, None) => None,
        };
        Ok(Grain { kind, bucket })
    }

    /// `period_type` with an optional bucket written in it: `day`, `hour:4`. A bucket given
    /// both ways must agree.
    pub fn parse(spec: &str, bucket_hours: Option<i64>) -> Result<Grain, E> {
        match spec.trim().split_once(':') {
            Some((t, b)) => {
                let b: i64 = b
                    .trim()
                    .parse()
                    .map_err(|_| format!("bad bucket in period type {spec:?} (e.g. 'hour:4')"))?;
                if bucket_hours.is_some_and(|x| x != b) {
                    return Err(format!(
                        "period type {spec:?} and bucket_hours {bucket_hours:?} disagree"
                    )
                    .into());
                }
                Grain::new(t.trim(), Some(b))
            }
            None => Grain::new(spec.trim(), bucket_hours),
        }
    }

    /// `day`, `hour:4`: the form `parse` reads.
    pub fn spec(&self) -> String {
        match self.bucket {
            Some(b) => format!("{}:{b}", self.name()),
            None => self.name().to_string(),
        }
    }

    pub fn name(&self) -> &'static str {
        match self.kind {
            Kind::Year => "year",
            Kind::Quarter => "quarter",
            Kind::Month => "month",
            Kind::Week => "week",
            Kind::Day => "day",
            Kind::Hour => "hour",
        }
    }

    /// Characters of a label of this grain.
    pub fn width(&self) -> usize {
        match self.kind {
            Kind::Year => 4,
            Kind::Quarter => 7,
            Kind::Month => 7,
            Kind::Week => 8,
            Kind::Day => 10,
            Kind::Hour => 13,
        }
    }

    /// Length of a period in seconds when fixed (week, day, hour); None for months, quarters
    /// and years. Weeks start on Mondays, not at multiples of 7 days from 1970-01-01 (a
    /// Thursday): use `label_containing` to align an instant.
    pub(crate) fn fixed_seconds(&self) -> Option<i64> {
        match self.kind {
            Kind::Week => Some(7 * 86_400),
            Kind::Day => Some(86_400),
            Kind::Hour => Some(3_600 * self.bucket.unwrap_or(1) as i64),
            _ => None,
        }
    }
}

/// Days since 1970-01-01 of a civil date (proleptic Gregorian).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Civil date of days since 1970-01-01.
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn days_in_month(y: i64, m: i64) -> i64 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 => 29,
        _ => 28,
    }
}

fn digits(s: &[u8]) -> Option<i64> {
    if s.is_empty() || !s.iter().all(u8::is_ascii_digit) {
        return None;
    }
    Some(s.iter().fold(0i64, |a, c| a * 10 + (c - b'0') as i64))
}

fn bad(label: &str, grain: &Grain, why: &str) -> E {
    format!("{label:?} is not a valid {} label: {why}", grain.name()).into()
}

/// Day of the week of days since 1970-01-01: 0 Monday ... 6 Sunday.
fn weekday(days: i64) -> i64 {
    (days + 3).rem_euclid(7)
}

/// Days since 1970-01-01 of the Monday that starts ISO week 1 of ISO week-year `y` (the week
/// holding 4 January).
fn iso_week1(y: i64) -> i64 {
    let jan4 = days_from_civil(y, 1, 4);
    jan4 - weekday(jan4)
}

/// ISO week-year and week number (1 to 53) of a day.
fn iso_week(days: i64) -> (i64, i64) {
    let thursday = days - weekday(days) + 3;
    let (y, _, _) = civil_from_days(thursday);
    (y, (thursday - iso_week1(y)) / 7 + 1)
}

/// UTC start of a label, in seconds since 1970-01-01.
pub fn parse_label(label: &str, grain: &Grain) -> Result<i64, E> {
    let b = label.as_bytes();
    if b.len() != grain.width() {
        return Err(bad(label, grain, "wrong format"));
    }
    let year = digits(&b[0..4]).ok_or_else(|| bad(label, grain, "wrong format"))?;
    if year < 1 {
        return Err(bad(label, grain, "year 0000 does not exist"));
    }
    match grain.kind {
        Kind::Quarter => {
            if b[4] != b'-' || b[5] != b'Q' {
                return Err(bad(label, grain, "wrong format (YYYY-Qn)"));
            }
            let q = digits(&b[6..7]).ok_or_else(|| bad(label, grain, "wrong format (YYYY-Qn)"))?;
            if !(1..=4).contains(&q) {
                return Err(bad(label, grain, "quarter must be 1 to 4"));
            }
            return Ok(days_from_civil(year, 3 * (q - 1) + 1, 1) * 86_400);
        }
        Kind::Week => {
            if b[4] != b'-' || b[5] != b'W' {
                return Err(bad(label, grain, "wrong format (YYYY-Www, ISO week)"));
            }
            let w = digits(&b[6..8])
                .ok_or_else(|| bad(label, grain, "wrong format (YYYY-Www, ISO week)"))?;
            let weeks = (iso_week1(year + 1) - iso_week1(year)) / 7;
            if w < 1 || w > weeks {
                return Err(bad(
                    label,
                    grain,
                    &format!("ISO week-year {year:04} has weeks 01 to {weeks}"),
                ));
            }
            return Ok((iso_week1(year) + 7 * (w - 1)) * 86_400);
        }
        _ => {}
    }
    let (mut month, mut day, mut hour) = (1, 1, 0);
    if grain.width() >= 7 {
        if b[4] != b'-' {
            return Err(bad(label, grain, "wrong format"));
        }
        month = digits(&b[5..7]).ok_or_else(|| bad(label, grain, "wrong format"))?;
        if !(1..=12).contains(&month) {
            return Err(bad(label, grain, "month must be 01 to 12"));
        }
    }
    if grain.width() >= 10 {
        if b[7] != b'-' {
            return Err(bad(label, grain, "wrong format"));
        }
        day = digits(&b[8..10]).ok_or_else(|| bad(label, grain, "wrong format"))?;
        if day < 1 || day > days_in_month(year, month) {
            return Err(bad(label, grain, "not a real date"));
        }
    }
    if grain.width() == 13 {
        if b[10] != b'T' {
            return Err(bad(label, grain, "wrong format"));
        }
        hour = digits(&b[11..13]).ok_or_else(|| bad(label, grain, "wrong format"))?;
        if hour > 23 {
            return Err(bad(label, grain, "hour must be 00 to 23"));
        }
        let bucket = grain.bucket.unwrap_or(1) as i64;
        if hour % bucket != 0 {
            return Err(bad(
                label,
                grain,
                &format!("hour {hour:02} does not start a {bucket}-hour bucket"),
            ));
        }
    }
    Ok(days_from_civil(year, month, day) * 86_400 + hour * 3_600)
}

/// Label of the period of `grain` that starts at `seconds` (which must be aligned; for every
/// type but hour buckets it is the period holding `seconds`, see `label_containing`).
pub fn label_at(seconds: i64, grain: &Grain) -> String {
    let days = seconds.div_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    let h = seconds.rem_euclid(86_400) / 3_600;
    match grain.kind {
        Kind::Year => format!("{y:04}"),
        Kind::Quarter => format!("{y:04}-Q{}", (m - 1) / 3 + 1),
        Kind::Month => format!("{y:04}-{m:02}"),
        Kind::Week => {
            let (iy, w) = iso_week(days);
            format!("{iy:04}-W{w:02}")
        }
        Kind::Day => format!("{y:04}-{m:02}-{d:02}"),
        Kind::Hour => format!("{y:04}-{m:02}-{d:02}T{h:02}"),
    }
}

/// Label of the period of `grain` that holds the instant `seconds`.
pub fn label_containing(seconds: i64, grain: &Grain) -> String {
    match grain.kind {
        Kind::Hour => {
            let step = 3_600 * grain.bucket.unwrap_or(1) as i64;
            label_at(seconds - seconds.rem_euclid(step), grain)
        }
        _ => label_at(seconds, grain),
    }
}

const LAST_INSTANT: i64 = 253_402_300_800; // 10000-01-01T00:00:00Z

/// `[start, end)` of a label in seconds since 1970-01-01 UTC.
pub fn interval(label: &str, grain: &Grain) -> Result<(i64, i64), E> {
    let start = parse_label(label, grain)?;
    let end = match grain.fixed_seconds() {
        Some(s) => start + s,
        None => {
            let (y, m, _) = civil_from_days(start.div_euclid(86_400));
            let (ny, nm) = match grain.kind {
                Kind::Year => (y + 1, 1),
                Kind::Quarter if m >= 10 => (y + 1, 1),
                Kind::Quarter => (y, m + 3),
                _ if m == 12 => (y + 1, 1),
                _ => (y, m + 1),
            };
            days_from_civil(ny, nm, 1) * 86_400
        }
    };
    if end >= LAST_INSTANT {
        return Err(format!("{label:?} has no exclusive end inside years 0001 to 9999").into());
    }
    Ok((start, end))
}

/// The label after `label` (its exclusive end as a label of the same grain).
pub fn next_label(label: &str, grain: &Grain) -> Result<String, E> {
    let (_, end) = interval(label, grain)?;
    if end >= LAST_INSTANT {
        return Err(format!("{label:?} is the last period before year 10000").into());
    }
    Ok(label_at(end, grain))
}

/// How `left` relates to `right`: equal, contains, contained, overlap or disjoint.
pub fn relation(left: (&str, &Grain), right: (&str, &Grain)) -> Result<&'static str, E> {
    let (a0, a1) = interval(left.0, left.1)?;
    let (b0, b1) = interval(right.0, right.1)?;
    Ok(if (a0, a1) == (b0, b1) {
        "equal"
    } else if a0 <= b0 && b1 <= a1 {
        "contains"
    } else if b0 <= a0 && a1 <= b1 {
        "contained"
    } else if a0 < b1 && b0 < a1 {
        "overlap"
    } else {
        "disjoint"
    })
}

/// Rank of a grain by period length, from short to long (hours by bucket size).
pub(crate) fn rank(g: &Grain) -> u32 {
    match g.kind {
        Kind::Hour => g.bucket.unwrap_or(1),
        Kind::Day => 100,
        Kind::Week => 150,
        Kind::Month => 200,
        Kind::Quarter => 250,
        Kind::Year => 300,
    }
}

/// Whether every period of `fine` lies inside exactly one period of `coarse`: hour buckets in
/// larger multiples, and hour -> day -> month -> quarter -> year, day -> week. A week does not
/// nest in a month, quarter or year (it can straddle their boundaries).
pub fn nests(fine: &Grain, coarse: &Grain) -> bool {
    use Kind::*;
    match (fine.kind, coarse.kind) {
        (Hour, Hour) => coarse
            .bucket
            .unwrap_or(1)
            .is_multiple_of(fine.bucket.unwrap_or(1)),
        (Week, Week) => true,
        (Week, _) => false,
        (Hour | Day, Week) => true,
        (_, Week) => false,
        _ => rank(fine) <= rank(coarse),
    }
}

/// Whether a cube of `fine` periods can take the values of a cube of `coarse` periods in an ASOF
/// join (`time_join := 'asof'`): `fine` nests in `coarse`, or `fine` is a week and `coarse` a
/// longer type (each week takes the latest month, quarter or year starting at or before it).
pub fn asof_nests(fine: &Grain, coarse: &Grain) -> bool {
    nests(fine, coarse) || (fine.kind == Kind::Week && rank(fine) <= rank(coarse))
}

/// Whether `g` is one of the period types added by this engine (`week`, `quarter`), whose
/// labels are not prefixes of the finer labels inside them.
pub fn is_extension(g: &Grain) -> bool {
    matches!(g.kind, Kind::Week | Kind::Quarter)
}

/// Why `fine` does not nest in `coarse`, for error messages.
pub fn nest_error(fine: &Grain, coarse: &Grain) -> String {
    if fine.kind == Kind::Week && matches!(coarse.kind, Kind::Month | Kind::Quarter | Kind::Year) {
        format!(
            "week periods do not nest in {} periods: an ISO week can straddle two {}s",
            coarse.name(),
            coarse.name()
        )
    } else {
        format!(
            "{} periods do not nest in {}{} periods",
            fine.name(),
            coarse.name(),
            coarse
                .bucket
                .map_or(String::new(), |b| format!(" ({b}-hour)"))
        )
    }
}

/// The label of the `to` period that contains `label` (a period of `from`). `to` must be the
/// same grain or a coarser one that nests it (e.g. day -> month, 1-hour -> 4-hour buckets).
pub fn rollup_label(label: &str, from: &Grain, to: &Grain) -> Result<String, E> {
    if !nests(from, to) {
        return Err(nest_error(from, to).into());
    }
    let start = parse_label(label, from)?;
    Ok(match to.kind {
        Kind::Hour | Kind::Week | Kind::Quarter => label_containing(start, to),
        _ => label[..to.width()].to_string(),
    })
}

/// SQL expression giving the `to` label of a `from` label column `col` (no validation; the
/// labels are already valid). Day/month/year are prefixes; hour buckets floor the hour.
pub fn rollup_sql(col: &str, from: &Grain, to: &Grain) -> Result<String, E> {
    if !nests(from, to) {
        return Err(nest_error(from, to).into());
    }
    Ok(match to.kind {
        _ if to.kind == from.kind && to.kind != Kind::Hour => col.to_string(),
        // ISO week of the day (an hour label starts with its day).
        Kind::Week => format!("strftime(CAST(left({col}, 10) AS DATE), '%G-W%V')"),
        // Quarter of the month (month, day and hour labels start with YYYY-MM).
        Kind::Quarter => format!(
            "(left({col}, 4) || '-Q' || CAST((CAST(substr({col}, 6, 2) AS INTEGER) + 2) // 3 AS VARCHAR))"
        ),
        Kind::Hour if to.bucket == from.bucket => col.to_string(),
        Kind::Hour => {
            let b = to.bucket.unwrap_or(1);
            format!(
                "(left({col}, 11) || lpad(CAST((CAST(substr({col}, 12, 2) AS INTEGER) // {b}) * {b} AS VARCHAR), 2, '0'))"
            )
        }
        _ if to.kind == from.kind => col.to_string(),
        _ => format!("left({col}, {})", to.width()),
    })
}

/// The rule for rolling a field up in time: sum for COUNT and TOTAL, the declared mean, min,
/// max or sum for MEASUREMENT (sum: e.g. rainfall, mean in space but summed over days; an
/// extension of geosquare-v2, whose time_rollup takes mean, min or max); CATEGORICAL cannot be
/// rolled up.
pub fn time_rule(semantics: &str, declared: Option<&str>) -> Result<&'static str, E> {
    match semantics.to_ascii_uppercase().as_str() {
        "COUNT" | "TOTAL" => Ok("sum"),
        "MEASUREMENT" => match declared {
            Some("mean") => Ok("mean"),
            Some("min") => Ok("min"),
            Some("max") => Ok("max"),
            Some("sum") => Ok("sum"),
            _ => {
                Err("MEASUREMENT needs a declared time_aggregation of mean, min, max or sum".into())
            }
        },
        other => Err(format!("{other} cannot be rolled up in time").into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn g(t: &str, b: Option<i64>) -> Grain {
        Grain::new(t, b).unwrap()
    }

    #[test]
    fn labels_and_intervals() {
        assert!(parse_label("2024-02-29", &g("day", None)).is_ok());
        assert!(parse_label("2023-02-29", &g("day", None)).is_err());
        assert!(parse_label("2026-11-19T02", &g("hour", Some(4))).is_err());
        assert!(parse_label("2026-11-19T04+07", &g("hour", Some(4))).is_err());
        assert!(parse_label("2026-11-19 04", &g("hour", Some(4))).is_err());
        assert!(Grain::new("day", Some(4)).is_err() && Grain::new("hour", Some(5)).is_err());
        assert!(parse_label("0000", &g("year", None)).is_err());
        let (s, e) = interval("2026-12", &g("month", None)).unwrap();
        assert_eq!(
            (label_at(s, &g("day", None)), label_at(e, &g("day", None))),
            ("2026-12-01".into(), "2027-01-01".into())
        );
        let (s, e) = interval("2026-11-19T04", &g("hour", Some(4))).unwrap();
        assert_eq!(e - s, 4 * 3600);
        assert!(interval("9999", &g("year", None)).is_err());
        assert_eq!(
            next_label("2026-11-30", &g("day", None)).unwrap(),
            "2026-12-01"
        );
        for days in [-1_000_000, -1, 0, 1, 59, 10_957, 2_932_896] {
            let (y, m, d) = civil_from_days(days);
            assert_eq!(days_from_civil(y, m, d), days);
        }
    }

    #[test]
    fn relations_and_rollups() {
        let (y, d, h4) = (g("year", None), g("day", None), g("hour", Some(4)));
        assert_eq!(
            relation(("2026", &y), ("2026-11-19", &d)).unwrap(),
            "contains"
        );
        assert_eq!(
            relation(("2026-11-19T04", &h4), ("2026-11-19", &d)).unwrap(),
            "contained"
        );
        assert_eq!(
            relation(("2026-11-19", &d), ("2026-11-20", &d)).unwrap(),
            "disjoint"
        );
        assert_eq!(
            relation(
                ("2026-11-19T04", &g("hour", Some(4))),
                ("2026-11-19T06", &g("hour", Some(6)))
            )
            .unwrap(),
            "overlap"
        );
        assert_eq!(
            rollup_label("2026-11-19T05", &g("hour", Some(1)), &h4).unwrap(),
            "2026-11-19T04"
        );
        assert_eq!(
            rollup_label("2026-11-19", &d, &g("month", None)).unwrap(),
            "2026-11"
        );
        assert!(rollup_label("2026-11-19T04", &h4, &g("hour", Some(6))).is_err());
        assert_eq!(time_rule("COUNT", None).unwrap(), "sum");
        assert!(time_rule("MEASUREMENT", None).is_err() && time_rule("CATEGORICAL", None).is_err());
    }

    #[test]
    fn weeks_and_quarters() {
        let (w, q, m, d, y) = (
            g("week", None),
            g("quarter", None),
            g("month", None),
            g("day", None),
            g("year", None),
        );
        let day = |t: i64| label_at(t, &d);
        // ISO weeks: 2026-W01 starts Monday 2025-12-29; 2020 has 53 weeks, 2021 52.
        let (s, e) = interval("2026-W01", &w).unwrap();
        assert_eq!((day(s), day(e)), ("2025-12-29".into(), "2026-01-05".into()));
        assert!(parse_label("2020-W53", &w).is_ok() && parse_label("2021-W53", &w).is_err());
        assert!(parse_label("2026-W00", &w).is_err() && parse_label("2026-w01", &w).is_err());
        assert_eq!(
            label_containing(parse_label("2021-01-03", &d).unwrap(), &w),
            "2020-W53"
        );
        assert_eq!(
            label_containing(parse_label("2024-12-30", &d).unwrap(), &w),
            "2025-W01"
        );
        assert_eq!(next_label("2020-W53", &w).unwrap(), "2021-W01");
        assert!(parse_label("0001-W01", &w).is_ok() && interval("9999-W52", &w).is_err());
        // every day of 400 years: its week holds it and weeks follow each other
        let mut t = parse_label("1999-12-27", &d).unwrap();
        let mut prev = String::new();
        while t < parse_label("2400-01-03", &d).unwrap() {
            let l = label_containing(t, &w);
            let (a, b) = interval(&l, &w).unwrap();
            assert!(
                a <= t && t < b && b - a == 7 * 86_400 && weekday(a / 86_400) == 0,
                "{l}"
            );
            if l != prev {
                if !prev.is_empty() {
                    assert_eq!(next_label(&prev, &w).unwrap(), l);
                    assert!(prev < l);
                }
                prev = l;
            }
            t += 86_400;
        }
        // quarters
        let (s, e) = interval("2026-Q4", &q).unwrap();
        assert_eq!((day(s), day(e)), ("2026-10-01".into(), "2027-01-01".into()));
        assert!(
            parse_label("2026-Q5", &q).is_err()
                && parse_label("2026-Q0", &q).is_err()
                && parse_label("2026-11", &q).is_err()
        );
        assert!(parse_label("2026-Q1", &m).is_err());
        assert_eq!(next_label("2026-Q4", &q).unwrap(), "2027-Q1");
        // nesting: month in quarter in year, day in week; a week nests in nothing coarser
        assert!(nests(&m, &q) && nests(&q, &y) && nests(&d, &w) && nests(&g("hour", Some(4)), &w));
        assert!(
            !nests(&w, &m) && !nests(&w, &q) && !nests(&w, &y) && !nests(&q, &m) && !nests(&m, &w)
        );
        assert_eq!(rollup_label("2026-11-19", &d, &q).unwrap(), "2026-Q4");
        assert_eq!(rollup_label("2026-11", &m, &q).unwrap(), "2026-Q4");
        assert_eq!(rollup_label("2026-Q4", &q, &y).unwrap(), "2026");
        assert_eq!(
            rollup_label("2026-01-01T08", &g("hour", Some(4)), &w).unwrap(),
            "2026-W01"
        );
        assert!(rollup_label("2026-W05", &w, &m)
            .unwrap_err()
            .to_string()
            .contains("straddle"));
        assert_eq!(
            relation(("2026-W05", &w), ("2026-01", &m)).unwrap(),
            "overlap"
        );
        assert_eq!(
            relation(("2026-Q1", &q), ("2026-02", &m)).unwrap(),
            "contains"
        );
        assert_eq!(
            relation(("2026-W10", &w), ("2026-Q1", &q)).unwrap(),
            "contained"
        );
        assert_eq!(
            relation(("2026-W14", &w), ("2026-Q1", &q)).unwrap(),
            "overlap"
        );
        assert_eq!(
            relation(("2026-W15", &w), ("2026-Q1", &q)).unwrap(),
            "disjoint"
        );
    }
}
