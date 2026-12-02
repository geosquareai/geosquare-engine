"""Other engines on the Iceberg metadata this writer produces (needs pyiceberg[pyarrow]): a cube
with period bounds, vintages, a snapshot tag, the truncate(packed_id) partition, an upsert, a
compaction and an altered schema, read by pyiceberg (StaticTable, as a catalog registered by
metadata pointer would) and by DuckDB's own iceberg reader: types and field ids, rows, refs and
reads by tag, partition and metric pruning on packed_id, period_start and vintage_date, sort order,
schema evolution.

    python tests/test_iceberg_engines.py build/linux_amd64/geosquare_v2.duckdb_extension
"""
import glob, json, sys, tempfile
from datetime import date, datetime
import duckdb
import pyarrow.compute as pc
from pyiceberg.expressions import And, EqualTo, GreaterThanOrEqual, LessThan
from pyiceberg.table import StaticTable
from pyiceberg.table.refs import SnapshotRefType
from pyiceberg.types import BooleanType, DateType, DoubleType, LongType, StringType, TimestampType
from pyiceberg.transforms import TruncateTransform

ext = sys.argv[1]
d = tempfile.mkdtemp(prefix="gs_engines_")
c = duckdb.connect(config={"allow_unsigned_extensions": "true"})
c.execute(f"LOAD '{ext}'; LOAD iceberg")
rows = lambda sql, *p: c.execute(sql, list(p)).fetchall()
one = lambda sql, *p: c.execute(sql, list(p)).fetchone()
W = "POLYGON ((106.80 -6.23, 106.83 -6.23, 106.83 -6.20, 106.80 -6.20, 106.80 -6.23))"
p = f"{d}/cpi"
latest_meta = lambda: sorted(glob.glob(f"{p}/metadata/*.metadata.json"))[-1]


def release(vintage, months, add):
    return f"""SELECT packed_id, strftime(DATE '2026-01-01' + INTERVAL (i) MONTH, '%Y-%m') AS period,
  (packed_id % 7 + 10 * i + {add})::DOUBLE AS cpi, (packed_id % 3)::BIGINT AS shops, DATE '{vintage}' AS vintage_date
FROM polygon_to_cells('ID', '{W}', 12), range({months}) t(i)"""


c.execute(f"SELECT * FROM write_cell_dataset($${release('2026-02-01', 1, 0)}$$, '{p}', layout := 'iceberg', partition_level := 8, period_type := 'month', "
          "value_semantics := '{\"cpi\": \"MEASUREMENT\", \"shops\": \"COUNT\"}', time_aggregation := 'mean', period_bounds := true, vintages := true)").fetchall()
c.execute(f"SELECT * FROM write_cell_dataset($${release('2026-03-01', 2, 100)}$$, '{p}', layout := 'iceberg', mode := 'append')").fetchall()
c.execute(f"SELECT * FROM tag_cell_dataset('{p}', tag := 'release-2026-03')").fetchall()
c.execute(f"SELECT * FROM write_cell_dataset($${release('2026-04-01', 3, 200)}$$, '{p}', layout := 'iceberg', mode := 'append')").fetchall()
appended = one(f"SELECT snapshot_id FROM cell_dataset_snapshots('{p}') WHERE is_current")[0]   # one vintage per file
c.execute(f"SELECT * FROM write_cell_dataset($${release('2026-04-01', 1, 250)}$$, '{p}', layout := 'iceberg', mode := 'upsert')").fetchall()
c.execute(f"SELECT * FROM update_cell_metadata('{p}', owner := 'macro team', properties := '{{\"gsq.card_version\": \"3\", \"gsq.licence_code\": \"S0\"}}')").fetchall()

t = StaticTable.from_metadata(latest_meta())
ty = {f.name: f.field_type for f in t.schema().fields}
assert ty["period_start"] == TimestampType() and ty["period_end"] == TimestampType(), ty
assert ty["vintage_date"] == DateType() and ty["ingested_at"] == TimestampType() and ty["is_revision"] == BooleanType(), ty
assert ty["packed_id"] == LongType() and ty["period"] == StringType() and ty["cpi"] == DoubleType(), ty
ids = [f.field_id for f in t.schema().fields]
assert len(set(ids)) == len(ids) and t.metadata.last_column_id >= max(ids), ids
assert t.metadata.format_version == 2 and t.properties["gsq.card_version"] == "3" and t.properties["gsq.licence_code"] == "S0"
spec = t.spec()
assert len(spec.fields) == 1 and isinstance(spec.fields[0].transform, TruncateTransform) and t.schema().find_field(spec.fields[0].source_id).name == "packed_id"
assert [t.schema().find_field(f.source_id).name for f in t.sort_order().fields] == ["packed_id"]

# every row, as DuckDB reads every vintage
key = ["gid", "period", "vintage_date", "cpi", "shops", "period_start", "period_end", "is_revision", "ingested_at"]
arrow = t.scan().to_arrow()
mine = sorted(rows(f"SELECT {', '.join(key)} FROM read_cell_dataset('{p}', period := 'all', vintage := 'all')"))
theirs = sorted(zip(*[arrow.column(k).to_pylist() for k in key]))
assert theirs == mine and len(mine) == one(f"SELECT count(*) FROM iceberg_scan('{p}')")[0], (len(theirs), len(mine))
assert arrow.schema.field("period_start").type.tz is None   # Iceberg timestamp (no zone), UTC by convention

