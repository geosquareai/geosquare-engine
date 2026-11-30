"""Snapshot tags (design rule 11, "pin what you deliver"): tag_cell_dataset / untag_cell_dataset
write standard Iceberg `refs` of type tag; reads take snapshot_tag := '...'; every write, metadata
update, alter and compaction keeps the tags; expire_snapshots never removes a tagged snapshot or
its files; cell_dataset_snapshots lists snapshots with their tags.

    python tests/test_snapshot_tags.py build/linux_amd64/geosquare_v2.duckdb_extension
"""
import glob, json, os, sys, tempfile
import duckdb

ext = sys.argv[1]
d = tempfile.mkdtemp(prefix="gs_tags_")
c = duckdb.connect(config={"allow_unsigned_extensions": "true"})
c.execute(f"LOAD '{ext}'; LOAD iceberg")
rows = lambda sql, *p: c.execute(sql, list(p)).fetchall()
one = lambda sql, *p: c.execute(sql, list(p)).fetchone()
area = lambda x: f"polygon_to_cells(''ID'', ''POLYGON (({x} -6.22, {x + 0.01} -6.22, {x + 0.01} -6.21, {x} -6.21, {x} -6.22))'', 12)"
Q = "POLYGON ((106.802 -6.218, 106.806 -6.218, 106.806 -6.214, 106.802 -6.214, 106.802 -6.218))"


def fails(sql, match=""):
    try:
        c.execute(sql).fetchall()
    except duckdb.Error as e:
        assert match in str(e), (match, str(e))
        return
    raise AssertionError(f"accepted: {sql}")


