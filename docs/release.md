# Release the Python package

The Python package is `geosquare-engine` on PyPI. The release workflow is `.github/workflows/release.yml`.

Releases are permanent. PyPI does not allow the same version twice. Check everything on TestPyPI first.

## Two ways to publish

| Way | Trigger | Goes to |
|---|---|---|
| Run the workflow by hand | Actions, then Run workflow, on a branch | TestPyPI |
| Push a tag `py-v<version>` | A tag on `main` | PyPI |

The tag must match the version in `bindings/python/pyproject.toml`. The workflow stops if they differ.

## Steps

1. Create a branch. Set the new version in three places:
   - `core/Cargo.toml`
   - `bindings/python/Cargo.toml`
   - `bindings/python/pyproject.toml`
2. Refresh the lock files so they match the new version:

   ```zsh
   cd core && cargo metadata --format-version 1 --offline >/dev/null
   cd ../bindings/python && cargo metadata --format-version 1 --offline >/dev/null
   ```

   Check that both lock files still pass `cargo metadata --locked`.
3. Open a pull request. Describe what changed since the last release. Say if the change breaks users, such as a new minimum Python version.
4. Run the workflow by hand on the branch. It publishes to TestPyPI.
5. Install from TestPyPI into a clean Python 3.11 environment. Import the package and run a small check.
6. After the pull request is merged, create the tag on the merge commit:

   ```zsh
   git tag -a py-v0.2.0 <merge-commit-sha> -m "geosquare-engine 0.2.0"
   git push origin refs/tags/py-v0.2.0
   ```

   Push only the tag. Do not push `main` with it.
7. The workflow builds the wheels for Linux, macOS, and Windows, runs the tests, and publishes to PyPI.
8. Install from PyPI into a clean environment and check the version.

## Python floor

Version 0.2.0 requires Python 3.11 or newer. Older Python versions cannot install it. Say this in the release notes.

## If something goes wrong

- A failed build does not publish. Fix the cause, then tag a new version.
- A version that is already on PyPI cannot be replaced. Publish the next version.

---

# Release the npm package

The npm package is `geosquare-engine` on npm. It is built from `bindings/wasm/`. The release workflow is `.github/workflows/wasm-release.yml`.

npm also keeps versions forever. You can unpublish only in the first 72 hours, and you can never reuse that version number.

## First release (once, by hand)

npm trusted publishing works only for a package that already exists. So the first version goes up from a laptop.

1. Merge the pull request that holds the release.
2. Check out the merge commit on `main`.
3. Log in and build:

   ```zsh
   npm login
   cd bindings/wasm
   npm run build
   npm install --no-audit --no-fund
   npm test
   npm pack --dry-run
   ```

4. Publish. npm asks for your 2FA code:

   ```zsh
   npm publish --access public
   ```

5. Check it: `npm view geosquare-engine version`.

## Turn on trusted publishing (once)

1. Open the package on npmjs.com. Go to **Settings**, then **Trusted Publisher**.
2. Choose **GitHub Actions**. Fill in:
   - Organization or user: `geosquareai`
   - Repository: `geosquare-engine`
   - Workflow filename: `wasm-release.yml`
   - Environment: `npm`
3. Save. Then, in **Publishing access**, choose to require 2FA and disallow tokens.

## Later releases

1. Create a branch. Set the new version in `bindings/wasm/package.json`.
2. Open a pull request and merge it.
3. Tag the merge commit and push only the tag:

   ```zsh
   git tag -a wasm-v0.1.1 <merge-commit-sha> -m "geosquare-engine npm 0.1.1"
   git push origin refs/tags/wasm-v0.1.1
   ```

4. The workflow checks that the tag matches `package.json`, builds, tests, and publishes with provenance.
5. Check it: `npm view geosquare-engine version`.

The npm version does not have to match the Python version.

---

# Release the QGIS plugin

The plugin lives in `plugins/qgis/`. It is published on [plugins.qgis.org](https://plugins.qgis.org/). There is no workflow. You upload a zip by hand.

## Steps

1. Create a branch. Set the new `version` in `plugins/qgis/metadata.txt`. Add a line to `changelog`.
2. Open a pull request and merge it.
3. Build the zip from the merge commit:

   ```zsh
   ./plugins/qgis/package.sh
   ```

   It writes `dist/geosquare_e14-<version>.zip`. The folder inside the zip is `geosquare_e14`.
4. Test it in QGIS 4.0 or newer: **Plugins > Manage and Install Plugins > Install from ZIP**.
5. Log in to [plugins.qgis.org](https://plugins.qgis.org/) with your OSGeo ID. Choose **Upload a plugin** and pick the zip.
6. The first upload waits for a QGIS reviewer. Later versions of an approved plugin go live right away.

## Users still need the Python package

The plugin does not ship the engine. Users install it once into QGIS's own Python:

```zsh
/Applications/QGIS.app/Contents/MacOS/bin/python3 -m pip install geosquare-engine
```

If it is missing, the plugin shows this command instead of crashing.
