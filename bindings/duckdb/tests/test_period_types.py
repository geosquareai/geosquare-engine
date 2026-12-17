"""Time cube period types `week` (ISO, `YYYY-Www`, Monday 00:00 UTC) and `quarter` (`YYYY-Qn`):
labels, intervals and relations through the SQL helpers, cubes of both types written and read in
the three layouts, coarser-label selection only where nesting is exact (month in quarter in year,
day in week; a week label against a month, quarter or year cube is refused), time_rollup to week
and quarter, the default period, time_join := 'asof', append / upsert / compact, validate, stats
and time_values.

    python tests/test_period_types.py build/linux_amd64/geosquare_v2.duckdb_extension
"""
import json, os, sys, tempfile
from datetime import date, datetime, timedelta
import duckdb

ext = sys.argv[1]
d = tempfile.mkdtemp(prefix="gs_periods_")
c = duckdb.connect(config={"allow_unsigned_extensions": "true"})
c.execute(f"LOAD '{ext}'")
W = "POLYGON ((106.80 -6.22, 106.815 -6.22, 106.815 -6.205, 106.80 -6.205, 106.80 -6.22))"
Q = "POLYGON ((106.802 -6.218, 106.806 -6.218, 106.806 -6.214, 106.802 -6.214, 106.802 -6.218))"
LAYOUTS = ("flat", "partitioned", "iceberg")
args = lambda p: list(p[0]) if len(p) == 1 and isinstance(p[0], list) else list(p)
one = lambda sql, *p: c.execute(sql, args(p)).fetchone()
rows = lambda sql, *p: c.execute(sql, args(p)).fetchall()


def fails(sql, match="", params=()):
    try:
        c.execute(sql, list(params)).fetchall()
    except duckdb.Error as e:
        assert match in str(e), (match, str(e))
        return str(e)
    raise AssertionError(f"accepted: {sql}")


# --- labels, intervals, relations, roll-ups ------------------------------------------------------
iso = lambda day: "%04d-W%02d" % day.isocalendar()[:2]
day = date(1999, 12, 20)
while day < date(2031, 1, 10):   # every day: its ISO week, the week's interval, the quarter
    lab = iso(day)
    monday = day - timedelta(days=day.weekday())
    got = one("SELECT period_rollup(?, 'day', 'week'), period_interval(?, 'week'), period_valid(?, 'week'), "
              "period_rollup(?, 'day', 'quarter')", day.isoformat(), lab, lab, day.isoformat())
    assert got[0] == lab and got[2], (day, got)
    assert got[1] == {"start": datetime.combine(monday, datetime.min.time()), "end": datetime.combine(monday + timedelta(days=7), datetime.min.time())}, (day, got)
    assert got[3] == f"{day.year}-Q{(day.month - 1) // 3 + 1}"
    day += timedelta(days=5)
assert one("SELECT period_valid('2020-W53', 'week'), period_valid('2021-W53', 'week'), period_valid('2026-W00', 'week'), "
           "period_valid('2026-Q4', 'quarter'), period_valid('2026-Q5', 'quarter'), period_valid('2026-11', 'quarter'), "
           "period_valid('2026-Q1', 'month')") == (True, False, False, True, False, False, False)
assert one("SELECT period_interval('2026-Q4', 'quarter').end::VARCHAR") == ("2027-01-01 00:00:00",)
labels = [("2026", "year"), ("2026-Q1", "quarter"), ("2026-Q2", "quarter"), ("2026-03", "month"), ("2026-04", "month"),
          ("2026-W13", "week"), ("2026-W14", "week"), ("2026-W15", "week"), ("2026-03-30", "day"), ("2026-04-01", "day"),
          ("2026-03-31T20", "hour:4"), ("2025-W01", "week"), ("2025", "year")]
for a in labels:
    for b in labels:
        ab, ba = one("SELECT period_relation(?, ?, ?, ?), period_relation(?, ?, ?, ?)", [*a, *b, *b, *a])
        assert {"contains": "contained", "contained": "contains"}.get(ab, ab) == ba, (a, b, ab, ba)
        # the relation follows from the intervals
        (s1, e1), (s2, e2) = (tuple(one("SELECT period_interval(?, ?).start, period_interval(?, ?).end", [*x, *x])) for x in (a, b))
        want = ("equal" if (s1, e1) == (s2, e2) else "contains" if s1 <= s2 and e2 <= e1 else "contained" if s2 <= s1 and e1 <= e2
                else "overlap" if s1 < e2 and s2 < e1 else "disjoint")
        assert ab == want, (a, b, ab, want)