p = f"{d}/t"
write = lambda q, mode: c.execute(f"SELECT * FROM write_cell_dataset('{q}', '{p}', layout := 'iceberg', partition_level := 9, mode := '{mode}')").fetchall()
refs = lambda: json.loads(open(sorted(glob.glob(f"{p}/metadata/*.metadata.json"))[-1]).read())["refs"]
write(f"SELECT packed_id, 1.0 AS v FROM {area(106.80)}", "create")
s1 = one(f"SELECT snapshot_id FROM cell_dataset_snapshots('{p}')")[0]
r = one(f"SELECT * FROM tag_cell_dataset('{p}', tag := 'release-2026-10')")
assert r[1:3] == ("release-2026-10", str(s1)), r
assert refs()["release-2026-10"] == {"snapshot-id": s1, "type": "tag"} and refs()["main"]["type"] == "branch"
v1 = one(f"SELECT count(*), sum(v) FROM read_cell_dataset('{p}')")
write(f"SELECT packed_id, 2.0 AS v FROM {area(106.80)}", "overwrite")
write(f"SELECT packed_id, 3.0 AS v FROM {area(106.82)}", "append")
snaps = rows(f"SELECT * FROM cell_dataset_snapshots('{p}')")
assert [s[2] for s in snaps] == ["append", "overwrite", "append"] and [s[6] for s in snaps] == [False, False, True], snaps
assert snaps[0][7] == ["release-2026-10"] and snaps[1][7] == [] and snaps[2][5] == snaps[1][0], snaps
assert [s[3] for s in snaps] == [v1[0], v1[0], 2 * v1[0]] or snaps[2][3] > snaps[1][3], snaps
s2, s3 = snaps[1][0], snaps[2][0]
c.execute(f"SELECT * FROM tag_cell_dataset('{p}', tag := 'delivery-42', snapshot_id := {s2})").fetchall()
c.execute(f"SELECT * FROM tag_cell_dataset('{p}', tag := 'release-2026-11')").fetchall()
assert one(f"SELECT tags FROM cell_dataset_snapshots('{p}') WHERE snapshot_id = {s3}") == (["release-2026-11"],)
# reads by tag
assert one(f"SELECT count(*), sum(v) FROM read_cell_dataset('{p}', snapshot_tag := 'release-2026-10')") == v1
assert one(f"SELECT DISTINCT v FROM query_cell_dataset('{p}', geometry := '{Q}', snapshot_tag := 'delivery-42')") == (2.0,)
assert one(f"SELECT DISTINCT v FROM query_cell_datasets(['{p}'], geometry := '{Q}', snapshot_tag := 'release-2026-10')") == (1.0,)
assert one(f"SELECT count(*) FROM iceberg_scan('{p}', snapshot_from_id := {s1})")[0] == v1[0]
fails(f"SELECT * FROM read_cell_dataset('{p}', snapshot_tag := 'nope')", "no tag")
fails(f"SELECT * FROM read_cell_dataset('{p}', snapshot_tag := 'release-2026-10', snapshot_id := {s1})", "one of snapshot_id")
assert one(f"SELECT count(*), sum(v) FROM read_cell_dataset('{p}', snapshot_tag := 'main')") == one(f"SELECT count(*), sum(v) FROM read_cell_dataset('{p}')")  # any ref
# tags do not move; main is not a tag; the snapshot must exist
c.execute(f"SELECT * FROM tag_cell_dataset('{p}', tag := 'release-2026-10', snapshot_id := {s1})").fetchall()   # same snapshot: kept
fails(f"SELECT * FROM tag_cell_dataset('{p}', tag := 'release-2026-10')", "do not move")
fails(f"SELECT * FROM tag_cell_dataset('{p}', tag := 'main')", "branch")
fails(f"SELECT * FROM tag_cell_dataset('{p}', tag := 'x', snapshot_id := 12345)", "not in the table")
fails(f"SELECT * FROM untag_cell_dataset('{p}', tag := 'nope')", "no tag")
fails(f"SELECT * FROM untag_cell_dataset('{p}', tag := 'main')", "branch")
fails(f"SELECT * FROM tag_cell_dataset('{p}')", "pass tag")
# every change of the table keeps the tags
c.execute(f"SELECT * FROM update_cell_metadata('{p}', title := 'Tagged')").fetchall()
c.execute(f"SELECT * FROM alter_cell_dataset('{p}', add_columns := '{{\"w\": \"DOUBLE\"}}')").fetchall()
write(f"SELECT packed_id, 4.0 AS v, 0.0 AS w FROM {area(106.84)}", "append")
c.execute(f"SELECT * FROM compact_cell_dataset('{p}')").fetchall()
assert {k: v["snapshot-id"] for k, v in refs().items() if v["type"] == "tag"} == {"release-2026-10": s1, "delivery-42": s2, "release-2026-11": s3}, refs()
# expire_snapshots keeps tagged snapshots and their files beyond retain_last
n_snaps = one(f"SELECT count(*) FROM cell_dataset_snapshots('{p}')")[0]
r = one(f"SELECT * FROM expire_snapshots('{p}', retain_last := 1, dry_run := false)")
assert int(r[0]) == 4 and int(r[1]) == n_snaps - 4, (r, n_snaps)   # current + three tagged
assert one(f"SELECT count(*), sum(v) FROM read_cell_dataset('{p}', snapshot_tag := 'release-2026-10')") == v1
assert one(f"SELECT DISTINCT v FROM read_cell_dataset('{p}', snapshot_tag := 'delivery-42')") == (2.0,)
assert one(f"SELECT count(*) FROM iceberg_scan('{p}', snapshot_from_id := {s1})")[0] == v1[0]
assert all(r[1] for r in rows(f"SELECT * FROM validate_cell_dataset('{p}')"))
# untag, then the snapshot can be expired
c.execute(f"SELECT * FROM untag_cell_dataset('{p}', tag := 'release-2026-10')").fetchall()
assert "release-2026-10" not in refs()
r = one(f"SELECT * FROM expire_snapshots('{p}', retain_last := 1, dry_run := false)")
assert int(r[1]) == 1, r
fails(f"SELECT * FROM read_cell_dataset('{p}', snapshot_tag := 'release-2026-10')", "no tag")
assert [s[7] for s in rows(f"SELECT * FROM cell_dataset_snapshots('{p}')")] == [["delivery-42"], ["release-2026-11"], []]
# folders have no snapshots
c.execute(f"SELECT * FROM write_cell_dataset('SELECT packed_id, 1.0 AS v FROM {area(106.80)}', '{d}/flat')").fetchall()
fails(f"SELECT * FROM tag_cell_dataset('{d}/flat', tag := 'x')", "Iceberg")
fails(f"SELECT * FROM cell_dataset_snapshots('{d}/flat')", "Iceberg")
fails(f"SELECT * FROM read_cell_dataset('{d}/flat', snapshot_tag := 'x')", "Iceberg")
print("snapshot tags OK", d)
