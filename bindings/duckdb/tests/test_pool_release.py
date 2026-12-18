"""A database that loaded the extension shuts down once its last connection closes.

    python tests/test_pool_release.py build/linux_amd64/geosquare_v2.duckdb_extension

The internal connections (opened at LOAD) used to hold the database until the process ended:
every connect / LOAD / close left its data, memory and threads behind. They now close once no
other connection is open, a second or two after the last one closes.
"""
import os, subprocess, sys, tempfile, time
import duckdb

ext = sys.argv[1]
WAIT = 3.5  # two checks one second apart, plus slack
poly = "POLYGON ((106.80 -6.21, 106.81 -6.21, 106.81 -6.20, 106.80 -6.20, 106.80 -6.21))"
d = tempfile.mkdtemp(prefix="gs_pool_release_")


def db(path=":memory:"):
    c = duckdb.connect(path, config={"allow_unsigned_extensions": "true"})
    c.execute(f"LOAD '{ext}'")
    return c


def use(c, name):
    """A write and a read: both run on the internal connections."""
    c.execute(f"CREATE OR REPLACE TABLE t AS SELECT packed_id, 1.0::DOUBLE AS v FROM polygon_to_cells('ID', '{poly}', 12)")
    c.execute(f"SELECT * FROM write_cell_dataset('SELECT * FROM t', '{d}/{name}', layout := 'flat', mode := 'overwrite')").fetchall()
    n = c.execute("SELECT count(*) FROM t").fetchone()[0]
    assert c.execute(f"SELECT count(*) FROM read_cell_dataset('{d}/{name}')").fetchone()[0] == n
    return n


# An idle open connection keeps the database and its functions.
c = db()
use(c, "idle")
time.sleep(WAIT)
use(c, "idle")
c.close()

# Two connections to one file database share it: closing one leaves the other working.
g = f"{d}/shared.duckdb"
a, b = db(g), db(g)
use(a, "shared")
a.close()
time.sleep(WAIT)
use(b, "shared")
b.close()

try:
    duckdb.connect().execute("SELECT * FROM duckdb_connection_count()")
except duckdb.CatalogException:  # DuckDB 1.4.0: the extension keeps its connections, as before 0.4.2
    print("pool release: no duckdb_connection_count() in DuckDB", duckdb.__version__, "(kept, as before)")
    raise SystemExit(0)

# A file database is shut down (and checkpointed) after its last connection closes: opening it
# again with another configuration fails while the old instance is alive.
f = f"{d}/f.duckdb"
c = db(f)
n = use(c, "file")
c.close()
time.sleep(WAIT)
c = duckdb.connect(f)
assert c.execute("SELECT count(*) FROM t").fetchone()[0] == n
c.close()

# Threads come back after each database closes; with GEOSQUARE_V2_KEEP_CONNECTIONS=1 they pile up.
if sys.platform.startswith("linux"):
    child = r"""
import os, sys, time, duckdb
ext, d, poly, wait = sys.argv[1], sys.argv[2], sys.argv[3], float(sys.argv[4])
threads = lambda: len(os.listdir('/proc/self/task'))
counts = [threads()]
for i in range(4):
    c = duckdb.connect(config={'allow_unsigned_extensions': 'true', 'threads': 4})
    c.execute(f"LOAD '{ext}'")
    c.execute(f"CREATE TABLE t AS SELECT packed_id, 1.0::DOUBLE AS v FROM polygon_to_cells('ID', '{poly}', 12)")
    c.execute(f"SELECT * FROM write_cell_dataset('SELECT * FROM t', '{d}/k{i}', layout := 'flat', mode := 'overwrite')").fetchall()
    c.execute(f"SELECT count(*) FROM read_cell_dataset('{d}/k{i}')").fetchall()
    c.close(); del c
    time.sleep(wait)
    counts.append(threads())
print(*counts)
"""

    def run(keep):
        env = dict(os.environ)
        env.pop("GEOSQUARE_V2_KEEP_CONNECTIONS", None)
        if keep:
            env["GEOSQUARE_V2_KEEP_CONNECTIONS"] = "1"
        out = subprocess.run([sys.executable, "-c", child, ext, d, poly, str(WAIT)], env=env,
                             check=True, capture_output=True, text=True).stdout
        return [int(x) for x in out.split()]

    freed, kept = run(False), run(True)
    print("threads after each database, closed:", freed, "kept:", kept)
    assert freed[-1] <= freed[1], freed  # nothing piles up after the first database
    assert kept[-1] >= kept[1] + 3 * 3, kept  # each kept database keeps its threads

print("pool release OK", d)