for src, frm, to, want in (("2026-11", "month", "quarter", "2026-Q4"), ("2026-Q3", "quarter", "year", "2026"),
                           ("2026-01-01T20", "hour:4", "week", "2026-W01"), ("2027-01-01", "day", "week", "2026-W53"),
                           ("2026-W05", "week", "week", "2026-W05")):
    assert one("SELECT period_rollup(?, ?, ?)", [src, frm, to])[0] == want, (src, to)
for frm, lab, to in (("week", "2026-W05", "month"), ("week", "2026-W05", "quarter"), ("week", "2026-W05", "year"), ("month", "2026-02", "week")):
    fails(f"SELECT period_rollup('{lab}', '{frm}', '{to}')", "do not nest")
fails("SELECT period_rollup('2026-Q1', 'quarter', 'month')", "do not nest")

# --- a weekly and a quarterly cube in every layout ----------------------------------------------
WEEKS = 30   # 2025-W50 ... 2026-W27 (crosses an ISO year)
week_src = f"""SELECT packed_id, strftime(DATE '2025-12-08' + INTERVAL (7 * i) DAY, '%G-W%V') AS period,
  ((packed_id % 13) + i)::DOUBLE AS rain, ((packed_id + i) % 4)::BIGINT AS events
FROM polygon_to_cells('ID', '{W}', 12), range({WEEKS}) t(i)"""
quarter_src = f"""SELECT packed_id, (2024 + i // 4)::VARCHAR || '-Q' || (i % 4 + 1)::VARCHAR AS period,
  ((packed_id % 7) * 10 + i)::DOUBLE AS price, (packed_id % 3 + i)::BIGINT AS sales
FROM polygon_to_cells('ID', '{W}', 12), range(10) t(i)"""
c.execute(f"CREATE TABLE wtruth AS {week_src}")
c.execute(f"CREATE TABLE qtruth AS {quarter_src}")
for L in LAYOUTS:
    c.execute("SELECT * FROM write_cell_dataset(?, ?, layout := ?, partition_level := 9, period_type := 'week', "
              "value_semantics := '{\"rain\": \"MEASUREMENT\", \"events\": \"COUNT\"}', time_aggregation := 'mean')",
              [week_src, f"{d}/week_{L}", L]).fetchall()
    c.execute("SELECT * FROM write_cell_dataset(?, ?, layout := ?, partition_level := 9, period_type := 'quarter', "
              "value_semantics := '{\"price\": \"MEASUREMENT\", \"sales\": \"COUNT\"}', time_aggregation := 'max')",
              [quarter_src, f"{d}/quarter_{L}", L]).fetchall()
    info = one("SELECT period_type, period_start, period_end, resolved_default_period, manifest FROM cell_dataset_info(?)", f"{d}/week_{L}")
    assert info[:4] == ("week", "2025-W50", "2026-W28", "2026-W27"), info
    m = json.loads(info[4])
    assert m["storage"]["time_chunk"] == ("year" if L != "flat" else "year") and m["timezone"] == "UTC", m["storage"]
    info = one("SELECT period_type, period_start, period_end, resolved_default_period FROM cell_dataset_info(?)", f"{d}/quarter_{L}")
    assert info == ("quarter", "2024-Q1", "2026-Q3", "2026-Q2"), info
    for kind in ("week", "quarter"):
        v = {r[0]: r[1] for r in rows("SELECT \"check\", ok FROM validate_cell_dataset(?)", f"{d}/{kind}_{L}")}
        assert all(v.values()), (kind, L, v)
assert sorted(os.listdir(f"{d}/week_partitioned/data/" + os.listdir(f"{d}/week_partitioned/data")[0])) == ["period=2025.parquet", "period=2026.parquet"]


def same(name, sql, truth, ordered=False):
    want = rows(truth)
    want = want if ordered else sorted(want, key=repr)
    for L in LAYOUTS:
        got = rows(sql.format(p=f"{d}/{name}_{L}"))
        got = got if ordered else sorted(got, key=repr)
        assert got == want, (name, L, sql, got[:3], want[:3], len(got), len(want))


