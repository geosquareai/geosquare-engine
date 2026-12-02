"""Compatibility with another build (the published one): existing calls return the same rows, and
tables the new build writes stay readable by the other build.

    python tests/test_compat_published.py build/linux_amd64/geosquare_v2.duckdb_extension <other build>

The other build is e.g. the published 0.1.0 for the same DuckDB version:
    https://geosquare-static.s3.ap-southeast-3.amazonaws.com/geosquare-v2/v<duckdb>/linux_amd64/geosquare_v2.duckdb_extension.gz
Each build runs in its own process (an extension name loads once per process).

1. Tables written by the other build, and by this build with default options: a battery of
   existing calls (no new parameters) gives the same rows on both builds. Rows are compared in
   order when the call sorts them (ORDER BY or a roll-up), else as sets: query_cell_dataset now
   returns area rows sorted by packed_id. The one intended difference, a time cube read without
   a period (latest period now, the whole cube before), is checked separately.
2. Tables written by this build with each new write option (embed_manifest := false,
   default_period, stored space rules, time_aggregation sum) read on the other build.
3. The 0.3.0 options (week and quarter cubes, period_bounds, vintages, snapshot tags, governance
   and gsq.* properties on 1.0 datasets, refresh 'quarterly', float column defaults of alter):
   what the other build can read, and what its writes do to such tables. Printed as a table;
   the reads that must keep working are asserted, as are the documented refusals.
"""
import json, os, subprocess, sys, tempfile

new_ext, old_ext = os.path.abspath(sys.argv[1]), os.path.abspath(sys.argv[2])
d = tempfile.mkdtemp(prefix="gs_compat_")
A = "POLYGON ((106.78 -6.24, 106.84 -6.24, 106.84 -6.18, 106.78 -6.18, 106.78 -6.24))"
Q = "POLYGON ((106.80 -6.225, 106.83 -6.225, 106.83 -6.195, 106.80 -6.195, 106.80 -6.225))"
SRC = f"SELECT packed_id, (packed_id % 97)::DOUBLE AS people, (packed_id % 13)::DOUBLE / 10 AS score FROM polygon_to_cells('ID', '{A}', 12)"
SEM = '{"people": "COUNT", "score": "MEASUREMENT"}'
CUBE = f"""SELECT packed_id, p.period, (packed_id % 11)::DOUBLE + p.i AS rain, (packed_id % 3)::BIGINT AS storms
  FROM polygon_to_cells('ID', '{A}', 12), (SELECT strftime(DATE '2026-01-01' + INTERVAL (i) DAY, '%Y-%m-%d') AS period, i FROM range(5) t(i)) p"""
CSEM = '{"rain": "MEASUREMENT", "storms": "COUNT"}'

WRITE = {
    # (name, query, options) written by each build into <root>/<build>/<name>
    "ice": (SRC, f"layout := 'iceberg', partition_level := 9, value_semantics := '{SEM}'"),
    "part": (SRC, f"layout := 'partitioned', partition_level := 9, value_semantics := '{SEM}'"),
    "flat": (SRC, f"layout := 'flat', value_semantics := '{SEM}'"),
    "km": (f"SELECT left(gid, 9) AS gid, sum(people) AS people FROM ({SRC.replace('packed_id,', 'packed_id, packed_to_gid(packed_id) AS gid,')}) GROUP BY 1",
           "layout := 'iceberg', partition_level := 7, domain_code := 'ID', value_semantics := 'COUNT'"),
    "cube": (CUBE, f"layout := 'iceberg', partition_level := 9, period_type := 'day', value_semantics := '{CSEM}', time_aggregation := 'mean'"),
}
NEW_ONLY = {
    "ice_nokv": (SRC, f"layout := 'iceberg', partition_level := 9, value_semantics := '{SEM}', embed_manifest := false"),
    "ice_rules": (SRC, f"layout := 'iceberg', partition_level := 9, value_semantics := '{SEM}', space_aggregation := '{{\"score\": \"max\"}}'"),
    "flat_rules": (SRC, f"layout := 'flat', value_semantics := '{SEM}', space_aggregation := '{{\"score\": \"max\"}}'"),
    "cube_new": (CUBE, f"layout := 'iceberg', partition_level := 9, period_type := 'day', value_semantics := '{CSEM}', "
                       "time_aggregation := 'sum', default_period := '2026-01-02', space_aggregation := '{\"rain\": \"weighted_mean\"}', space_weight := '{\"rain\": \"area\"}', embed_manifest := false"),
}


