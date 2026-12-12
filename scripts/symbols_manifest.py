#!/usr/bin/env python3
"""Write SYMBOLS-MANIFEST.json for a matched EXE/PDB pair.

Stdlib only. Run from the release job after `symbols_check.py` has verified the
EXE/PDB match. Inputs are taken from explicit arguments so the manifest is
fully reproducible and does not depend on ambient environment variables.

Usage:
    python scripts/symbols_manifest.py \
        --exe <path> --pdb <path> --tag <tag> --sha <commit> \
        --rustc <rustc -Vv text file> --target <triple> --output <json>
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import sys

# Import the already-validated PE/PDB readers from the sibling script.
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
try:
    from symbols_check import (  # noqa: E402
        read_pe_codeview,
        read_pdb_guid_age,
        scan_source_paths,
    )
except ImportError as exc:  # pragma: no cover
    raise SystemExit(f"cannot import symbols_check: {exc}")


def sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def parse_rustc_version(text):
    """Extract host, release and commit-hash from `rustc -Vv` output."""
    out = {}
    for line in text.splitlines():
        if ":" in line:
            key, _, val = line.partition(":")
            key = key.strip()
            if key in ("host", "release", "commit-hash", "LLVM version"):
                out[key.replace(" ", "_").lower()] = val.strip()
    return out


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--exe", required=True)
    ap.add_argument("--pdb", required=True)
    ap.add_argument("--tag", required=True)
    ap.add_argument("--sha", required=True)
    ap.add_argument("--target", required=True)
    ap.add_argument("--rustc", default=None,
                    help="Path to a file containing `rustc -Vv` output")
    ap.add_argument("--profile", default="release")
    ap.add_argument("--output", required=True)
    args = ap.parse_args(argv)

    for path in (args.exe, args.pdb):
        if not os.path.exists(path):
            raise SystemExit(f"missing file: {path}")

    pe = read_pe_codeview(args.exe)
    cv = pe["codeview"]
    if cv is None:
        raise SystemExit("EXE has no CodeView RSDS record")
    idr = read_pdb_guid_age(args.pdb)

    toolchain = {}
    if args.rustc and os.path.exists(args.rustc):
        with open(args.rustc, encoding="utf-8", errors="replace") as f:
            toolchain = parse_rustc_version(f.read())

    manifest = {
        "schema": "msvc-kit-debug-symbols/1",
        "release_tag": args.tag,
        "source_commit_sha": args.sha,
        "target_triple": args.target,
        "rustc": toolchain or None,
        "profile": args.profile,
        "compiler_settings": {
            "lto": True,
            "opt-level": "z",
            "debug": 2,
            "strip": False,
            "split-debuginfo": "packed",
        },
        "exe": {
            "name": os.path.basename(args.exe),
            "sha256": sha256(args.exe),
            "size": os.path.getsize(args.exe),
        },
        "pdb": {
            "name": os.path.basename(args.pdb),
            "sha256": sha256(args.pdb),
            "size": os.path.getsize(args.pdb),
            "guid": idr["guid_hex"],
            "age": idr["age"],
            "codeview_guid": cv["guid_hex"],
            "codeview_age": cv["age"],
            "guid_match": idr["guid_bytes"] == cv["guid_bytes"],
            "embedded_source_paths": len(scan_source_paths(args.pdb)),
        },
    }
    with open(args.output, "w", encoding="utf-8") as f:
        json.dump(manifest, f, indent=2, ensure_ascii=False)
        f.write("\n")
    print(f"wrote {args.output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
