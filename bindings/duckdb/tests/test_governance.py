"""Governance on every dataset type: owner, source_name, license, share_policy (internal |
k_anon_only | public) and refresh (once ... quarterly ... irregular) are stored and updated by
write_cell_dataset and update_cell_metadata for manifest 1.0 datasets and time cubes (in
dataset_info) as for manifest 1.1 (its governance block), and shown by cell_dataset_info; free
table properties under `gsq.` (Iceberg table properties, dataset_info for folders) through
properties := '{...}', read back as the JSON column `properties`.

    python tests/test_governance.py build/linux_amd64/geosquare_v2.duckdb_extension
"""
import glob, json, sys, tempfile
import duckdb

ext = sys.argv[1]
d = tempfile.mkdtemp(prefix="gs_gov_")
c = duckdb.connect(config={"allow_unsigned_extensions": "true"})
c.execute(f"LOAD '{ext}'")
one = lambda sql, *p: c.execute(sql, list(p)).fetchone()
A = "polygon_to_cells('ID', 'POLYGON ((106.80 -6.22, 106.81 -6.22, 106.81 -6.21, 106.80 -6.21, 106.80 -6.22))', 12)"
GOV = "owner, source_name, license, share_policy, refresh"


def fails(sql, match=""):
    try:
        c.execute(sql).fetchall()
    except duckdb.Error as e:
        assert match in str(e), (match, str(e))
        return
    raise AssertionError(f"accepted: {sql}")


static = f"SELECT packed_id, (packed_id % 9)::DOUBLE AS people FROM {A}"
cube = f"SELECT packed_id, y AS period, (packed_id % 5)::DOUBLE AS v FROM {A}, (VALUES ('2025-Q4'), ('2026-Q1')) t(y)"
cases = {
    "flat10": (static, "layout := 'flat'"),
    "part10": (static, "layout := 'partitioned', partition_level := 9"),
    "ice10": (static, "layout := 'iceberg', partition_level := 9"),
    "ice11": (static, "layout := 'iceberg', partition_level := 9, manifest_version := '1.1'"),
    "flat11": (static, "layout := 'flat', manifest_version := '1.1'"),
    "cube_flat": (cube, "layout := 'flat', period_type := 'quarter'"),
    "cube_ice": (cube, "layout := 'iceberg', partition_level := 9, period_type := 'quarter'"),
}
for name, (q, opts) in cases.items():
    c.execute(f"SELECT * FROM write_cell_dataset($${q}$$, '{d}/{name}', {opts}, value_semantics := 'COUNT', owner := 'data team', "
              f"source_name := 'BPS', license := 'S0', share_policy := 'k_anon_only', refresh := 'quarterly', "
              f"properties := '{{\"gsq.card_version\": \"2\", \"gsq.licence_code\": \"S0\"}}')").fetchall()
    got = one(f"SELECT {GOV}, properties FROM cell_dataset_info('{d}/{name}')")
    assert got[:5] == ("data team", "BPS", "S0", "k_anon_only", "quarterly"), (name, got)
    assert json.loads(got[5]) == {"gsq.card_version": "2", "gsq.licence_code": "S0"}, (name, got)
    m = json.loads(one(f"SELECT manifest FROM cell_dataset_info('{d}/{name}')")[0])
    info = json.loads(one(f"SELECT dataset_info FROM cell_dataset_info('{d}/{name}')")[0])
    if "11" in name:
        assert m["governance"]["refresh"] == "quarterly" and "governance" not in info, (name, m["governance"], info)
    else:   # the 1.0 contract has no place for it: dataset_info
        assert "governance" not in m and info["governance"]["owner"] == "data team", (name, info)
    if name.startswith("ice") or name == "cube_ice":
        meta = json.loads(open(sorted(glob.glob(f"{d}/{name}/metadata/*.metadata.json"))[-1]).read())
        assert meta["properties"]["gsq.card_version"] == "2" and "properties" not in info, meta["properties"]
    else:
        assert info["properties"] == {"gsq.card_version": "2", "gsq.licence_code": "S0"}, info

# update: governance and properties, without rewriting data (manifest 1.1 folders refuse, as before)
for name in cases:
    sql = (f"SELECT * FROM update_cell_metadata('{d}/{name}', owner := 'ops', share_policy := 'public', "
           f"properties := '{{\"gsq.card_version\": 3, \"gsq.licence_code\": null, \"gsq.reviewed\": true}}')")
    if name == "flat11":
        fails(sql, "manifest 1.1 folder")
        continue
    c.execute(sql).fetchall()
    got = one(f"SELECT {GOV}, properties FROM cell_dataset_info('{d}/{name}')")
    assert got[:5] == ("ops", "BPS", "S0", "public", "quarterly"), (name, got)
    assert json.loads(got[5]) == {"gsq.card_version": "3", "gsq.reviewed": "true"}, (name, got)
# kept by appends, overwrites and compaction
c.execute(f"SELECT * FROM write_cell_dataset($$SELECT packed_id, 1.0 AS people FROM {A.replace('106.80', '106.82').replace('106.81', '106.83')}$$, '{d}/ice10', layout := 'iceberg', mode := 'append')").fetchall()
c.execute(f"SELECT * FROM compact_cell_dataset('{d}/ice10')").fetchall()
c.execute(f"SELECT * FROM write_cell_dataset($${static}$$, '{d}/part10', layout := 'partitioned', partition_level := 9, mode := 'overwrite')").fetchall()
for name in ("ice10", "part10"):
    got = one(f"SELECT {GOV}, properties FROM cell_dataset_info('{d}/{name}')")
    assert got[:5] == ("ops", "BPS", "S0", "public", "quarterly") and json.loads(got[5])["gsq.card_version"] == "3", (name, got)
# a dataset without governance shows NULLs (manifest 1.1: its defaults) and no properties
c.execute(f"SELECT * FROM write_cell_dataset($${static}$$, '{d}/bare', layout := 'flat')").fetchall()
assert one(f"SELECT {GOV}, properties FROM cell_dataset_info('{d}/bare')") == (None, None, None, None, None, "{}")
# checks
for bad, msg in (("share_policy := 'secret'", "share_policy must be one of"), ("refresh := 'hourly'", "refresh must be one of"),
                 ("properties := '{\"card_version\": \"3\"}'", "must start with \"gsq.\""), ("properties := '{\"gsq.\": \"3\"}'", "must start with"),
                 ("properties := '[1]'", "JSON object"), ("properties := '{\"gsq.x\": [1]}'", "text, a number")):
    fails(f"SELECT * FROM update_cell_metadata('{d}/ice10', {bad})", msg)
    fails(f"SELECT * FROM write_cell_dataset($${static}$$, '{d}/never', {bad})", msg)
print("governance OK", d)