def battery(t):
    """Existing calls on the tables under `t`: (label, sql, ordered)."""
    ice, part, flat, km, cube = (f"{t}/{n}" for n in ("ice", "part", "flat", "km", "cube"))
    out = []
    for p in (ice, part, flat):
        n = os.path.basename(p)
        out += [
            (f"{n} read", f"SELECT * FROM read_cell_dataset('{p}')", False),
            (f"{n} polygon", f"SELECT * FROM query_cell_dataset('{p}', geometry := '{Q}')", False),
            (f"{n} bbox", f"SELECT * FROM query_cell_dataset('{p}', bbox := [106.80, -6.22, 106.82, -6.20])", False),
            (f"{n} line", f"SELECT * FROM query_cell_dataset('{p}', geometry := 'LINESTRING (106.80 -6.20, 106.82 -6.21)')", False),
            (f"{n} points", f"SELECT * FROM query_cell_dataset('{p}', geometry := 'MULTIPOINT ((106.81 -6.21), (106.811 -6.211))')", False),
            (f"{n} radius", f"SELECT * FROM query_cell_dataset('{p}', geometry := 'POINT (106.81 -6.21)', radius_m := 500)", False),
            (f"{n} rollup", f"SELECT * FROM query_cell_dataset('{p}', geometry := '{Q}', rollup_level := 9, rollup_rule := '{{\"score\": \"max\"}}')", True),
            (f"{n} read rollup", f"SELECT * FROM read_cell_dataset('{p}', rollup_level := 8, rollup_rule := '{{\"score\": \"min\"}}')", True),
            (f"{n} wkt", f"SELECT gid, cell_geometry FROM query_cell_dataset('{p}', bbox := [106.80, -6.22, 106.81, -6.21], with_geometry := 'wkt')", False),
            (f"{n} columns", f"SELECT * FROM cell_dataset_columns('{p}')", True),
            (f"{n} validate", f"SELECT * FROM validate_cell_dataset('{p}')", True),
            (f"{n} stats", f"SELECT * FROM cell_dataset_stats('{p}')", True),
        ]
    out += [
        ("multi same level", f"SELECT * FROM query_cell_datasets(['{ice}', '{part}'], geometry := '{Q}')", True),
        ("multi fill_nulls false", f"SELECT * FROM query_cell_datasets(['{ice}', '{flat}'], geometry := '{Q}', fill_nulls := false)", True),
        ("multi rollup mixed levels", f"SELECT * FROM query_cell_datasets(['{ice}', '{km}'], geometry := '{Q}', rollup_level := 9, rollup_rule := '{{\"score\": \"max\"}}')", True),
        ("cube period", f"SELECT * FROM read_cell_dataset('{cube}', period := '2026-01-02')", False),
        ("cube range area", f"SELECT * FROM query_cell_dataset('{cube}', geometry := '{Q}', period_from := '2026-01-02', period_to := '2026-01-04')", False),
        ("cube rollup all", f"SELECT * FROM read_cell_dataset('{cube}', time_rollup := 'all')", True),
        ("cube month space", f"SELECT * FROM query_cell_dataset('{cube}', geometry := '{Q}', time_rollup := 'month', rollup_level := 9)", True),
        ("cube + static", f"SELECT * FROM query_cell_datasets(['{cube}', '{ice}'], geometry := '{Q}', period := '2026-01-03')", True),
        ("cube info", f"SELECT period_type, period_start, period_end FROM cell_dataset_info('{cube}')", True),
    ]
    return out


