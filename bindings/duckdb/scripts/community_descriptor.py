#!/usr/bin/env python3
"""Write extensions/geosquare_v2/description.yml for duckdb/community-extensions.

Takes community/description.yml as the template and sets extension.version and repo.ref,
leaving every other line (and its formatting) untouched.

    python3 scripts/community_descriptor.py --version 0.3.0 --ref <40-char sha> --out path
"""
import argparse
import re
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent.parent


def render(template: str, version: str, ref: str) -> str:
    out, section, seen = [], None, set()
    for line in template.splitlines():
        top = re.match(r"^(\w+):\s*$", line)
        if top:
            section = top.group(1)
        if section == "extension" and re.match(r"^  version:", line):
            line, _ = f"  version: {version}", seen.add("version")
        elif section == "repo" and re.match(r"^  ref:", line):
            line, _ = f"  ref: {ref}", seen.add("ref")
        out.append(line)
    missing = {"version", "ref"} - seen
    if missing:
        sys.exit(f"template has no {', '.join(sorted(missing))} field")
    return "\n".join(out) + "\n"


def main() -> None:
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    p.add_argument("--template", default=str(HERE / "community" / "description.yml"))
    p.add_argument("--version", required=True, help="extension version, e.g. 0.3.0 (no leading v)")
    p.add_argument("--ref", required=True, help="full commit sha of geosquare-engine")
    p.add_argument("--out", required=True)
    a = p.parse_args()
    if not re.fullmatch(r"[0-9a-f]{40}", a.ref):
        sys.exit(f"--ref must be a full 40-character commit sha, got {a.ref!r}")
    version = a.version.removeprefix("v")
    if not re.fullmatch(r"\d+\.\d+\.\d+([-+.\w]*)?", version):
        sys.exit(f"--version must look like 1.2.3, got {a.version!r}")
    text = render(Path(a.template).read_text(), version, a.ref)
    Path(a.out).parent.mkdir(parents=True, exist_ok=True)
    Path(a.out).write_text(text)
    print(a.out)


if __name__ == "__main__":
    main()
