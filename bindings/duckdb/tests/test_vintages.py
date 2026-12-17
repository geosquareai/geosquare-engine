"""Knowledge time (opt-in): write_cell_dataset(..., vintages := true) keeps every vintage of a
(cell, period). The query gives vintage_date (else the vintage_date parameter, else today UTC);
the writer adds ingested_at and is_revision; the key is (cell, period, vintage_date), which append
and upsert use; the manifest records vintages_kept. Reads return the newest vintage per (cell,
period) by default, every vintage with vintage := 'all', and what was known on a date with
vintage_as_of := DATE (design section 8.5), with period filters, the default period (resolved
over what is visible), time_rollup, rollup_level, several datasets, cell lists, compaction,
validation and stats.

    python tests/test_vintages.py build/linux_amd64/geosquare_v2.duckdb_extension
"""
import json, sys, tempfile
from datetime import date, datetime, timezone
import duckdb

ext = sys.argv[1]
d = tempfile.mkdtemp(prefix="gs_vintages_")
c = duckdb.connect(config={"allow_unsigned_extensions": "true"})
c.execute(f"LOAD '{ext}'")
W = "POLYGON ((106.80 -6.22, 106.81 -6.22, 106.81 -6.21, 106.80 -6.21, 106.80 -6.22))"
Q = "POLYGON ((106.802 -6.218, 106.806 -6.218, 106.806 -6.214, 106.802 -6.214, 106.802 -6.218))"
args = lambda p: list(p[0]) if len(p) == 1 and isinstance(p[0], list) else list(p)
rows = lambda sql, *p: c.execute(sql, args(p)).fetchall()
one = lambda sql, *p: c.execute(sql, args(p)).fetchone()
D = date.fromisoformat


def fails(sql, match="", params=()):
    try:
        c.execute(sql, list(params)).fetchall()
    except duckdb.Error as e:
        assert match in str(e), (match, str(e))
        return
    raise AssertionError(f"accepted: {sql}")


def release(vintage, months, add, col=True):
    """A CPI-like release: every month up to `months` (from 2026-01), published on `vintage`."""
    v = f", DATE '{vintage}' AS vintage_date" if col else ""
    return f"""SELECT packed_id, strftime(DATE '2026-01-01' + INTERVAL (i) MONTH, '%Y-%m') AS period,
  (packed_id % 7 + 10 * i + {add})::DOUBLE AS cpi, (packed_id % 3)::BIGINT AS shops{v}
FROM polygon_to_cells('ID', '{W}', 12), range({months}) t(i)"""


SEM = "value_semantics := '{\"cpi\": \"MEASUREMENT\", \"shops\": \"COUNT\"}', time_aggregation := 'mean'"
p = f"{d}/cpi"
# release 1 (Feb 1: January), vintage from the parameter; 2 (Mar 1: Jan revised, Feb); 3 (Apr 1)
c.execute(f"SELECT * FROM write_cell_dataset($${release(None, 1, 0, col=False)}$$, '{p}', layout := 'iceberg', partition_level := 9, "
          f"period_type := 'month', {SEM}, vintages := true, vintage_date := '2026-02-01')").fetchall()
c.execute(f"SELECT * FROM write_cell_dataset($${release('2026-03-01', 2, 100)}$$, '{p}', layout := 'iceberg', mode := 'append')").fetchall()
c.execute(f"SELECT * FROM write_cell_dataset($${release('2026-04-01', 3, 200)}$$, '{p}', layout := 'iceberg', mode := 'append')").fetchall()
cells = one(f"SELECT count(*) FROM polygon_to_cells('ID', '{W}', 12)")[0]
m = json.loads(one(f"SELECT manifest FROM cell_dataset_info('{p}')")[0])
assert m["vintages_kept"] is True and m["identity"]["unique_key"] == ["gid", "period", "vintage_date"], m["identity"]
assert [f["name"] for f in m["value_fields"]] == ["cpi", "shops"] and m["storage"]["row_count"] == 6 * cells
assert one(f"SELECT vintages_kept, period_bounds FROM cell_dataset_info('{p}')") == (True, False)
types = {r[0]: r[1] for r in rows(f"DESCRIBE SELECT * FROM read_cell_dataset('{p}')")}
assert (types["vintage_date"], types["ingested_at"], types["is_revision"]) == ("DATE", "TIMESTAMP", "BOOLEAN"), types