RUNNER = r'''
import duckdb, json, sys
ext, root, mode, payload = sys.argv[1], sys.argv[2], sys.argv[3], json.loads(sys.argv[4])
c = duckdb.connect(config={"allow_unsigned_extensions": "true"})
c.execute(f"LOAD '{ext}'")
out = {}
if mode == "write":
    for name, (query, opts) in payload.items():
        c.execute(f"SELECT * FROM write_cell_dataset($${query}$$, '{root}/{name}', {opts})").fetchall()
elif mode == "sql":
    for label, sql in payload:
        try:
            out[label] = {"rows": [[str(v) for v in r] for r in c.execute(sql).fetchall()]}
        except Exception as e:
            out[label] = {"error": str(e).split("\n")[0]}
else:
    for label, sql, ordered in payload:
        try:
            rows = [[str(v) if isinstance(v, float) and v != v else (round(v, 9) if isinstance(v, float) else v) for v in r] for r in c.execute(sql).fetchall()]
            cols = [x[0] for x in c.description]
            out[label] = {"cols": cols, "rows": rows if ordered else sorted(rows, key=repr), "ordered": ordered}
        except Exception as e:
            out[label] = {"error": str(e).split("\n")[0]}
print(json.dumps(out, default=str))
'''


def run(ext, root, mode, payload):
    r = subprocess.run([sys.executable, "-c", RUNNER, ext, root, mode, json.dumps(payload)], capture_output=True, text=True)
    if r.returncode != 0:
        raise AssertionError(r.stderr[-2000:])
    return json.loads(r.stdout.strip().splitlines()[-1])


def normalise(res, root):
    # validate/stats mention the folder; the time and created_at fields differ per write
    s = json.dumps(res).replace(root, "<root>")
    return json.loads(s)


for writer, ext in (("old", old_ext), ("new", new_ext)):
    os.makedirs(f"{d}/{writer}")
    run(ext, f"{d}/{writer}", "write", WRITE)
run(new_ext, f"{d}/new", "write", NEW_ONLY)

# 1. the same existing calls, both builds, on tables written by either build
diffs = []
for writer in ("old", "new"):
    t = f"{d}/{writer}"
    calls = battery(t)
    a, b = run(old_ext, t, "read", calls), run(new_ext, t, "read", calls)
    for label, _, _ in calls:
        x, y = normalise(a[label], t), normalise(b[label], t)
        if x != y:
            diffs.append((writer, label, json.dumps(x)[:300], json.dumps(y)[:300]))
for w, label, x, y in diffs:
    print(f"DIFF [{w}-written] {label}\n  other: {x}\n  new:   {y}")
assert not diffs, f"{len(diffs)} existing calls differ"

# the intended change: a time cube read without period returns the latest period (was: all)
t = f"{d}/old"
probe = [("bare", f"SELECT count(*), count(DISTINCT period), max(period) FROM read_cell_dataset('{t}/cube')", True)]
before, after = run(old_ext, t, "read", probe)["bare"]["rows"], run(new_ext, t, "read", probe)["bare"]["rows"]
assert after[0][1] == 1 and after[0][2] == "2026-01-05", (before, after)

# 2. tables written with the new options, read by the other build
n = f"{d}/new"
calls = [
    ("nokv read", f"SELECT count(*), sum(people), sum(score) FROM read_cell_dataset('{n}/ice_nokv')", True),
    ("nokv area", f"SELECT count(*), sum(people * coverage_ratio) FROM query_cell_dataset('{n}/ice_nokv', geometry := '{Q}')", True),
    ("nokv validate", f"SELECT bool_and(ok) FROM validate_cell_dataset('{n}/ice_nokv')", True),
    ("rules read", f"SELECT count(*), sum(people) FROM read_cell_dataset('{n}/ice_rules')", True),
    ("rules info", f"SELECT title IS NULL FROM cell_dataset_info('{n}/ice_rules')", True),
    ("flat rules read", f"SELECT count(*), sum(people) FROM read_cell_dataset('{n}/flat_rules')", True),
    ("flat rules validate", f"SELECT bool_and(ok) FROM validate_cell_dataset('{n}/flat_rules')", True),
    ("cube_new read day", f"SELECT count(*), sum(rain) FROM read_cell_dataset('{n}/cube_new', period := '2026-01-02')", True),
    ("cube_new validate", f"SELECT bool_and(ok) FROM validate_cell_dataset('{n}/cube_new')", True),
    ("cube_new columns", f"SELECT \"column\", time_aggregation FROM cell_dataset_columns('{n}/cube_new')", True),
]
old_r, new_r = run(old_ext, n, "read", calls), run(new_ext, n, "read", calls)
for label, _, _ in calls:
    assert "error" not in old_r[label], (label, old_r[label])
    assert old_r[label] == new_r[label], (label, old_r[label], new_r[label])
