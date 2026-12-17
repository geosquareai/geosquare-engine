# Publishing geosquare_v2

## 1. Own extension repository (works today)

`.github/workflows/duckdb-release.yml` builds Linux (x86_64, arm64), macOS (arm64, x86_64),
Windows (x86_64) and DuckDB-Wasm (`wasm_eh`), tests every DuckDB release from 1.4.0, and
lays out a repository with `scripts/make_repository.py`:

```text
<repo>/v1.4.0/linux_amd64/geosquare_v2.duckdb_extension.gz
...
<repo>/v2.0.0/wasm_eh/geosquare_v2.duckdb_extension.wasm
<repo>/index.json
```

One build per platform serves every DuckDB release (C API struct v1.2.0), so the script
copies it under each version folder; rerun the workflow when DuckDB releases a new
version so its folder exists. Host the folder on S3/CloudFront/R2 or any static server.
For DuckDB-Wasm the host must send `Access-Control-Allow-Origin` (CORS).

```sql
SET allow_unsigned_extensions = true;   -- the build is not signed by DuckDB
INSTALL geosquare_v2 FROM 'https://<host>/<prefix>';
LOAD geosquare_v2;
```

DuckDB-Wasm: open the database with `allowUnsignedExtensions: true`, then run the same
`INSTALL ... FROM` and `LOAD`.

Tested locally: INSTALL + LOAD from a repository built by the script on DuckDB 1.4.0,
1.4.5, 1.5.0, 1.5.6, 2.0.0 and DuckDB-Wasm 2.0.0 in Chromium.

Workflow settings: repository variables `EXTENSION_REPO_BUCKET`, `EXTENSION_REPO_PREFIX`,
`EXTENSION_REPO_REGION` and secrets `EXTENSION_REPO_AWS_ACCESS_KEY_ID`,
`EXTENSION_REPO_AWS_SECRET_ACCESS_KEY`. A tag `duckdb-v<version>` builds, tests, attaches
the repository tarball to a GitHub release and syncs it to the bucket.

## 2. DuckDB community extensions (signed, `INSTALL geosquare_v2 FROM community`)

The community CI builds and signs the extension straight from this repository: the
descriptor sets `repo.build_directory: bindings/duckdb`, so no mirror repository is needed.
The whole repository is cloned, so `geosquare-core = { path = "../../core" }` resolves.

What makes `bindings/duckdb` buildable by that CI:

- `Makefile` includes `extension-ci-tools/makefiles/c_api_extensions/{base,rust}.Makefile`
  (targets `configure`, `release`, `test_release`, ...; output in `build/release/`).
  `EXTENSION_VERSION` comes from `Cargo.toml`, `TARGET_DUCKDB_VERSION=v1.2.0` (stable C API).
  The local targets moved to `make local`, `make wasm_all`, `make wasm_eh_local`, `make test_local`.
- `extension-ci-tools/` submodule (branch `v2.0-cyanoptera`).
- `test/sql/geosquare_v2.test`: SQLLogicTest run by `make test_release`.

Try it locally:

```bash
git submodule update --init bindings/duckdb/extension-ci-tools
cd bindings/duckdb
make configure release test_release
```

### Limits

- Only the DuckDB `v2.0` line of extension-ci-tools supports `build_directory`, so the
  community repository serves geosquare_v2 for DuckDB 2.0.1 and later (rebuilt by the community
  CI on each DuckDB release). DuckDB 1.4/1.5 users install from our own repository (section 1).
- Wasm is excluded (`excluded_platforms`): `build_wasm.sh` needs Rust nightly with `rust-src`.
  Wasm builds ship from our own repository.

### Releasing

1. `.github/workflows/duckdb-community.yml` runs the same distribution workflow on pull
   requests touching `bindings/duckdb` or `core` (and by hand). Keep `duckdb_version` /
   `ci_tools_version` in step with `DUCKDB_LATEST_STABLE` in duckdb/community-extensions.
2. Bump `version` in `Cargo.toml`, push tag `duckdb-v<version>`. `duckdb-release.yml` builds,
   tests, publishes our own repository, reruns the community build, then opens a pull request
   to duckdb/community-extensions with `extensions/geosquare_v2/description.yml` rendered by
   `scripts/community_descriptor.py` (version + `ref` = the tag's commit).
3. DuckDB maintainers review and merge; then `INSTALL geosquare_v2 FROM community` serves it.

Secret `COMMUNITY_EXTENSIONS_TOKEN`: token of the account that owns the fork of
duckdb/community-extensions (classic PAT with `public_repo`, or fine-grained with contents and
pull requests on the fork). Without it the job only prints the descriptor.

The first submission can be done the same way (tag) or by hand: render the descriptor with
`python3 scripts/community_descriptor.py --version 0.3.0 --ref <sha> --out description.yml`
and open the pull request.