every = rows(f"SELECT period, vintage_date, is_revision, count(*), min(cpi) FROM read_cell_dataset('{p}', period := 'all', vintage := 'all') GROUP BY ALL ORDER BY 1, 2")
assert every == [("2026-01", D("2026-02-01"), False, cells, 0.0), ("2026-01", D("2026-03-01"), True, cells, 100.0), ("2026-01", D("2026-04-01"), True, cells, 200.0),
                 ("2026-02", D("2026-03-01"), False, cells, 110.0), ("2026-02", D("2026-04-01"), True, cells, 210.0),
                 ("2026-03", D("2026-04-01"), False, cells, 220.0)], every
# the default: one row per (cell, period), the newest vintage; a bare read is the latest period
latest = rows(f"SELECT period, vintage_date, count(*), count(DISTINCT gid) FROM read_cell_dataset('{p}', period := 'all') GROUP BY ALL ORDER BY 1")
assert latest == [("2026-01", D("2026-04-01"), cells, cells), ("2026-02", D("2026-04-01"), cells, cells), ("2026-03", D("2026-04-01"), cells, cells)], latest
assert rows(f"SELECT period, vintage_date, count(*) FROM read_cell_dataset('{p}') GROUP BY ALL") == [("2026-03", D("2026-04-01"), cells)]
assert rows(f"SELECT period, vintage_date, count(*) FROM read_cell_dataset('{p}', vintage := 'latest', period := '2026-01') GROUP BY ALL") == [("2026-01", D("2026-04-01"), cells)]
# as-of reads: what was known on a date; without a period, the latest period visible then
assert rows(f"SELECT period, vintage_date, min(cpi) FROM read_cell_dataset('{p}', period := 'all', vintage_as_of := DATE '2026-03-15') GROUP BY ALL ORDER BY 1") == [
    ("2026-01", D("2026-03-01"), 100.0), ("2026-02", D("2026-03-01"), 110.0)]
assert rows(f"SELECT period, vintage_date, count(*) FROM read_cell_dataset('{p}', vintage_as_of := '2026-03-15') GROUP BY ALL") == [("2026-02", D("2026-03-01"), cells)]
assert rows(f"SELECT period, vintage_date FROM read_cell_dataset('{p}', vintage_as_of := '2026-02-01') GROUP BY ALL") == [("2026-01", D("2026-02-01"))]
assert one(f"SELECT count(*) FROM read_cell_dataset('{p}', period := 'all', vintage_as_of := '2026-01-31')") == (0,)
# the same through area reads, cell lists, v1 gids
got = rows(f"SELECT period, vintage_date, count(*), sum(coverage_ratio) > 0 FROM query_cell_dataset('{p}', geometry := '{Q}', period := 'all', vintage_as_of := '2026-03-01') GROUP BY ALL ORDER BY 1")
n_q = one(f"SELECT count(*) FROM polyfill('ID', '{Q}', 12)")[0]
assert got == [("2026-01", D("2026-03-01"), n_q, True), ("2026-02", D("2026-03-01"), n_q, True)], got
lst = one(f"SELECT list(packed_id) FROM polygon_to_cells('ID', '{Q}', 12)")[0]
got = rows(f"SELECT period, vintage_date, count(*) FROM query_cell_dataset('{p}', cells := ?, period := '2026-Q1') GROUP BY ALL ORDER BY 1", [lst])
assert got == [(pp, D("2026-04-01"), len(lst)) for pp in ("2026-01", "2026-02", "2026-03")], got
assert one(f"SELECT count(*), count(DISTINCT vintage_date) FROM query_cell_dataset('{p}', cells := ?, period := '2026-01', vintage := 'all')", [lst]) == (3 * len(lst), 3)
v1 = one("SELECT list(lonlat_to_v1_gid(106.803 + i / 2000, -6.216, 12)) FROM range(4) t(i)")[0]
got = rows(f"SELECT v1_gid, period, vintage_date FROM query_cell_dataset('{p}', v1_gids := ?, vintage_as_of := '2026-03-01')", [v1])
assert len(got) == 4 and {r[1:] for r in got} == {("2026-02", D("2026-03-01"))}, got
# roll-ups work on the selected vintage, and refuse every vintage at once
got = rows(f"SELECT period, vintage_date, is_revision, period_count, count(*) FROM read_cell_dataset('{p}', time_rollup := 'quarter', vintage_as_of := '2026-03-31') GROUP BY ALL")
assert got == [("2026-Q1", D("2026-03-01"), True, 2, cells)], got
got = one(f"SELECT avg(cpi) FROM read_cell_dataset('{p}', time_rollup := 'all')")
assert abs(got[0] - one(f"SELECT avg(cpi) FROM (SELECT packed_id, avg(cpi) AS cpi FROM ({release('x', 3, 200)}) GROUP BY 1)")[0]) < 1e-9
got = rows(f"SELECT period, vintage_date, sum(cell_count) FROM query_cell_dataset('{p}', geometry := '{Q}', rollup_level := 9, rollup_rule := '{{\"cpi\": \"max\"}}', period := 'all') GROUP BY ALL ORDER BY 1")
assert [r[:2] for r in got] == [("2026-01", D("2026-04-01")), ("2026-02", D("2026-04-01")), ("2026-03", D("2026-04-01"))], got
fails(f"SELECT * FROM read_cell_dataset('{p}', vintage := 'all', time_rollup := 'year')", "one vintage per cell and period")
fails(f"SELECT * FROM query_cell_dataset('{p}', geometry := '{Q}', vintage := 'all', rollup_level := 9, rollup_rule := 'max')", "one vintage per cell and period")
fails(f"SELECT * FROM read_cell_dataset('{p}', vintage := 'all', vintage_as_of := '2026-03-01')", "not both")
fails(f"SELECT * FROM read_cell_dataset('{p}', vintage := 'newest')", "vintage must be")
fails(f"SELECT * FROM read_cell_dataset('{p}', vintage_as_of := '2026-13-01')", "vintage_as_of must be a date")

