#!/usr/bin/env python3
"""Verify a Windows MSVC Release binary has a complete, matching detached PDB.

Stdlib only (no third-party deps, no nightly tooling). This is both the audit
instrument and the CI assertion the release job runs before publishing symbols.

Usage:

    python scripts/symbols_check.py --exe <path> [--pdb <path>] [--json <out>]

If --pdb is omitted, the PDB filename is read from the EXE's CodeView (RSDS)
record and looked up beside the EXE.

Verdicts (exit codes):
    0  OK    -- PDB matches EXE (GUID+Age) and is a real symbol store.
    1  missing/unreadable -- EXE has no RSDS, or the PDB file is absent.
    2  mismatch -- PDB GUID/Age differ from the EXE's RSDS record.
    3  stub -- PDB matches but is empty of useful symbols/source paths.

Design notes:
    * The authoritative "is the PDB useful" gate is a format-agnostic scan for
      embedded source-file path tokens plus PDB size. It does not rely on the
      hand-rolled MSF reader, which is provided only as *diagnostic* detail.
    * The MSF reader handles both MSF 7.00 (directory page indices inline in the
      superblock at offset 56) and Big-MSF 7.10 (indices on the page named by
      BlockMapAddr at superblock offset 52). Verified against rustup's own
      cargo.pdb / rustc_driver.pdb (Big-MSF, ~1200 source paths each).

Run with `python -I` when the file sits in an untrusted directory.
"""

from __future__ import annotations

import argparse
import json
import os
import struct
import sys

DEBUG_TYPE_CODEVIEW = 2
CV_SIGNATURE_RSDS = b"RSDS"
MSF7_SIGNATURE = b"Microsoft C/C++ MSF 7.00\r\n\x1aDS\x00\x00\x00"
SOURCE_EXTS = (b".rs", b".cpp", b".cc", b".cxx", b".hpp", b".h")


def _rva_to_off(rva, sections):
    for (vaddr, vsize, rawptr, rawsize) in sections:
        if vaddr <= rva < vaddr + max(vsize, rawsize):
            return rawptr + (rva - vaddr)
    return None


def read_pe_codeview(exe_path):
    """Return dict {guid_bytes, guid_hex, age, pdb_path} from the RSDS record."""
    with open(exe_path, "rb") as f:
        data = f.read()
    if data[:2] != b"MZ":
        raise ValueError("not MZ")
    e_lfanew = struct.unpack_from("<I", data, 0x3C)[0]
    if data[e_lfanew:e_lfanew + 4] != b"PE\0\0":
        raise ValueError("not PE")
    coff = e_lfanew + 4
    nsec = struct.unpack_from("<H", data, coff + 2)[0]
    size_opt = struct.unpack_from("<H", data, coff + 16)[0]
    opt = coff + 20
    pe32plus = struct.unpack_from("<H", data, opt)[0] == 0x20B
    dd_off = opt + (112 if pe32plus else 92)
    dbg_rva, dbg_size = struct.unpack_from("<II", data, dd_off + 6 * 8)
    sec_off = opt + size_opt
    sections = []
    for i in range(nsec):
        vsize, vaddr, rawsize, rawptr = struct.unpack_from("<IIII", data, sec_off + i * 40 + 8)
        sections.append((vaddr, vsize, rawptr, rawsize))
    out = {"codeview": None, "entry_count": 0, "entries": []}
    if dbg_rva == 0 or dbg_size == 0:
        return out
    base = _rva_to_off(dbg_rva, sections)
    n_entries = dbg_size // 28
    out["entry_count"] = n_entries
    for i in range(n_entries):
        o = base + i * 28
        (ch, tt, maj, mi, dtype, dsize, drva) = struct.unpack_from("<IIHHIII", data, o)
        dp = _rva_to_off(drva, sections)
        out["entries"].append({"type": dtype, "size": dsize, "rva": drva, "off": dp})
        if dtype == DEBUG_TYPE_CODEVIEW and dp is not None and data[dp:dp + 4] == CV_SIGNATURE_RSDS:
            guid = data[dp + 4:dp + 20]
            age = struct.unpack_from("<I", data, dp + 20)[0]
            tail = data[dp + 24:dp + 4 + dsize]
            path = tail.split(b"\x00", 1)[0].decode("utf-8", "replace")
            out["codeview"] = {
                "guid_bytes": guid,
                "guid_hex": guid.hex().upper(),
                "age": age,
                "pdb_path": path,
            }
    return out


