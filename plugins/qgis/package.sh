#!/usr/bin/env bash
# Build the QGIS plugin zip for plugins.qgis.org.
# Output: dist/geosquare_e14-<version>.zip, with one top folder named geosquare_e14.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$here/../.." && pwd)"
version="$(sed -n 's/^version=//p' "$here/metadata.txt")"
name="geosquare_e14"
out="$root/dist/${name}-${version}.zip"

stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT
mkdir -p "$stage/$name" "$root/dist"

for f in __init__.py plugin.py gid_layer_logic.py gid_layer_qgis.py metadata.txt icon.png README.md; do
  cp "$here/$f" "$stage/$name/"
done
cp "$root/LICENSE" "$stage/$name/LICENSE"

rm -f "$out"
(cd "$stage" && zip -qrX "$out" "$name")
echo "$out"
unzip -l "$out"