# several datasets: the vintage cube's knowledge columns come along; a static dataset joins per cell
c.execute(f"SELECT * FROM write_cell_dataset($$SELECT packed_id, 3::DOUBLE AS people FROM polygon_to_cells('ID', '{W}', 12)$$, '{d}/people', layout := 'flat', value_semantics := 'COUNT')").fetchall()
got = rows(f"SELECT period, vintage_date, count(*), sum(people) FROM query_cell_dataset(['{p}', '{d}/people'], geometry := '{Q}', period := 'all', vintage_as_of := '2026-03-01') GROUP BY ALL ORDER BY 1")
assert got == [("2026-01", D("2026-03-01"), n_q, 3.0 * n_q), ("2026-02", D("2026-03-01"), n_q, 3.0 * n_q)], got
c.execute(f"SELECT * FROM write_cell_dataset($${release('2026-03-05', 2, 1000)}$$, '{d}/cpi2', layout := 'partitioned', partition_level := 9, period_type := 'month', {SEM}, vintages := true)").fetchall()
cols = [r[0] for r in rows(f"DESCRIBE SELECT * FROM query_cell_dataset(['{p}', '{d}/cpi2'], geometry := '{Q}')")]
assert "cpi__vintage_date" in cols and "cpi2__vintage_date" in cols and "cpi__is_revision" in cols, cols
got = rows(f"SELECT period, cpi__vintage_date, cpi2__vintage_date FROM query_cell_dataset(['{p}', '{d}/cpi2'], geometry := '{Q}', period := 'all', vintage_as_of := '2026-03-02') GROUP BY ALL ORDER BY 1")
assert got == [("2026-01", D("2026-03-01"), None), ("2026-02", D("2026-03-01"), None)], got

# keys: a vintage once per cell and period; appends add newer vintages, upsert anything
fails(f"SELECT * FROM write_cell_dataset($${release('2026-04-01', 1, 5)}$$, '{p}', layout := 'iceberg', mode := 'append')", "(cell, period, vintage_date) rows are already in the table")
fails(f"SELECT * FROM write_cell_dataset($${release('2026-01-20', 1, 5)}$$, '{p}', layout := 'iceberg', mode := 'append')", "mode := 'upsert'")
c.execute(f"SELECT * FROM write_cell_dataset($${release('2026-01-20', 1, 50)}$$, '{p}', layout := 'iceberg', mode := 'upsert')").fetchall()   # a backfilled first release
c.execute(f"SELECT * FROM write_cell_dataset($${release('2026-04-01', 3, 300)}$$, '{p}', layout := 'iceberg', mode := 'upsert')").fetchall()  # the April release corrected
every = rows(f"SELECT period, vintage_date, is_revision, min(cpi) FROM read_cell_dataset('{p}', period := '2026-01', vintage := 'all') GROUP BY ALL ORDER BY 2")
assert every == [("2026-01", D("2026-01-20"), False, 50.0), ("2026-01", D("2026-02-01"), True, 0.0), ("2026-01", D("2026-03-01"), True, 100.0), ("2026-01", D("2026-04-01"), True, 300.0)], every
fails(f"SELECT * FROM write_cell_dataset($${release('2026-05-01', 1, 0)}$$, '{p}', layout := 'iceberg', mode := 'append', vintages := false)", "vintages")
fails(f"SELECT * FROM write_cell_dataset($$SELECT * REPLACE (NULL::DATE AS vintage_date) FROM ({release('2026-05-01', 1, 0)})$$, '{d}/nulls', layout := 'iceberg', period_type := 'month', vintages := true)", "no vintage_date")
fails(f"SELECT * FROM write_cell_dataset($$SELECT * FROM ({release('2026-05-01', 1, 0)}) CROSS JOIN range(2)$$, '{d}/dups', layout := 'flat', period_type := 'month', vintages := true)", "duplicate (cell, period, vintage_date)")
fails(f"SELECT * FROM write_cell_dataset($${release('2026-05-01', 1, 0)}$$, '{d}/x', layout := 'flat', period_type := 'month', vintage_date := '2026-05-01')", "vintages := true")
fails(f"SELECT * FROM write_cell_dataset($$SELECT packed_id, 1.0 AS v FROM polygon_to_cells('ID', '{Q}', 12)$$, '{d}/static', vintages := true)", "vintages is for time cubes")