cols_w = "gid, period, rain, events"
same("week", f"SELECT {cols_w} FROM read_cell_dataset('{{p}}')", f"SELECT packed_to_gid(packed_id), period, rain, events FROM wtruth WHERE period = '2026-W27'")
same("week", f"SELECT {cols_w} FROM read_cell_dataset('{{p}}', period := '2026-W01')", f"SELECT packed_to_gid(packed_id), period, rain, events FROM wtruth WHERE period = '2026-W01'")
same("week", f"SELECT {cols_w} FROM read_cell_dataset('{{p}}', period_from := '2025-W52', period_to := '2026-W03')",
     "SELECT packed_to_gid(packed_id), period, rain, events FROM wtruth WHERE period IN ('2025-W52', '2026-W01', '2026-W02')")
same("week", f"SELECT count(*) FROM read_cell_dataset('{{p}}', period := 'all')", "SELECT count(*) FROM wtruth")
same("week", f"SELECT gid, period, rain, events, coverage_ratio > 0 FROM query_cell_dataset('{{p}}', geometry := '{Q}', period := '2026-W10')",
     f"SELECT t.gid, period, rain, events, true FROM wtruth w JOIN polyfill('ID', '{Q}', 12) t ON packed_to_gid(w.packed_id) = t.gid WHERE period = '2026-W10'")
# a week does not nest in a month, quarter or year; a day is finer
for label in ("2026", "2026-Q1", "2026-02"):
    for L in LAYOUTS:
        fails(f"SELECT * FROM read_cell_dataset('{d}/week_{L}', period := '{label}')", "week periods do not nest")
        fails(f"SELECT * FROM read_cell_dataset('{d}/week_{L}', period_from := '{label}')", "week periods do not nest")
fails(f"SELECT * FROM read_cell_dataset('{d}/week_flat', period := '2026-02-03')", "finer than the dataset's week periods")
for to in ("month", "quarter", "year"):
    fails(f"SELECT * FROM read_cell_dataset('{d}/week_iceberg', time_rollup := '{to}')", "straddle")
same("week", "SELECT gid, rain, events, period_count FROM read_cell_dataset('{p}', period_from := '2026-W01', time_rollup := 'all')",
     "SELECT packed_to_gid(packed_id), avg(rain), sum(events), count(*) FROM wtruth WHERE period >= '2026-W01' GROUP BY 1")

cols_q = "gid, period, price, sales"
same("quarter", f"SELECT {cols_q} FROM read_cell_dataset('{{p}}')", "SELECT packed_to_gid(packed_id), period, price, sales FROM qtruth WHERE period = '2026-Q2'")
same("quarter", f"SELECT {cols_q} FROM read_cell_dataset('{{p}}', period := '2025')", "SELECT packed_to_gid(packed_id), period, price, sales FROM qtruth WHERE period LIKE '2025-%'")
same("quarter", f"SELECT {cols_q} FROM read_cell_dataset('{{p}}', period_from := '2024-Q4', period_to := '2026')",
     "SELECT packed_to_gid(packed_id), period, price, sales FROM qtruth WHERE period >= '2024-Q4' AND period < '2026'")
same("quarter", "SELECT gid, period, price, sales, period_count FROM read_cell_dataset('{p}', time_rollup := 'year')",
     "SELECT packed_to_gid(packed_id), left(period, 4), max(price), sum(sales), count(*) FROM qtruth GROUP BY ALL ORDER BY 1, 2", ordered=True)
for label in ("2025-11", "2025-W03", "2025-02-01"):
    fails(f"SELECT * FROM read_cell_dataset('{d}/quarter_partitioned', period := '{label}')")
fails(f"SELECT * FROM read_cell_dataset('{d}/quarter_iceberg', time_rollup := 'month')", "does not hold whole")

# default period, set and cleared
for L in LAYOUTS:
    if L != "iceberg":
        continue
    c.execute("SELECT * FROM update_cell_metadata(?, default_period := '2026-W05')", [f"{d}/week_{L}"]).fetchall()
    assert one("SELECT count(DISTINCT period), min(period) FROM read_cell_dataset(?)", f"{d}/week_{L}") == (1, "2026-W05")
    fails(f"SELECT * FROM update_cell_metadata('{d}/week_{L}', default_period := '2026-02')", "default_period")
    c.execute("SELECT * FROM update_cell_metadata(?, default_period := 'latest')", [f"{d}/week_{L}"]).fetchall()
    assert one("SELECT min(period) FROM read_cell_dataset(?)", f"{d}/week_{L}") == ("2026-W27",)