# what the other build cannot do with them: a time roll-up of a 'sum' MEASUREMENT, the stored rules
limits = [
    ("cube_new sum rollup", f"SELECT * FROM read_cell_dataset('{n}/cube_new', time_rollup := 'all')", True),
    ("stored rule rollup", f"SELECT * FROM read_cell_dataset('{n}/ice_rules', rollup_level := 9)", True),
]
old_l, new_l = run(old_ext, n, "read", limits), run(new_ext, n, "read", limits)
assert "error" not in new_l["cube_new sum rollup"] and "error" not in new_l["stored rule rollup"], new_l

# 3. the 0.3.0 options on the other build
WEEK = f"""SELECT packed_id, strftime(DATE '2026-01-05' + INTERVAL (7 * i) DAY, '%G-W%V') AS period, (packed_id % 11 + i)::DOUBLE AS rain
  FROM polygon_to_cells('ID', '{A}', 12), range(4) t(i)"""
QUART = f"SELECT packed_id, '2026-Q' || (i + 1)::VARCHAR AS period, (packed_id % 11 + i)::DOUBLE AS rain FROM polygon_to_cells('ID', '{A}', 12), range(3) t(i)"
VINT = CUBE.replace("AS storms", "AS storms, DATE '2026-02-01' AS vintage_date")
GOV = "owner := 'data team', license := 'S0', share_policy := 'internal', refresh := 'quarterly', properties := '{\"gsq.card_version\": \"3\"}'"
V3 = {
    "c_week": (WEEK, "layout := 'iceberg', partition_level := 9, period_type := 'week', value_semantics := 'MEASUREMENT', time_aggregation := 'mean'"),
    "c_quarter": (QUART, "layout := 'partitioned', partition_level := 9, period_type := 'quarter', value_semantics := 'MEASUREMENT', time_aggregation := 'mean'"),
    "c_bounds": (CUBE, f"layout := 'iceberg', partition_level := 9, period_type := 'day', value_semantics := '{CSEM}', time_aggregation := 'mean', period_bounds := true"),
    "c_bounds_flat": (CUBE, f"layout := 'flat', period_type := 'day', value_semantics := '{CSEM}', time_aggregation := 'mean', period_bounds := true"),
    "c_vint": (VINT, f"layout := 'iceberg', partition_level := 9, period_type := 'day', value_semantics := '{CSEM}', time_aggregation := 'mean', vintages := true"),
    "gov_ice": (SRC, f"layout := 'iceberg', partition_level := 9, value_semantics := '{SEM}', {GOV}"),
    "gov_flat": (SRC, f"layout := 'flat', value_semantics := '{SEM}', {GOV}"),
    "gov_11": (SRC, f"layout := 'iceberg', partition_level := 9, value_semantics := '{SEM}', manifest_version := '1.1', {GOV}"),
    "tagged": (SRC, f"layout := 'iceberg', partition_level := 9, value_semantics := '{SEM}'"),
    "altered": (SRC, f"layout := 'iceberg', partition_level := 9, value_semantics := '{SEM}'"),
    "tagged2": (SRC, f"layout := 'iceberg', partition_level := 9, value_semantics := '{SEM}'"),
}
v3 = f"{d}/v3"
os.makedirs(v3)
run(new_ext, v3, "write", V3)
second = CUBE.replace("AS storms", "AS storms, DATE '2026-03-01' AS vintage_date").replace("+ p.i AS rain", "+ p.i + 100 AS rain")
run(new_ext, v3, "sql", [
    ("vint2", f"SELECT * FROM write_cell_dataset($${second}$$, '{v3}/c_vint', layout := 'iceberg', mode := 'append')"),
    ("tag", f"SELECT * FROM tag_cell_dataset('{v3}/tagged', tag := 'release-1')"),
    ("tag2", f"SELECT * FROM tag_cell_dataset('{v3}/tagged2', tag := 'release-1')"),
    ("over2", f"SELECT * FROM write_cell_dataset($$SELECT packed_id, people * 2 AS people, score FROM read_cell_dataset('{v3}/tagged2')$$, '{v3}/tagged2', layout := 'iceberg', mode := 'overwrite')"),
    ("over", f"SELECT * FROM write_cell_dataset($$SELECT packed_id, people * 2 AS people, score FROM read_cell_dataset('{v3}/tagged')$$, '{v3}/tagged', layout := 'iceberg', mode := 'overwrite')"),
    ("alter", f"SELECT * FROM alter_cell_dataset('{v3}/altered', add_columns := '{{\"weight\": \"DOUBLE\"}}')"),
])
reads = [
    ("week read", f"SELECT count(*), sum(rain) FROM read_cell_dataset('{v3}/c_week', period := 'all')", True),
    ("quarter read", f"SELECT count(*), sum(rain) FROM read_cell_dataset('{v3}/c_quarter', period := 'all')", True),
    ("bounds read day", f"SELECT count(*), sum(rain) FROM read_cell_dataset('{v3}/c_bounds', period := '2026-01-02')", True),
    ("bounds area", f"SELECT count(*), sum(rain * coverage_ratio) FROM query_cell_dataset('{v3}/c_bounds', geometry := '{Q}', period_from := '2026-01-02', period_to := '2026-01-04')", True),
    ("bounds rollup", f"SELECT count(*), sum(rain), sum(storms) FROM read_cell_dataset('{v3}/c_bounds', time_rollup := 'month')", True),
    ("bounds flat read", f"SELECT count(*), sum(rain) FROM read_cell_dataset('{v3}/c_bounds_flat', period := '2026-01-03')", True),
    ("bounds columns", f"SELECT list(column_name ORDER BY column_name) FROM (DESCRIBE SELECT * FROM read_cell_dataset('{v3}/c_bounds'))", True),
    ("bounds validate", f"SELECT bool_and(ok) FROM validate_cell_dataset('{v3}/c_bounds')", True),
    ("vintages bare read", f"SELECT count(*), count(DISTINCT packed_id), sum(rain) FROM read_cell_dataset('{v3}/c_vint')", True),
    ("vintages day", f"SELECT count(*), sum(rain) FROM read_cell_dataset('{v3}/c_vint', period := '2026-01-02')", True),
    ("vintages validate", f"SELECT bool_and(ok) FROM validate_cell_dataset('{v3}/c_vint')", True),
    ("gov iceberg read", f"SELECT count(*), sum(people) FROM read_cell_dataset('{v3}/gov_ice')", True),
    ("gov flat read", f"SELECT count(*), sum(people) FROM read_cell_dataset('{v3}/gov_flat')", True),
    ("gov flat validate", f"SELECT bool_and(ok) FROM validate_cell_dataset('{v3}/gov_flat')", True),
    ("gov info", f"SELECT title, row_count FROM cell_dataset_info('{v3}/gov_flat')", True),
    ("1.1 quarterly read", f"SELECT count(*), sum(people) FROM read_cell_dataset('{v3}/gov_11')", True),
    ("1.1 quarterly validate", f"SELECT bool_and(ok) FROM validate_cell_dataset('{v3}/gov_11')", True),
    ("tagged read", f"SELECT count(*), sum(people) FROM read_cell_dataset('{v3}/tagged')", True),
    ("altered read", f"SELECT count(*), sum(people), sum(weight) FROM read_cell_dataset('{v3}/altered')", True),
    ("altered area", f"SELECT count(*), sum(weight) FROM query_cell_dataset('{v3}/altered', geometry := '{Q}')", True),
]
old3, new3 = run(old_ext, v3, "read", reads), run(new_ext, v3, "read", reads)
# writes of the other build on these tables, then what the new build sees
more = SRC.replace("106.78", "106.70").replace("106.84 -6.24, 106.84 -6.18", "106.72 -6.24, 106.72 -6.18")
old_w = run(old_ext, v3, "sql", [
    ("append to tagged", f"SELECT * FROM write_cell_dataset($${more}$$, '{v3}/tagged', layout := 'iceberg', mode := 'append')"),
    ("append to gov", f"SELECT * FROM write_cell_dataset($${more}$$, '{v3}/gov_ice', layout := 'iceberg', mode := 'append')"),
    ("append to bounds cube", f"SELECT * FROM write_cell_dataset($${CUBE.replace('range(5)', 'range(5, 6)')}$$, '{v3}/c_bounds', layout := 'iceberg', mode := 'append')"),
    ("append vintage", f"SELECT * FROM write_cell_dataset($${VINT.replace('2026-02-01', '2026-04-01')}$$, '{v3}/c_vint', layout := 'iceberg', mode := 'append')"),
    ("expire on tagged table", f"SELECT snapshots_expired FROM expire_snapshots('{v3}/tagged2', retain_last := 1, dry_run := false)"),
])
after = run(new_ext, v3, "sql", [
    ("tags after other-build append", f"SELECT list(t) FROM (SELECT unnest(tags) AS t FROM cell_dataset_snapshots('{v3}/tagged'))"),
    ("tag read after other-build append", f"SELECT count(*) FROM read_cell_dataset('{v3}/tagged', snapshot_tag := 'release-1')"),
    ("gov after other-build append", f"SELECT owner, properties FROM cell_dataset_info('{v3}/gov_ice')"),
    ("tags after other-build expire", f"SELECT list(t) FROM (SELECT unnest(tags) AS t FROM cell_dataset_snapshots('{v3}/tagged2'))"),
    ("snapshots after other-build expire", f"SELECT count(*) FROM cell_dataset_snapshots('{v3}/tagged2')"),
])
print(f"\n0.3.0 options read by the other build ({os.path.dirname(old_ext)}):")
for label, _, _ in reads:
    o, n = old3[label], new3[label]
    same_rows = "error" not in o and o.get("rows") == n.get("rows")
    print(f"  {label:24s} other: {('same rows' if same_rows else o.get('error', o.get('rows')))!s:.110}")
