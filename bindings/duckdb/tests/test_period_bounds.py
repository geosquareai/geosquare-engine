"""Valid-time bounds as columns (opt-in): write_cell_dataset(..., period_bounds := true) stores
period_start / period_end (TIMESTAMP, UTC, end excluded) on every row of a time cube, derived from
period, records period_bounds in the manifest, and reads return them (time_rollup gives the bounds
of the rolled-up period, rollup_level and joins keep them); appends, upserts and compaction keep
them consistent; the names are reserved in such a cube.

    python tests/test_period_bounds.py build/linux_amd64/geosquare_v2.duckdb_extension
"""
import json, sys, tempfile
from datetime import datetime
import duckdb

ext = sys.argv[1]
d = tempfile.mkdtemp(prefix="gs_bounds_")
c = duckdb.connect(config={"allow_unsigned_extensions": "true"})
c.execute(f"LOAD '{ext}'")
W = "POLYGON ((106.80 -6.22, 106.81 -6.22, 106.81 -6.21, 106.80 -6.21, 106.80 -6.22))"
Q = "POLYGON ((106.802 -6.218, 106.806 -6.218, 106.806 -6.214, 106.802 -6.214, 106.802 -6.218))"
LAYOUTS = ("flat", "partitioned", "iceberg")
rows = lambda sql, *p: c.execute(sql, list(p)).fetchall()
one = lambda sql, *p: c.execute(sql, list(p)).fetchone()


def fails(sql, match=""):
    try:
        c.execute(sql).fetchall()
    except duckdb.Error as e:
        assert match in str(e), (match, str(e))
        return
    raise AssertionError(f"accepted: {sql}")


def src(lo, hi, add=0, extra=""):
    return f"""SELECT packed_id, strftime(DATE '2026-01-01' + INTERVAL (i) DAY, '%Y-%m-%d') AS period, (packed_id % 7 + i + {add})::DOUBLE AS rain{extra}
FROM polygon_to_cells('ID', '{W}', 12), range({lo}, {hi}) t(i)"""


ts = lambda s: datetime.fromisoformat(s)
# a period_start column in the query is replaced by the derived one (the names are reserved)
q0 = src(0, 40, extra=", TIMESTAMP '1999-01-01' AS period_start")
for L in LAYOUTS:
    c.execute(f"SELECT * FROM write_cell_dataset($${q0}$$, '{d}/{L}', layout := '{L}', partition_level := 9, period_type := 'day', "
              "value_semantics := 'MEASUREMENT', time_aggregation := 'sum', period_bounds := true)").fetchall()
    cols = rows(f"DESCRIBE SELECT * FROM read_cell_dataset('{d}/{L}')")
    names = [r[0] for r in cols]
    assert names[names.index("period") + 1: names.index("period") + 3] == ["period_start", "period_end"], names
    assert {r[0]: r[1] for r in cols}["period_start"] == "TIMESTAMP", cols
    m = json.loads(one(f"SELECT manifest FROM cell_dataset_info('{d}/{L}')")[0])
    assert m["period_bounds"] is True and [f["name"] for f in m["value_fields"]] == ["rain"], m
    assert one(f"SELECT period_bounds, vintages_kept FROM cell_dataset_info('{d}/{L}')") == (True, False)
    bad = one(f"""SELECT count(*) FILTER (WHERE period_start <> period_interval(period, 'day').start OR period_end <> period_interval(period, 'day').end), count(*)
                  FROM read_cell_dataset('{d}/{L}', period := 'all')""")
    assert bad[0] == 0 and bad[1] > 0, bad
    assert all(r[1] for r in rows(f"SELECT * FROM validate_cell_dataset('{d}/{L}')")), rows(f"SELECT * FROM validate_cell_dataset('{d}/{L}')")
    assert ("period_bounds", True) in [(r[0], r[1]) for r in rows(f"SELECT * FROM validate_cell_dataset('{d}/{L}')")]
    # reads
    assert one(f"SELECT DISTINCT period_start, period_end FROM read_cell_dataset('{d}/{L}')") == (ts("2026-02-09"), ts("2026-02-10"))
    assert one(f"SELECT min(period_start), max(period_end) FROM read_cell_dataset('{d}/{L}', period := '2026-01')") == (ts("2026-01-01"), ts("2026-02-01"))
    got = rows(f"SELECT period, period_start, period_end, sum(rain) FROM read_cell_dataset('{d}/{L}', time_rollup := 'month') GROUP BY ALL ORDER BY 1")
    assert [r[:3] for r in got] == [("2026-01", ts("2026-01-01"), ts("2026-02-01")), ("2026-02", ts("2026-02-01"), ts("2026-03-01"))], got
    got = rows(f"SELECT period, period_start, period_end FROM read_cell_dataset('{d}/{L}', time_rollup := 'week', period := '2026-01') GROUP BY ALL ORDER BY 1")
    assert got[0] == ("2026-W01", ts("2025-12-29"), ts("2026-01-05")), got
    got = one(f"SELECT DISTINCT period_start, period_end FROM read_cell_dataset('{d}/{L}', time_rollup := 'all', period_from := '2026-01-10', period_to := '2026-01-20')")
    assert got == (ts("2026-01-10"), ts("2026-01-20")), got   # the span of the periods read
    got = rows(f"SELECT DISTINCT period, period_start, period_end FROM query_cell_dataset('{d}/{L}', geometry := '{Q}', rollup_level := 9, rollup_rule := 'max', period := '2026-01-05')")
    assert got == [("2026-01-05", ts("2026-01-05"), ts("2026-01-06"))], got
    got = rows(f"SELECT DISTINCT period_start FROM query_cell_dataset('{d}/{L}', cells := ?, period := '2026-01-07')",
               one(f"SELECT list(packed_id) FROM polygon_to_cells('ID', '{Q}', 12)")[0])
    assert got == [(ts("2026-01-07"),)], got