# ingested_at: the time of each write; compaction keeps it (and every vintage)
ing = dict(rows(f"SELECT vintage_date, min(ingested_at) FROM read_cell_dataset('{p}', period := 'all', vintage := 'all') GROUP BY 1"))
assert len(set(ing.values())) >= 3 and all(abs((datetime.now(timezone.utc).replace(tzinfo=None) - t).total_seconds()) < 600 for t in ing.values()), ing
before = rows(f"SELECT gid, period, vintage_date, cpi, ingested_at, is_revision FROM read_cell_dataset('{p}', period := 'all', vintage := 'all') ORDER BY ALL")
c.execute(f"SELECT * FROM compact_cell_dataset('{p}')").fetchall()
assert rows(f"SELECT gid, period, vintage_date, cpi, ingested_at, is_revision FROM read_cell_dataset('{p}', period := 'all', vintage := 'all') ORDER BY ALL") == before
v = {r[0]: (r[1], r[2]) for r in rows(f"SELECT * FROM validate_cell_dataset('{p}')")}
assert all(ok for ok, _ in v.values()) and "vintages" in v and "(cell, period, vintage_date)" in v["unique_cell_periods"][1], v
st = {r[0]: r for r in rows(f"SELECT * FROM cell_dataset_stats('{p}')")}
assert st["cpi"][5] == len(before) and st["cpi"][6] == "manifest", st   # stats cover every stored vintage
assert one(f"SELECT count(*) FROM read_cell_dataset('{p}', period := 'all', vintage := 'all')")[0] == json.loads(one(f"SELECT manifest FROM cell_dataset_info('{p}')")[0])["storage"]["row_count"]

# flat and partitioned: several vintages in one batch; the default vintage date is today (UTC)
batch = f"SELECT * FROM ({release('2026-02-01', 1, 0)}) UNION ALL SELECT * FROM ({release('2026-03-01', 2, 100)})"
for L in ("flat", "partitioned"):
    c.execute(f"SELECT * FROM write_cell_dataset($${batch}$$, '{d}/{L}', layout := '{L}', partition_level := 9, period_type := 'month', {SEM}, vintages := true, period_bounds := true)").fetchall()
    assert rows(f"SELECT period, vintage_date, is_revision, count(*) FROM read_cell_dataset('{d}/{L}', period := 'all', vintage := 'all') GROUP BY ALL ORDER BY 1, 2") == [
        ("2026-01", D("2026-02-01"), False, cells), ("2026-01", D("2026-03-01"), True, cells), ("2026-02", D("2026-03-01"), False, cells)]
    assert all(r[1] for r in rows(f"SELECT * FROM validate_cell_dataset('{d}/{L}')"))
    names = [r[0] for r in rows(f"DESCRIBE SELECT * FROM read_cell_dataset('{d}/{L}')")]
    assert names[-3:] == ["vintage_date", "ingested_at", "is_revision"] and "period_start" in names, names
c.execute(f"SELECT * FROM write_cell_dataset($${release(None, 1, 0, col=False)}$$, '{d}/today', layout := 'flat', period_type := 'month', vintages := true)").fetchall()
assert one(f"SELECT DISTINCT vintage_date FROM read_cell_dataset('{d}/today')") == (datetime.now(timezone.utc).date(),)
# a cube without vintages takes vintage := 'latest' / 'all' and ignores them; vintage_as_of is refused
c.execute(f"SELECT * FROM write_cell_dataset($${release(None, 2, 0, col=False)}$$, '{d}/plain', layout := 'iceberg', partition_level := 9, period_type := 'month')").fetchall()
assert one(f"SELECT count(*) FROM read_cell_dataset('{d}/plain', vintage := 'all', period := 'all')") == (2 * cells,)
fails(f"SELECT * FROM read_cell_dataset('{d}/plain', vintage_as_of := '2026-03-01')", "keep vintages")
print("vintages OK", d)