for label, r in old_w.items():
    print(f"  other build {label:28s}: {r.get('error', 'ok')[:110]}")
for label, r in after.items():
    print(f"  new build, {label:30s}: {r.get('error', r.get('rows'))}")
must_read = ["bounds read day", "bounds area", "bounds flat read", "gov iceberg read", "gov flat read",
             "gov flat validate", "gov info", "1.1 quarterly read", "1.1 quarterly validate", "tagged read", "altered read", "altered area"]
for label in must_read:
    assert "error" not in old3[label] and old3[label] == new3[label], (label, old3[label], new3[label])
if "error" not in old3["week read"]:
    # the other build is 0.3.0 or later: it knows every 0.3.0 option
    for label, _, _ in reads:
        assert "error" not in old3[label] and old3[label] == new3[label], (label, old3[label], new3[label])
    assert all("error" not in r for r in old_w.values()), old_w
    assert after["tags after other-build append"]["rows"] == [["['release-1']"]] and after["tags after other-build expire"]["rows"] == [["['release-1']"]], after
else:
    for label in ("week read", "quarter read"):     # new period types: refused by builds before 0.3.0
        assert "unknown period_type" in old3[label].get("error", ""), (label, old3[label])
    assert "error" in old_w["append to bounds cube"], old_w   # the other build cannot append without the bounds columns
    # documented limits of builds before 0.3.0: time_rollup groups by the bounds too (one row per
    # day), no vintage is picked, writes reset the refs (tags) and expire drops tagged snapshots
    assert old3["bounds rollup"]["rows"][0][0] > new3["bounds rollup"]["rows"][0][0], old3["bounds rollup"]
    assert old3["vintages day"]["rows"][0][0] == 2 * new3["vintages day"]["rows"][0][0], (old3["vintages day"], new3["vintages day"])
    assert after["tags after other-build append"]["rows"] == [["None"]] and after["tags after other-build expire"]["rows"] == [["None"]], after
assert "error" not in old_w["append to gov"] and "gsq.card_version" in after["gov after other-build append"]["rows"][0][1], (old_w, after)
print("compat OK:", len(battery(d)) * 2, "existing calls identical on both builds;",
      "other build on new options:", {k: v.get("error", "ok")[:90] for k, v in old_l.items()}, d)