# several datasets: the bounds of the cubes' rows; a static dataset repeats
c.execute(f"SELECT * FROM write_cell_dataset($$SELECT packed_id, 2::DOUBLE AS people FROM polygon_to_cells('ID', '{W}', 12)$$, '{d}/people', layout := 'flat', value_semantics := 'COUNT')").fetchall()
got = rows(f"SELECT period, period_start, count(*), sum(people) FROM query_cell_dataset(['{d}/iceberg', '{d}/people'], geometry := '{Q}', period := '2026-01-03') GROUP BY ALL")
assert len(got) == 1 and got[0][:2] == ("2026-01-03", ts("2026-01-03")), got
yearly = f"SELECT packed_id, y AS period, (packed_id % 3)::DOUBLE AS hh FROM polygon_to_cells('ID', '{W}', 12), (VALUES ('2025'), ('2026')) t(y)"
c.execute(f"SELECT * FROM write_cell_dataset($${yearly}$$, '{d}/yearly', layout := 'iceberg', partition_level := 9, period_type := 'year', value_semantics := 'COUNT', period_bounds := true)").fetchall()
got = rows(f"SELECT DISTINCT period, period_start, period_end FROM query_cell_dataset(['{d}/partitioned', '{d}/yearly'], geometry := '{Q}', period := '2026-01-04', time_join := 'asof')")
assert got == [("2026-01-04", ts("2026-01-04"), ts("2026-01-05"))], got

# append / upsert / compact keep the bounds; append cannot drop them
p = f"{d}/iceberg"
c.execute(f"SELECT * FROM write_cell_dataset($${src(40, 45)}$$, '{p}', layout := 'iceberg', mode := 'append')").fetchall()
fails(f"SELECT * FROM write_cell_dataset($${src(45, 46)}$$, '{p}', layout := 'iceberg', mode := 'append', period_bounds := false)", "period_bounds")
c.execute(f"SELECT * FROM write_cell_dataset($${src(44, 46, 100)}$$, '{p}', layout := 'iceberg', mode := 'upsert')").fetchall()
c.execute(f"SELECT * FROM compact_cell_dataset('{p}')").fetchall()
got = one(f"""SELECT count(*), count(*) FILTER (WHERE period_start = period_interval(period, 'day').start AND period_end = period_interval(period, 'day').end),
              max(period_end) FROM read_cell_dataset('{p}', period := 'all')""")
assert got[0] == got[1] and got[2] == ts("2026-02-16"), got
assert all(r[1] for r in rows(f"SELECT * FROM validate_cell_dataset('{p}')"))
# an overwrite may drop them
c.execute(f"SELECT * FROM write_cell_dataset($$SELECT * EXCLUDE (period_start, period_end) FROM read_cell_dataset('{d}/flat', period := 'all')$$, '{d}/flat', layout := 'flat', mode := 'overwrite', domain_code := 'ID', period_bounds := false)").fetchall()
assert "period_start" not in [r[0] for r in rows(f"DESCRIBE SELECT * FROM read_cell_dataset('{d}/flat')")]
assert one(f"SELECT period_bounds FROM cell_dataset_info('{d}/flat')") == (False,)
# ... and an overwrite that names nothing keeps them (rows read back with their bounds)
c.execute(f"SELECT * FROM write_cell_dataset($$SELECT * FROM read_cell_dataset('{d}/partitioned', period := 'all') WHERE period < '2026-02'$$, '{d}/partitioned', layout := 'partitioned', partition_level := 9, mode := 'overwrite')").fetchall()
assert one(f"SELECT period_bounds, period_end FROM cell_dataset_info('{d}/partitioned')") == (True, "2026-02-10")   # the declared range is kept
# opt-in only: without the parameter a cube has no bounds; a cell_values dataset refuses it
c.execute(f"SELECT * FROM write_cell_dataset($${src(0, 3)}$$, '{d}/plain', layout := 'iceberg', partition_level := 9, period_type := 'day')").fetchall()
assert [r[0] for r in rows(f"DESCRIBE SELECT * FROM read_cell_dataset('{d}/plain')")] == ["gid", "packed_id", "x_idx", "y_idx", "period", "rain"]
assert "period_bounds" not in json.loads(one(f"SELECT manifest FROM cell_dataset_info('{d}/plain')")[0])
fails(f"SELECT * FROM write_cell_dataset($$SELECT packed_id, 1.0 AS v FROM polygon_to_cells('ID', '{Q}', 12)$$, '{d}/static', period_bounds := true)", "period_bounds is for time cubes")
# a week cube's bounds start on Mondays
wk = f"SELECT packed_id, strftime(DATE '2026-03-02' + INTERVAL (7 * i) DAY, '%G-W%V') AS period, i::DOUBLE AS v FROM polygon_to_cells('ID', '{Q}', 12), range(3) t(i)"
c.execute(f"SELECT * FROM write_cell_dataset($${wk}$$, '{d}/weeks', layout := 'partitioned', partition_level := 9, period_type := 'week', period_bounds := true)").fetchall()
assert rows(f"SELECT DISTINCT period, period_start, period_end, dayofweek(period_start) FROM read_cell_dataset('{d}/weeks', period := 'all') ORDER BY 1") == [
    ("2026-W10", ts("2026-03-02"), ts("2026-03-09"), 1), ("2026-W11", ts("2026-03-09"), ts("2026-03-16"), 1), ("2026-W12", ts("2026-03-16"), ts("2026-03-23"), 1)]
print("period bounds OK", d)