# --- coarser week / quarter labels and roll-ups on day, hour and month cubes --------------------
day_src = f"""SELECT packed_id, strftime(DATE '2025-12-25' + INTERVAL (i) DAY, '%Y-%m-%d') AS period, ((packed_id % 11) + i)::DOUBLE AS temp, 1::BIGINT AS n
FROM polygon_to_cells('ID', '{Q}', 12), range(120) t(i)"""
c.execute(f"CREATE TABLE dtruth AS {day_src}")
month_src = f"SELECT packed_id, left(period, 7) AS period, avg(temp) AS temp, sum(n)::BIGINT AS n FROM ({day_src}) GROUP BY ALL"
hour_src = f"""SELECT packed_id, strftime(TIMESTAMP '2026-01-03 00:00' + INTERVAL (4 * i) HOUR, '%Y-%m-%dT%H') AS period, (packed_id % 5 + i)::DOUBLE AS load
FROM polygon_to_cells('ID', '{Q}', 12), range(60) t(i)"""
for L in LAYOUTS:
    c.execute("SELECT * FROM write_cell_dataset(?, ?, layout := ?, partition_level := 9, period_type := 'day', value_semantics := '{\"temp\": \"MEASUREMENT\", \"n\": \"COUNT\"}', time_aggregation := 'mean')", [day_src, f"{d}/day_{L}", L]).fetchall()
    c.execute("SELECT * FROM write_cell_dataset(?, ?, layout := ?, partition_level := 9, period_type := 'month', value_semantics := '{\"temp\": \"MEASUREMENT\", \"n\": \"COUNT\"}', time_aggregation := 'mean')", [month_src, f"{d}/month_{L}", L]).fetchall()
    c.execute("SELECT * FROM write_cell_dataset(?, ?, layout := ?, partition_level := 9, period_type := 'hour:4', value_semantics := 'MEASUREMENT', time_aggregation := 'max')", [hour_src, f"{d}/hour_{L}", L]).fetchall()
same("day", "SELECT gid, period, temp FROM read_cell_dataset('{p}', period := '2026-W02')",
     "SELECT packed_to_gid(packed_id), period, temp FROM dtruth WHERE strftime(CAST(period AS DATE), '%G-W%V') = '2026-W02'")
same("day", "SELECT count(*), min(period), max(period) FROM read_cell_dataset('{p}', period := '2026-Q1')",
     "SELECT count(*), min(period), max(period) FROM dtruth WHERE period BETWEEN '2026-01-01' AND '2026-03-31'")
same("day", "SELECT count(*), min(period), max(period) FROM read_cell_dataset('{p}', period_from := '2026-W05', period_to := '2026-Q2')",
     "SELECT count(*), min(period), max(period) FROM dtruth WHERE period >= '2026-01-26' AND period < '2026-04-01'")
same("month", "SELECT gid, period, temp FROM read_cell_dataset('{p}', period := '2026-Q1')",
     f"SELECT packed_to_gid(packed_id), period, temp FROM ({month_src}) WHERE period IN ('2026-01', '2026-02', '2026-03')")
fails(f"SELECT * FROM read_cell_dataset('{d}/month_flat', period := '2026-W05')", "week periods do not nest in month")
same("day", "SELECT gid, period, temp, n, period_count FROM read_cell_dataset('{p}', period := 'all', time_rollup := 'week')",
     "SELECT packed_to_gid(packed_id) AS g, strftime(CAST(period AS DATE), '%G-W%V') AS w, avg(temp), sum(n), count(*) FROM dtruth GROUP BY ALL ORDER BY g, w", ordered=True)
same("day", "SELECT gid, period, temp, n FROM read_cell_dataset('{p}', time_rollup := 'quarter')",
     "SELECT packed_to_gid(packed_id) AS g, left(period, 4) || '-Q' || ((month(CAST(period AS DATE)) + 2) // 3)::VARCHAR AS q, avg(temp), sum(n) FROM dtruth GROUP BY ALL ORDER BY g, q", ordered=True)