# the tag: a standard ref, read by snapshot
ref = t.metadata.refs["release-2026-03"]
assert ref.snapshot_ref_type == SnapshotRefType.TAG and t.metadata.refs["main"].snapshot_ref_type == SnapshotRefType.BRANCH
tagged = t.scan(snapshot_id=t.snapshot_by_name("release-2026-03").snapshot_id).to_arrow()
assert tagged.num_rows == one(f"SELECT count(*) FROM read_cell_dataset('{p}', snapshot_tag := 'release-2026-03', period := 'all', vintage := 'all')")[0]
assert set(tagged.column("vintage_date").to_pylist()) == {date(2026, 2, 1), date(2026, 3, 1)}
assert one(f"SELECT count(*) FROM iceberg_scan('{p}', snapshot_from_id := {ref.snapshot_id})")[0] == tagged.num_rows

# pruning: the partition (truncate on packed_id) and the metrics of the opt-in time columns
files = list(t.scan().plan_files())
pk = one(f"SELECT min(packed_id) FROM read_cell_dataset('{p}')")[0]
by_cell = list(t.scan(row_filter=EqualTo("packed_id", pk)).plan_files())
assert 0 < len(by_cell) < len(files), (len(by_cell), len(files))
# (before the upsert, which rewrote the partitions it touched, every append wrote its own files)
old = list(t.scan(snapshot_id=appended).plan_files())
new = list(t.scan(snapshot_id=appended, row_filter=GreaterThanOrEqual("vintage_date", "2026-04-01")).plan_files())
assert 0 < len(new) < len(old), (len(new), len(old))
feb = list(t.scan(row_filter=And(GreaterThanOrEqual("period_start", "2026-02-01T00:00:00"), LessThan("period_start", "2026-03-01T00:00:00"))).plan_files())
assert 0 < len(feb) < len(files), (len(feb), len(files))
got = t.scan(row_filter=And(EqualTo("period", "2026-02"), EqualTo("is_revision", False))).to_arrow()
assert set(got.column("vintage_date").to_pylist()) == {date(2026, 3, 1)}, got.column("vintage_date").to_pylist()
m = t.inspect.files().to_pylist()[0]["readable_metrics"]
assert m["period_start"]["lower_bound"] >= datetime(2026, 1, 1) and m["vintage_date"]["lower_bound"] >= date(2026, 2, 1), m["period_start"]

# compaction and schema evolution (alter) stay readable, by field id
c.execute(f"SELECT * FROM compact_cell_dataset('{p}')").fetchall()
c.execute(f"SELECT * FROM alter_cell_dataset('{p}', rename_columns := '{{\"shops\": \"outlets\"}}', add_columns := '{{\"weight\": \"DOUBLE\"}}')").fetchall()
t = StaticTable.from_metadata(latest_meta())
arrow = t.scan().to_arrow()
assert "outlets" in arrow.column_names and "shops" not in arrow.column_names
assert arrow.num_rows == len(mine) and pc.sum(arrow.column("outlets")).as_py() == sum(r[4] for r in mine)
assert set(arrow.column("weight").to_pylist()) == {0.0}, set(arrow.column("weight").to_pylist())   # initial-default
# Iceberg Java (Trino, Athena, Spark) parses a double default only from a JSON float: 0.0, not 0
raw = json.loads(open(latest_meta()).read())
weight = [f for f in raw["schemas"][-1]["fields"] if f["name"] == "weight"][0]
assert isinstance(weight["initial-default"], float) and isinstance(weight["write-default"], float), weight
assert t.metadata.refs["release-2026-03"].snapshot_id == ref.snapshot_id
assert one(f"SELECT count(*), sum(outlets) FROM iceberg_scan('{p}')") == (len(mine), sum(r[4] for r in mine))
# a week cube with bounds: labels and Monday starts as other engines see them
wk = f"SELECT packed_id, strftime(DATE '2026-03-02' + INTERVAL (7 * i) DAY, '%G-W%V') AS period, i::DOUBLE AS v FROM polygon_to_cells('ID', '{W}', 12), range(3) t(i)"
c.execute(f"SELECT * FROM write_cell_dataset($${wk}$$, '{d}/weeks', layout := 'iceberg', partition_level := 8, period_type := 'week', period_bounds := true)").fetchall()
tw = StaticTable.from_metadata(sorted(glob.glob(f"{d}/weeks/metadata/*.metadata.json"))[-1]).scan().to_arrow()
assert sorted(set(zip(tw.column("period").to_pylist(), tw.column("period_start").to_pylist()))) == [
    ("2026-W10", datetime(2026, 3, 2)), ("2026-W11", datetime(2026, 3, 9)), ("2026-W12", datetime(2026, 3, 16))]
print("iceberg engines OK (pyiceberg, duckdb iceberg):", len(mine), "rows,", len(files), "files", d)