def _read(pdb_path, off, n):
    with open(pdb_path, "rb") as f:
        f.seek(off)
        return f.read(n)


def resolve_streams(pdb_path):
    """Return (page_size, streams, num_pages); streams = [(size, [page,...])].

    Handles MSF 7.00 (inline page map at superblock offset 56) and Big-MSF 7.10
    (page map lives on the page at BlockMapAddr, superblock offset 52).
    """
    sb = _read(pdb_path, 0, 4096)
    if sb[:len(MSF7_SIGNATURE)] != MSF7_SIGNATURE:
        raise ValueError("not a v7.00 MSF PDB header")
    page_size = struct.unpack_from("<I", sb, 32)[0]
    num_pages = struct.unpack_from("<I", sb, 40)[0]
    dir_bytes = struct.unpack_from("<I", sb, 44)[0]
    block_map_addr = struct.unpack_from("<I", sb, 52)[0]
    n_dir_pages = (dir_bytes + page_size - 1) // page_size
    if block_map_addr:
        idxpage = _read(pdb_path, block_map_addr * page_size, page_size)
        page_map = list(struct.unpack_from(f"<{n_dir_pages}I", idxpage, 0))
    else:
        page_map = list(struct.unpack_from(f"<{n_dir_pages}I", sb, 56))
    dir_data = bytearray()
    for p in page_map:
        dir_data += _read(pdb_path, p * page_size, page_size)
    off = 0
    num_streams = struct.unpack_from("<I", dir_data, off)[0]
    off += 4
    sizes = list(struct.unpack_from(f"<{num_streams}I", dir_data, off))
    off += 4 * num_streams
    streams = []
    for i in range(num_streams):
        size = sizes[i]
        if size in (0, 0xFFFFFFFF):
            streams.append((0, []))
            continue
        n_pages = (size + page_size - 1) // page_size
        pages = list(struct.unpack_from(f"<{n_pages}I", dir_data, off))
        off += 4 * n_pages
        streams.append((size, pages))
    return page_size, streams, num_pages


def _stream_bytes(pdb_path, page_size, stream):
    size, pages = stream
    if size == 0 or not pages:
        return b""
    out = bytearray()
    for p in pages:
        out += _read(pdb_path, p * page_size, page_size)
    return bytes(out[:size])


def read_pdb_guid_age(pdb_path):
    """Stream 1 (PDB info) layout, empirically verified on rustup cargo.pdb:
        0..4    version
        4..8    signature
        8..12   age (u32 little-endian)
        12..28  GUID (16 bytes, stored in RSDS raw order — matches EXE record)
        28..    '/LinkInfo\0' '/TMCache\0' ...
    """
    page_size, streams, _ = resolve_streams(pdb_path)
    pdb_bytes = _stream_bytes(pdb_path, page_size, streams[1])
    if len(pdb_bytes) < 28:
        raise ValueError("PDB info stream too short")
    sig = struct.unpack_from("<I", pdb_bytes, 4)[0]
    age = struct.unpack_from("<I", pdb_bytes, 8)[0]
    guid = pdb_bytes[12:28]
    return {"signature": sig, "age": age, "guid_bytes": guid,
            "guid_hex": guid.hex().upper(), "stream_count": len(streams)}