same("month", "SELECT gid, period, n FROM read_cell_dataset('{p}', time_rollup := 'quarter')",
     f"SELECT packed_to_gid(packed_id) AS g, left(period, 4) || '-Q' || ((CAST(right(period, 2) AS INT) + 2) // 3)::VARCHAR AS q, sum(n) FROM ({month_src}) GROUP BY ALL ORDER BY g, q", ordered=True)
same("hour", "SELECT period, count(*), max(load) FROM read_cell_dataset('{p}', time_rollup := 'week') GROUP BY 1",
     f"SELECT strftime(CAST(left(period, 10) AS DATE), '%G-W%V'), count(DISTINCT packed_id), max(load) FROM ({hour_src}) GROUP BY 1")
same("hour", "SELECT count(*) FROM read_cell_dataset('{p}', period := '2026-W02')",
     f"SELECT count(*) FROM ({hour_src}) WHERE period >= '2026-01-05' AND period < '2026-01-12'")

# --- several cubes: equal labels, and ASOF across types ----------------------------------------
paths = lambda *names: "[" + ", ".join(f"'{d}/{n}'" for n in names) + "]"
got = rows(f"SELECT period, count(*), sum(rain), sum(temp) FROM query_cell_dataset({paths('week_iceberg', 'day_iceberg')}, geometry := '{Q}', "
           f"period_from := '2026-01-05', period_to := '2026-01-19', time_join := 'asof') GROUP BY 1 ORDER BY 1")
want = rows(f"""SELECT t.period, count(*), sum(w.rain), sum(t.temp) FROM dtruth t JOIN polyfill('ID', '{Q}', 12) q ON packed_to_gid(t.packed_id) = q.gid
  LEFT JOIN wtruth w ON w.packed_id = t.packed_id AND w.period = strftime(CAST(t.period AS DATE), '%G-W%V')
  WHERE t.period >= '2026-01-05' AND t.period < '2026-01-19' GROUP BY 1 ORDER BY 1""")
assert got == want, (got[:3], want[:3])
# a week cube takes the month (and the quarter) starting at or before each week
got = rows(f"SELECT period, sum(rain), sum(temp), sum(price) FROM query_cell_dataset({paths('week_flat', 'month_partitioned', 'quarter_iceberg')}, "
           f"geometry := '{Q}', period := 'all', time_join := 'asof') GROUP BY 1 ORDER BY 1")
want = rows(f"""WITH wk AS (SELECT w.*, period_interval(period, 'week').start AS ws FROM wtruth w JOIN polyfill('ID', '{Q}', 12) q ON packed_to_gid(w.packed_id) = q.gid),
  mo AS (SELECT *, period_interval(period, 'month').start AS ms FROM ({month_src})),
  qu AS (SELECT *, period_interval(period, 'quarter').start AS qs FROM qtruth)
  SELECT wk.period, sum(wk.rain), sum(mo.temp), sum(qu.price) FROM wk ASOF LEFT JOIN mo ON mo.packed_id = wk.packed_id AND wk.ws >= mo.ms
  ASOF LEFT JOIN qu ON qu.packed_id = wk.packed_id AND wk.ws >= qu.qs GROUP BY 1 ORDER BY 1""")
assert got == want, (got[:4], want[:4])
# quarters next to months: equal labels never meet; ASOF gives every month its quarter
got = rows(f"SELECT period, sum(temp), sum(price) FROM query_cell_dataset({paths('month_iceberg', 'quarter_flat')}, geometry := '{Q}', period := 'all', time_join := 'asof') GROUP BY 1 ORDER BY 1")
want = rows(f"""SELECT m.period, sum(m.temp), sum(q.price) FROM ({month_src}) m JOIN polyfill('ID', '{Q}', 12) p ON packed_to_gid(m.packed_id) = p.gid
  LEFT JOIN qtruth q ON q.packed_id = m.packed_id AND q.period = period_rollup(m.period, 'month', 'quarter') GROUP BY 1 ORDER BY 1""")
