# Two sets of targets:
#   - DuckDB extension-ci-tools targets (configure, debug, release, test, ...), used by the
#     DuckDB community-extensions CI (description.yml: repo.build_directory = bindings/duckdb)
#     and by .github/workflows/duckdb-community.yml. Output: build/{debug,release}/.
#   - Local/own-repository targets (local, wasm_all, test_versions, ...), used by
#     .github/workflows/duckdb*.yml through build.sh / build_wasm.sh. Output: build/<platform>/.
.PHONY: clean clean_all local wasm_all wasm_eh_local test_local test_versions test_wasm repository

PROJ_DIR := $(dir $(abspath $(lastword $(MAKEFILE_LIST))))

EXTENSION_NAME=geosquare_v2

# Stable C API, struct v1.2.0: one binary loads in DuckDB 1.4 to 2.x (see build.sh).
TARGET_DUCKDB_VERSION=v1.2.0

# Version from Cargo.toml; the repository also has py-v*/duckdb-v* tags, so git-based
# autodetection would pick the wrong one.
EXTENSION_VERSION=v$(shell grep -m1 '^version' $(PROJ_DIR)Cargo.toml | cut -d'"' -f2)

all: configure debug

include extension-ci-tools/makefiles/c_api_extensions/base.Makefile
include extension-ci-tools/makefiles/c_api_extensions/rust.Makefile

configure: venv platform extension_version

debug: build_extension_library_debug build_extension_with_metadata_debug
release: build_extension_library_release build_extension_with_metadata_release

test: test_debug
test_debug: test_extension_debug
test_release: test_extension_release

clean: clean_build clean_rust
clean_all: clean_configure clean

#############################################
### Local / own-repository targets
#############################################

local:              ## native extension for this machine -> build/<platform>/
	./build.sh

wasm_all:           ## DuckDB-Wasm extensions wasm_eh, wasm_mvp, wasm_threads (emcc, Rust nightly + rust-src)
	PLATFORM=all ./build_wasm.sh

wasm_eh_local:      ## DuckDB-Wasm extension for the eh/base bundle only -> build/wasm_eh/
	./build_wasm.sh

test_local:         ## Rust unit tests + spec vectors on the installed duckdb package
	cargo test --release
	python3 tests/test_vectors.py build/$${DUCKDB_PLATFORM:-linux_amd64}/geosquare_v2.duckdb_extension

test_versions:      ## vectors + datasets on DuckDB 1.4.0 ... 2.0.0 (venvs cached in .venvs)
	TESTS="tests/test_vectors.py tests/test_datasets.py tests/test_iceberg_planned.py tests/test_fill_nulls.py tests/test_docs_examples.py tests/test_multi_db.py tests/test_pool_release.py tests/test_detect.py tests/test_legacy_profile.py tests/test_rate_rollup.py tests/test_content_hash.py tests/test_manifest_11.py tests/test_rollup.py tests/test_v1.py tests/test_multi_query.py tests/test_write_rollup.py tests/test_expire.py tests/test_compact.py tests/test_keep_metadata.py tests/test_time_travel.py tests/test_radius_wkb.py tests/test_inspect.py tests/test_upsert.py tests/test_alter.py tests/test_raster.py tests/test_timecube.py tests/test_timecube_data.py tests/test_spec_parity.py tests/test_serving.py tests/test_period_types.py tests/test_period_bounds.py tests/test_vintages.py tests/test_snapshot_tags.py tests/test_governance.py tests/test_layout.py" tests/run_versions.sh

test_wasm:          ## DuckDB-Wasm in headless Chromium vs native
	tests/wasm/run.sh

repository:         ## extension repository from dist/<platform>/ for all DuckDB releases
	python3 scripts/make_repository.py --artifacts dist --out repo --versions auto