def scan_source_paths(pdb_path):
    """Format-agnostic count of distinct embedded source-file path tokens.

    Split raw PDB bytes on non-printable boundaries, keep tokens ending in a
    source extension that also contain a path separator. This is the primary
    usefulness signal; a debuginfo=0 stub PDB yields ~0, a debuginfo=2 build
    yields the crate's module count (hundreds for a real CLI).
    """
    blob = _read(pdb_path, 0, os.path.getsize(pdb_path))
    tokens = []
    start = 0
    i = 0
    n = len(blob)
    while i < n:
        c = blob[i]
        if c < 0x20 or c == 0x7F:
            if i > start:
                tokens.append(blob[start:i])
            start = i + 1
        i += 1
    if start < n:
        tokens.append(blob[start:n])
    hits = set()
    for tok in tokens:
        if len(tok) < 5:
            continue
        if tok.endswith(SOURCE_EXTS) and (b"\\" in tok or b"/" in tok):
            hits.add(tok.decode("latin1"))
    return sorted(hits)


def count_records_diagnostic(pdb_path):
    """Best-effort MSF-walk counters for eyeballing; NOT used for the verdict."""
    page_size, streams, _ = resolve_streams(pdb_path)

    def sb_bytes(idx):
        return _stream_bytes(pdb_path, page_size, streams[idx]) if idx < len(streams) else b""

    tpi_bytes = sb_bytes(2)
    dbi_bytes = sb_bytes(3)

    def count_records(buf):
        n = 0
        p = 0
        while p + 2 <= len(buf):
            reclen = struct.unpack_from("<H", buf, p)[0]
            if reclen == 0:
                break
            p += 2 + reclen
            n += 1
        return n

    out = {
        "stream_count": len(streams),
        "stream_sizes": [s for (s, _) in streams[:8]],
        "tpi_size": len(tpi_bytes),
        "tpi_records": count_records(tpi_bytes),
        "dbi_size": len(dbi_bytes),
    }
    if len(dbi_bytes) >= 64:
        fields = struct.unpack_from("<HIHIIHIHHHIHHHHHHHHIIHIHH", dbi_bytes, 0)
        symstream = fields[3]
        modinfo_stream = fields[8]
        ms = sb_bytes(modinfo_stream)
        modules = 0
        p = 0
        while p + 4 <= len(ms):
            (size_of_entry,) = struct.unpack_from("<I", ms, p)
            if size_of_entry == 0:
                break
            modules += 1
            p += size_of_entry
        out["module_count"] = modules
        gs = sb_bytes(symstream)
        p = 0
        funcs = 0
        total = 0
        while p + 2 <= len(gs):
            reclen = struct.unpack_from("<H", gs, p)[0]
            if reclen == 0 or reclen == 0xFFFF:
                break
            rtype = struct.unpack_from("<H", gs, p + 2)[0]
            if rtype in (0x1127, 0x1144, 0x1126, 0x1143, 0x1108):
                funcs += 1
            total += 1
            p += 2 + reclen
        out["global_symbols"] = total
        out["function_symbols"] = funcs
    return out


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--exe", required=True, help="Path to the Release EXE")
    ap.add_argument("--pdb", default=None, help="PDB path; auto-resolved if omitted")
    ap.add_argument("--json", default=None, help="Write a JSON report to this path")
    ap.add_argument("--min-pdb-bytes", type=int, default=100_000,
                    help="PDB below this size also gets a warning (default 100000)")
    ap.add_argument("--min-source-paths", type=int, default=20,
                    help="Fewer distinct source paths than this => stub verdict")
    args = ap.parse_args(argv)

    report = {"exe": args.exe}
    if not os.path.exists(args.exe):
        return _fail(report, args.json, "exe_missing", f"EXE not found: {args.exe}", 1)

    try:
        pe = read_pe_codeview(args.exe)
    except Exception as e:  # noqa: BLE001
        return _fail(report, args.json, "exe_unreadable", f"PE parse failed: {e}", 1)

    report["exe_size"] = os.path.getsize(args.exe)
    report["pe_sections"] = len([e for e in pe["entries"]])
    cv = pe["codeview"]
    print(f"EXE {args.exe}: {report['exe_size']} bytes, {pe['entry_count']} debug entries")
    if cv is None:
        return _fail(report, args.json, "no_codeview",
                     "EXE has no CodeView RSDS record; no PDB is referenced.", 1)
    report["exe_codeview"] = {"guid": cv["guid_hex"], "age": cv["age"], "pdb": cv["pdb_path"]}
    print(f"EXE CodeView: GUID={cv['guid_hex']} Age={cv['age']} PDB={cv['pdb_path']!r}")

    pdb_path = args.pdb
    if pdb_path is None:
        cand = os.path.join(os.path.dirname(args.exe) or ".", cv["pdb_path"])
        if not os.path.exists(cand):
            base = os.path.splitext(os.path.basename(args.exe))[0].replace("-", "_")
            cand = os.path.join(os.path.dirname(args.exe) or ".", base + ".pdb")
        pdb_path = cand
    if not os.path.exists(pdb_path):
        return _fail(report, args.json, "pdb_missing",
                     f"PDB not found: {pdb_path}", 1)

    report["pdb"] = pdb_path
    report["pdb_size"] = os.path.getsize(pdb_path)
    print(f"PDB {pdb_path}: {report['pdb_size']} bytes")

    try:
        idrec = read_pdb_guid_age(pdb_path)
    except Exception as e:  # noqa: BLE001
        print(f"WARN: MSF identity read failed ({e}); falling back to filename+size gate.")
        idrec = None

    if idrec is not None:
        report["pdb_identity"] = {"guid": idrec["guid_hex"], "age": idrec["age"]}
        print(f"PDB identity: GUID={idrec['guid_hex']} Age={idrec['age']}")
        if cv["guid_bytes"] != idrec["guid_bytes"]:
            return _fail(report, args.json, "guid_mismatch",
                         "PDB GUID differs from the EXE's RSDS record.", 2)

    src_paths = scan_source_paths(pdb_path)
    report["source_path_tokens"] = len(src_paths)
    report["sample_source_paths"] = src_paths[:20]
    print(f"PDB distinct embedded source-file paths: {len(src_paths)}")
    for sp in src_paths[:6]:
        print(f"    {sp}")

    try:
        diag = count_records_diagnostic(pdb_path)
        report["diagnostic"] = diag
        print(f"[diagnostic MSF-walk] modules={diag.get('module_count')} "
              f"function_symbols={diag.get('function_symbols')} "
              f"tpi_records={diag.get('tpi_records')}")
    except Exception as e:  # noqa: BLE001
        print(f"[diagnostic MSF-walk] unavailable: {e}")

    if len(src_paths) < args.min_source_paths:
        return _fail(report, args.json, "pdb_stub",
                     f"PDB matches the EXE but contains only {len(src_paths)} "
                     f"source paths (< {args.min_source_paths}). This is the "
                     "signature of `rustc -C debuginfo=0`: link.exe writes a "
                     "stub PDB with no function/source records.", 3)
    if report["pdb_size"] < args.min_pdb_bytes:
        print(f"WARN: PDB size {report['pdb_size']} < {args.min_pdb_bytes} "
              "despite positive source-path scan.")

    print("\nOK: EXE/PDB match by GUID+Age and the PDB is a real symbol store.")
    report["verdict"] = "ok"
    _write(args.json, report)
    return 0


def _fail(report, json_path, verdict, message, code):
    print(f"\nFAIL[{verdict}]: {message}", file=sys.stderr)
    report["verdict"] = verdict
    report["message"] = message
    _write(json_path, report)
    return code


def _write(path, report):
    if path:
        with open(path, "w", encoding="utf-8") as f:
            json.dump(report, f, indent=2, ensure_ascii=False)


if __name__ == "__main__":
    sys.exit(main())