assert got == want, (got, want)
# a quarter label selects the months of the quarter in the month cube and that quarter itself
got = rows(f"SELECT period, count(*) FROM query_cell_dataset({paths('month_iceberg', 'quarter_flat')}, geometry := '{Q}', period := '2026-Q1', time_join := 'asof') GROUP BY 1 ORDER BY 1")
assert [r[0] for r in got] == ["2026-01", "2026-02", "2026-03"], got
fails(f"SELECT * FROM query_cell_dataset({paths('week_flat', 'month_iceberg')}, geometry := '{Q}', period := '2026-02', time_join := 'asof')", "week periods do not nest")
n = one(f"SELECT count(*) FROM query_cell_dataset({paths('week_flat', 'week_iceberg')}, geometry := '{Q}', period := '2026-W03')")[0]
assert n == one(f"SELECT count(*) FROM polyfill('ID', '{Q}', 12)")[0], n

# --- append, upsert, compact, stats --------------------------------------------------------------
p = f"{d}/week_iceberg"
more = week_src.replace(f"range({WEEKS})", f"range({WEEKS}, {WEEKS + 3})")
c.execute("SELECT * FROM write_cell_dataset(?, ?, layout := 'iceberg', mode := 'append')", [more, p]).fetchall()
assert one("SELECT period_end, resolved_default_period FROM cell_dataset_info(?)", p) == ("2026-W31", "2026-W30")
fails(f"SELECT * FROM write_cell_dataset($${more}$$, '{p}', layout := 'iceberg', mode := 'append')", "already in the table")
c.execute("SELECT * FROM write_cell_dataset(?, ?, layout := 'iceberg', mode := 'upsert')", [more.replace("+ i)::DOUBLE", "+ i + 1000)::DOUBLE"), p]).fetchall()
assert one("SELECT min(rain) >= 1000 FROM read_cell_dataset(?, period := '2026-W29')", p) == (True,)
fails(f"SELECT * FROM write_cell_dataset($${quarter_src}$$, '{p}', layout := 'iceberg', mode := 'append', period_type := 'quarter')", "holds week periods")
before = one("SELECT count(*), sum(rain), sum(events) FROM read_cell_dataset(?, period := 'all')", p)
c.execute("SELECT * FROM compact_cell_dataset(?)", [p]).fetchall()
assert one("SELECT count(*), sum(rain), sum(events) FROM read_cell_dataset(?, period := 'all')", p) == before
assert one("SELECT period_type, period_start, period_end FROM cell_dataset_info(?)", p) == ("week", "2025-W50", "2026-W31")
assert all(r[1] for r in rows("SELECT \"check\", ok FROM validate_cell_dataset(?)", p))
st = {r[0]: r for r in rows("SELECT * FROM cell_dataset_stats(?)", p)}
assert st["rain"][5] == before[0] and st["events"][3] == 3, st
# time_chunk: finer than a year keeps one week per file
c.execute("SELECT * FROM write_cell_dataset(?, ?, layout := 'partitioned', partition_level := 9, period_type := 'week', time_chunk := 'month')", [week_src, f"{d}/week_chunks"]).fetchall()
files = os.listdir(f"{d}/week_chunks/data/" + os.listdir(f"{d}/week_chunks/data")[0])
assert len(files) == WEEKS and "period=2026-W01.parquet" in files, files
assert json.loads(one("SELECT manifest FROM cell_dataset_info(?)", f"{d}/week_chunks")[0])["storage"]["time_chunk"] == "period"
assert one("SELECT count(*) FROM read_cell_dataset(?, period_from := '2026-W03', period_to := '2026-W05')", f"{d}/week_chunks")[0] == 2 * one("SELECT count(DISTINCT packed_id) FROM wtruth")[0]
# time_values on any query
got = rows(f"SELECT period, count(*) FROM time_values($${week_src}$$, period_type := 'week', period := '2026-W02') GROUP BY 1")
assert got == [("2026-W02", one("SELECT count(DISTINCT packed_id) FROM wtruth")[0])], got
got = rows(f"SELECT period, sum(n) FROM time_values($${day_src}$$, period_type := 'day', value_semantics := 'COUNT', time_rollup := 'quarter') GROUP BY 1 ORDER BY 1")
assert [r[0] for r in got] == ["2025-Q4", "2026-Q1", "2026-Q2"], got
fails(f"SELECT * FROM time_values($${week_src}$$, period_type := 'quarter')", "not a quarter label")
print("week and quarter period types OK", d)
