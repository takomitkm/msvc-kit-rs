#!/usr/bin/env python3
"""Fail-closed verification that a Windows MSVC EXE has a matching detached PDB.

Standard library only. This script is both the audit instrument and the CI
assertion the release job runs before publishing symbols. It parses the EXE's
CodeView (RSDS) record and the PDB MSF container directly: no compiler, DIA,
LLVM tools or third-party Python packages are required for the mandatory gate.

Usage:

    python scripts/symbols_check.py --exe <path> [--pdb <path>] [--json <out>]

When --pdb is omitted, the PDB filename is taken from the EXE's RSDS record and
looked up beside the EXE. An explicit --pdb must still have the same basename.

Mandatory verification stages (all must succeed):

    1. Parse the PE and locate its RSDS CodeView record (GUID, Age, PDB name).
    2. Parse the PDB MSF container and locate its mandatory streams.
    3. Parse the PDB info stream (stream 1) identity (GUID, Age).
    4. Verify GUID and Age both match the EXE's RSDS record.
    5. Parse the TPI stream (stream 2) header and record sequence.
    6. Verify the TPI record count meets --min-tpi-records.
    7. Return success.

Any failure in a mandatory stage returns a non-zero exit code and writes a
verdict into the JSON report. Diagnostics (source path scan, DBI/module walk,
file size warnings) are optional: their failures produce warnings and never
erase a successful mandatory result or bypass a mandatory check.

Verdicts (exit codes):
    0  ok                     -- mandatory verification passed
    1  input/malformed        -- missing/unreadable input, malformed PE/MSF/PDB
    2  identity_mismatch      -- GUID and/or Age do not match
    3  insufficient_symbols   -- TPI record count below configured minimum
    4  pdb_name_mismatch      -- staged PDB basename does not match RSDS record

Do not use file size or source-path count as a fallback for mandatory identity
verification. Run with `python -I` when the file sits in an untrusted directory.
"""

from __future__ import annotations

import argparse
import json
import ntpath
import os
import struct
import sys

DEBUG_TYPE_CODEVIEW = 2
CV_SIGNATURE_RSDS = b"RSDS"
MSF7_SIGNATURE = b"Microsoft C/C++ MSF 7.00\r\n\x1aDS\x00\x00\x00"
SOURCE_EXTS = (b".rs", b".cpp", b".cc", b".cxx", b".hpp", b".h")

# PDB identity and stream layout constants.
PDB_INFO_STREAM = 1
TPI_STREAM = 2
DBI_STREAM = 3
TPI_HEADER_MIN = 56
TPI_RECORD_MAX = 0xFFFF           # 0xFFFF is a deleted record marker in MSF.
MAX_RECORD_BYTES = 64 * 1024 * 1024  # Guard runaway/malformed stream sizes.
MAX_TOTAL_STREAM_BYTES = 2 * 1024 * 1024 * 1024  # Guard aggregate stream-directory sizes.
MAX_SOURCE_PATH_BYTES = 256 * 1024 * 1024  # Optional scan reads at most 256 MiB.

EXIT_INPUT = 1
EXIT_IDENTITY = 2
EXIT_STUB = 3
EXIT_PDB_NAME = 4


class SymbolCheckError(Exception):
    """A mandatory verification stage failed; message is the failure reason."""


def _rva_to_off(rva, sections):
    for (vaddr, vsize, rawptr, rawsize) in sections:
        if vaddr <= rva < vaddr + max(vsize, rawsize):
            return rawptr + (rva - vaddr)
    return None


def read_pe_codeview(exe_path):
    """Return {'codeview': None | {guid_bytes, guid_hex, age, pdb_path}, ...}.

    Raises ValueError on any malformed PE or missing/unmappable debug directory.
    """
    with open(exe_path, "rb") as f:
        data = f.read()
    if data[:2] != b"MZ":
        raise ValueError("not MZ")
    if len(data) < 0x40:
        raise ValueError("DOS header truncated")
    e_lfanew = struct.unpack_from("<I", data, 0x3C)[0]
    if data[e_lfanew:e_lfanew + 4] != b"PE\0\0":
        raise ValueError("not PE")
    coff = e_lfanew + 4
    if len(data) < coff + 20:
        raise ValueError("COFF header truncated")
    nsec = struct.unpack_from("<H", data, coff + 2)[0]
    size_opt = struct.unpack_from("<H", data, coff + 16)[0]
    opt = coff + 20
    if len(data) < opt + size_opt:
        raise ValueError("optional header truncated")
    pe32plus = struct.unpack_from("<H", data, opt)[0] == 0x20B
    dd_off = opt + (112 if pe32plus else 92)
    dbg_rva, dbg_size = struct.unpack_from("<II", data, dd_off + 6 * 8)
    sec_off = opt + size_opt
    if len(data) < sec_off + nsec * 40:
        raise ValueError("section table truncated")
    sections = []
    for i in range(nsec):
        vsize, vaddr, rawsize, rawptr = struct.unpack_from("<IIII", data, sec_off + i * 40 + 8)
        sections.append((vaddr, vsize, rawptr, rawsize))
    out = {"codeview": None, "entry_count": 0, "entries": []}
    if dbg_rva == 0 or dbg_size == 0:
        return out
    if dbg_size % 28 != 0:
        raise ValueError("debug directory size is not a multiple of 28")
    base = _rva_to_off(dbg_rva, sections)
    if base is None:
        raise ValueError("debug directory RVA is not in a section")
    out["entry_count"] = dbg_size // 28
    for i in range(out["entry_count"]):
        o = base + i * 28
        (_, _, _, _, dtype, dsize, drva) = struct.unpack_from("<IIHHIII", data, o)
        dp = _rva_to_off(drva, sections)
        out["entries"].append({"type": dtype, "size": dsize, "rva": drva, "off": dp})
        if dtype != DEBUG_TYPE_CODEVIEW or dp is None:
            continue
        if dsize < 24 or dp + 4 > len(data) or data[dp:dp + 4] != CV_SIGNATURE_RSDS:
            continue
        if dp + min(dsize, 24) > len(data):
            raise ValueError("truncated CodeView RSDS record")
        guid = data[dp + 4:dp + 20]
        age = struct.unpack_from("<I", data, dp + 20)[0]
        tail = data[dp + 24:dp + dsize]
        path = tail.split(b"\x00", 1)[0].decode("utf-8", "replace")
        out["codeview"] = {
            "guid_bytes": guid,
            "guid_hex": guid.hex().upper(),
            "age": age,
            "pdb_path": path,
        }
    return out


def _read(pdb_path, off, n):
    if n < 0:
        raise ValueError("negative read length")
    with open(pdb_path, "rb") as f:
        f.seek(off)
        data = f.read(n)
    if len(data) != n:
        raise ValueError(f"truncated PDB at offset {off}: wanted {n}, got {len(data)}")
    return data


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
    if page_size < 512 or page_size > 1 << 20 or page_size & (page_size - 1):
        raise ValueError(f"invalid PDB page size {page_size}")
    if dir_bytes > MAX_TOTAL_STREAM_BYTES or num_pages > MAX_TOTAL_STREAM_BYTES // page_size:
        raise ValueError("implausible PDB directory/page count")
    n_dir_pages = (dir_bytes + page_size - 1) // page_size
    if n_dir_pages == 0:
        raise ValueError("empty PDB directory")
    if block_map_addr:
        idxpage = _read(pdb_path, block_map_addr * page_size, page_size)
        if n_dir_pages * 4 > page_size:
            raise ValueError("PDB block map exceeds one page")
        page_map = list(struct.unpack_from(f"<{n_dir_pages}I", idxpage, 0))
    else:
        if 56 + n_dir_pages * 4 > page_size:
            raise ValueError("PDB inline directory map exceeds superblock")
        page_map = list(struct.unpack_from(f"<{n_dir_pages}I", sb, 56))
    dir_data = bytearray()
    for p in page_map:
        dir_data += _read(pdb_path, p * page_size, page_size)
    dir_data = bytes(dir_data[:dir_bytes])
    off = 0
    if len(dir_data) < 4:
        raise ValueError("truncated PDB stream directory")
    num_streams = struct.unpack_from("<I", dir_data, off)[0]
    off += 4
    if num_streams > MAX_RECORD_BYTES // 4:
        raise ValueError("implausible PDB stream count")
    if off + 4 * num_streams > len(dir_data):
        raise ValueError("truncated PDB stream sizes")
    sizes = list(struct.unpack_from(f"<{num_streams}I", dir_data, off))
    off += 4 * num_streams
    streams = []
    for i in range(num_streams):
        size = sizes[i]
        if size in (0, 0xFFFFFFFF):
            streams.append((0, []))
            continue
        if size > MAX_RECORD_BYTES:
            raise ValueError(f"stream {i} implausibly large ({size} bytes)")
        n_pages = (size + page_size - 1) // page_size
        if off + 4 * n_pages > len(dir_data):
            raise ValueError(f"truncated page list for stream {i}")
        pages = list(struct.unpack_from(f"<{n_pages}I", dir_data, off))
        off += 4 * n_pages
        streams.append((size, pages))
    return page_size, streams, num_pages


def require_stream(streams, index, name):
    if index >= len(streams):
        raise ValueError(f"missing mandatory PDB stream {index} ({name})")
    size, pages = streams[index]
    if size == 0 or not pages:
        raise ValueError(f"empty mandatory PDB stream {index} ({name})")
    return size, pages


def _stream_bytes(pdb_path, page_size, stream):
    size, pages = stream
    if size == 0 or not pages:
        return b""
    out = bytearray()
    for p in pages:
        out += _read(pdb_path, p * page_size, page_size)
    return bytes(out[:size])


def read_pdb_guid_age(pdb_path, streams=None, page_size=None):
    """Parse PDB info stream (1): version, signature, age, GUID (u32+u32+u32+16B)."""
    if streams is None or page_size is None:
        page_size, streams, _ = resolve_streams(pdb_path)
    require_stream(streams, PDB_INFO_STREAM, "PDB info")
    pdb_bytes = _stream_bytes(pdb_path, page_size, streams[PDB_INFO_STREAM])
    if len(pdb_bytes) < 28:
        raise ValueError("PDB info stream too short")
    sig = struct.unpack_from("<I", pdb_bytes, 4)[0]
    age = struct.unpack_from("<I", pdb_bytes, 8)[0]
    guid = pdb_bytes[12:28]
    return {"signature": sig, "age": age, "guid_bytes": guid,
            "guid_hex": guid.hex().upper(), "stream_count": len(streams)}


def count_records(buf):
    """Count MSF substream records: each has a u16 little-endian length prefix.

    The count stops at the first zero terminator. A malformed record whose
    length runs past the buffer raises ValueError instead of being silently
    accepted; this is required for the mandatory TPI gate.
    """
    n = 0
    p = 0
    while p + 2 <= len(buf):
        reclen = struct.unpack_from("<H", buf, p)[0]
        if reclen == 0:
            return n
        if reclen == TPI_RECORD_MAX:
            # MSF deleted-record marker: a 4-byte record with no payload.
            # rustc/MSVC TPI streams use it before the final terminator.
            p += 4
            n += 1
            continue
        if reclen > 2 and p + 2 + reclen > len(buf):
            raise ValueError(f"record at offset {p} runs past stream end")
        p += 2 + reclen
        n += 1
        if n > MAX_RECORD_BYTES // 2:
            raise ValueError("implausible record count")
    # Real MSF substreams generated by rustc fill the final page with zeros;
    # the zero terminator may be omitted when the last record ends exactly at
    # the declared stream length. That is a valid, complete record sequence.
    if p == len(buf):
        return n
    raise ValueError("record sequence is missing a zero terminator")


def tpi_record_count(pdb_path, streams=None, page_size=None):
    """Mandatory TPI (type-info stream 2) header + record sequence parse."""
    if streams is None or page_size is None:
        page_size, streams, _ = resolve_streams(pdb_path)
    _, pages = require_stream(streams, TPI_STREAM, "TPI")
    tpi_bytes = _stream_bytes(pdb_path, page_size, (sum(s for s, _ in [streams[TPI_STREAM]]), pages))
    if len(tpi_bytes) < TPI_HEADER_MIN:
        raise ValueError(f"TPI stream shorter than {TPI_HEADER_MIN}-byte header")
    header_size = struct.unpack_from("<I", tpi_bytes, 4)[0]
    if header_size < TPI_HEADER_MIN or header_size > len(tpi_bytes):
        raise ValueError(f"invalid TPI header size {header_size}")
    return count_records(tpi_bytes[header_size:])


def _dbi_header(dbi_bytes):
    """Return DBI stream indices needed for symbol diagnostics.

    PDB 7.00 DBI stream header layout (confirmed against LLVM DbiStream.h,
    pdbparse DBI.py and rustc-generated PDBs on this machine):

       0  i32 VersionSignature (-1)
       4  u32 VersionHeader
       8  i32 Age
      12  u16 GlobalStreamIndex
      14  u16 BuildNumber
      16  u16 PublicStreamIndex
      18  u16 PdbDllVersion
      20  u16 SymRecordStreamIndex
      22  u16 PdbDllVersion (second)
      24  u32 ModInfoSubstreamSize (bytes; NOT a stream index)
      28  u32 SectionContribSize
      32  u32 ModuleInfoStreamIndex
      36  u32 SectionMapSize / ModInfoSize variant
      40  u32 SourceInfoSize
      44  u32 TypeServerMapSize
      48  u16 OptionalDbgHeaderSize / EC substream size
      ...

    The original parser read offset 28 as a stream index (it is a byte count)
    and offset 36 as a stream index (it is the old ModInfoSize field), which
    is why it reported 0 modules and 0 function symbols on real PDBs.
    """
    if len(dbi_bytes) < 64:
        raise ValueError("DBI stream too short")
    version_signature = struct.unpack_from("<i", dbi_bytes, 0)[0]
    if version_signature != -1:
        raise ValueError(f"unexpected DBI version signature {version_signature}")
    global_stream = struct.unpack_from("<H", dbi_bytes, 12)[0]
    public_stream = struct.unpack_from("<H", dbi_bytes, 16)[0]
    sym_stream16 = struct.unpack_from("<H", dbi_bytes, 20)[0]
    modinfo_stream = struct.unpack_from("<I", dbi_bytes, 32)[0]
    return {
        "global_stream": global_stream,
        "public_stream": public_stream,
        "sym_stream": sym_stream16,
        "modinfo_stream": modinfo_stream,
    }


PROC_SYMBOL_KINDS = frozenset({0x1110, 0x110F, 0x1147, 0x1146, 0x1155, 0x1156})


def _iter_sym_records(buf, start=0, end=None):
    """Yield (offset, kind, payload) for CodeView symbol records."""
    if end is None:
        end = len(buf)
    p = start
    while p + 4 <= end:
        reclen = struct.unpack_from("<H", buf, p)[0]
        if reclen < 2 or p + 2 + reclen > end:
            return
        kind = struct.unpack_from("<H", buf, p + 2)[0]
        yield p, kind, buf[p + 2:p + 2 + reclen]
        p += 2 + reclen


def _cstr(payload, off):
    if off < 0 or off >= len(payload):
        return ""
    nul = payload.find(bytes([0]), off)
    if nul < 0:
        nul = len(payload)
    return payload[off:nul].decode("utf-8", "replace")


def _parse_proc_symbol(payload):
    """PROCSYM32 body: 8×u32, u16 segment, u8 flags, NUL-terminated name."""
    if len(payload) < 2 + 8 * 4 + 2 + 1:
        return None
    body = payload[2:]
    (_, _, _, code_size, _, _, function_type, code_offset) = struct.unpack_from("<8I", body, 0)
    segment = struct.unpack_from("<H", body, 32)[0]
    return {
        "name": _cstr(body, 35),
        "code_offset": code_offset,
        "segment": segment,
        "code_size": code_size,
        "function_type_index": function_type,
    }


def _dbi_header(dbi_bytes):
    """Parse the 64-byte PDB 7.00 DbiStreamHeader (LLVM RawTypes.h).

    Offsets: global/public/sym-record stream indices at 12/16/20 (u16);
    ModiSubstreamSize, SecContrSubstreamSize, SectionMapSize and FileInfoSize
    are *byte counts* at 24/28/32/36. Module records live in the DBI stream's
    own ModInfo substream starting at offset 64, not in a separate MSF stream.
    """
    if len(dbi_bytes) < 64:
        raise ValueError("DBI stream too short")
    signature = struct.unpack_from("<i", dbi_bytes, 0)[0]
    if signature != -1:
        raise ValueError(f"unexpected DBI version signature {signature}")
    return {
        "global_stream": struct.unpack_from("<H", dbi_bytes, 12)[0],
        "public_stream": struct.unpack_from("<H", dbi_bytes, 16)[0],
        "sym_stream": struct.unpack_from("<H", dbi_bytes, 20)[0],
        "modi_size": struct.unpack_from("<i", dbi_bytes, 24)[0],
        "seccontr_size": struct.unpack_from("<i", dbi_bytes, 28)[0],
        "section_map_size": struct.unpack_from("<i", dbi_bytes, 32)[0],
        "file_info_size": struct.unpack_from("<i", dbi_bytes, 36)[0],
    }


def _parse_modinfo(dbi_bytes, header):
    """Parse variable-length MODI entries from the DBI ModInfo substream."""
    start = 64
    end = min(len(dbi_bytes), start + max(0, header["modi_size"]))
    modules = []
    p = start
    while p + 64 <= end:
        module_sym_stream = struct.unpack_from("<H", dbi_bytes, p + 34)[0]
        sym_bytes, c11_bytes, c13_bytes = struct.unpack_from("<III", dbi_bytes, p + 36)
        q = p + 64
        nul1 = dbi_bytes.find(bytes([0]), q, end)
        if nul1 < 0:
            break
        nul2 = dbi_bytes.find(bytes([0]), nul1 + 1, end)
        if nul2 < 0:
            break
        name = dbi_bytes[q:nul1].decode("utf-8", "replace")
        q = (nul2 + 2 + 3) & ~3  # two NUL strings, padded to 4 bytes
        modules.append({
            "name": name,
            "module_sym_stream": module_sym_stream,
            "sym_bytes": sym_bytes,
            "c11_bytes": c11_bytes,
            "c13_bytes": c13_bytes,
        })
        p = q
    return modules


def _parse_file_info_names(dbi_bytes, header):
    """Return per-module source-file name lists from the DBI FileInfo substream."""
    start = 64 + header["modi_size"] + header["seccontr_size"] + header["section_map_size"]
    if start + 4 > len(dbi_bytes) or header["file_info_size"] < 4:
        return []
    num_modules = struct.unpack_from("<H", dbi_bytes, start)[0]
    counts_off = start + 4 + 2 * num_modules
    if counts_off + 2 * num_modules > len(dbi_bytes):
        return []
    counts = struct.unpack_from(f"<{num_modules}H", dbi_bytes, counts_off)
    offs_off = counts_off + 2 * num_modules
    total = sum(counts)
    if offs_off + 4 * total > len(dbi_bytes):
        return []
    offsets = struct.unpack_from(f"<{total}I", dbi_bytes, offs_off)
    names_start = offs_off + 4 * total
    per_module = []
    pos = 0
    for count in counts:
        names = []
        for _ in range(count):
            off = offsets[pos]
            pos += 1
            np = names_start + off
            if np >= len(dbi_bytes):
                names.append("")
                continue
            nul = dbi_bytes.find(bytes([0]), np)
            if nul < 0:
                nul = len(dbi_bytes)
            names.append(dbi_bytes[np:nul].decode("utf-8", "replace"))
        per_module.append(names)
    return per_module


def _parse_c13_lines(data, start, size):
    """Parse C13 line subsections; return list of {segment, offset, name_index, entries}."""
    end = min(len(data), start + size)
    p = start
    blocks = []
    while p + 8 <= end:
        kind, length = struct.unpack_from("<II", data, p)
        sect_end = p + 8 + length
        if length == 0 or sect_end > end or length > 100_000_000:
            break
        body = p + 8
        if kind == 0xF2 and body + 12 <= sect_end:  # Lines subsection
            reloc_off, reloc_seg, flags, _ = struct.unpack_from("<IHII", data, body)
            q = body + 12
            while q + 12 <= sect_end:
                name_idx, num_lines, _ = struct.unpack_from("<III", data, q)
                q += 12
                if num_lines > 1_000_000 or q + num_lines * 8 > sect_end:
                    break
                entries = []
                for i in range(num_lines):
                    off, lf = struct.unpack_from("<II", data, q + i * 8)
                    entries.append((off, lf & 0x00FFFFFF))
                blocks.append({
                    "reloc_offset": reloc_off, "reloc_segment": reloc_seg,
                    "name_index": name_idx, "entries": entries,
                })
                q += num_lines * 8
                if flags & 1:  # column info present
                    q += num_lines * 4
        p = sect_end
    return blocks


def count_records_diagnostic(pdb_path):
    """Optional DBI/module/function/line counters for reports only.

    These counters are never a mandatory publish gate: that is EXE/PDB identity
    plus the TPI count. They use the documented PDB 7.00 DBI layout (LLVM docs)
    to walk module records, module symbol streams and C13 line tables.
    """
    page_size, streams, _ = resolve_streams(pdb_path)
    dbi_bytes = _stream_bytes(pdb_path, page_size, streams[DBI_STREAM]) if DBI_STREAM < len(streams) else b""
    try:
        header = _dbi_header(dbi_bytes)
    except ValueError:
        header = {"global_stream": 0, "public_stream": 0, "sym_stream": 0,
                  "modi_size": 0, "seccontr_size": 0, "section_map_size": 0,
                  "file_info_size": 0}

    modules = _parse_modinfo(dbi_bytes, header)
    file_names = _parse_file_info_names(dbi_bytes, header)
    function_count = 0
    sample_functions = []
    verified_line_map = None
    for index, module in enumerate(modules):
        stream_index = module["module_sym_stream"]
        if stream_index == 0xFFFF or stream_index >= len(streams):
            continue
        data = _stream_bytes(pdb_path, page_size, streams[stream_index])
        sym_end = min(len(data), module["sym_bytes"])
        first_proc = None
        for _, kind, payload in _iter_sym_records(data, 4, sym_end):
            if kind in PROC_SYMBOL_KINDS:
                function_count += 1
                proc = _parse_proc_symbol(payload)
                if proc and proc["name"] and len(sample_functions) < 32:
                    if proc["name"] not in [s["name"] for s in sample_functions]:
                        sample_functions.append(proc)
                if first_proc is None and proc:
                    first_proc = proc
        if verified_line_map is None and module["c13_bytes"] and first_proc:
            c13_start = module["sym_bytes"] + module["c11_bytes"]
            blocks = _parse_c13_lines(data, c13_start, module["c13_bytes"])
            for block in blocks:
                if (block["reloc_segment"] == first_proc["segment"]
                        and block["reloc_offset"] == first_proc["code_offset"]
                        and block["entries"]):
                    names = file_names[index] if index < len(file_names) else []
                    name_idx = block["name_index"]
                    if name_idx < len(names):
                        verified_line_map = {
                            "function": first_proc["name"],
                            "source": names[name_idx],
                            "line": block["entries"][0][1],
                        }
                    break

    out = {
        "stream_count": len(streams),
        "stream_sizes": [s for (s, _) in streams[:8]],
        "dbi_size": streams[DBI_STREAM][0] if DBI_STREAM < len(streams) else 0,
        "dbi_global_stream": header["global_stream"],
        "dbi_public_stream": header["public_stream"],
        "dbi_sym_stream": header["sym_stream"],
        "module_count": len(modules),
        "modules_with_symbols": sum(1 for m in modules if m["module_sym_stream"] != 0xFFFF),
        "function_symbols": function_count,
        "sample_function_symbols": [s["name"] for s in sample_functions],
        "verified_source_line_mapping": verified_line_map,
    }
    return out


def scan_source_paths(pdb_path):
    """Optional format-agnostic count of embedded source-file path tokens."""
    size = min(os.path.getsize(pdb_path), MAX_SOURCE_PATH_BYTES)
    blob = _read(pdb_path, 0, size)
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


def _safe_pdb_basename(recorded_path):
    """Normalize a recorded PDB path safely and return only its basename.

    Rejects empty names, absolute/drive paths, traversal components and path
    characters that could turn a staged filename into an archive path escape.
    """
    if not isinstance(recorded_path, str) or not recorded_path.strip():
        raise ValueError("RSDS record has an empty PDB filename")
    path = recorded_path.strip()
    if "\x00" in path or any(ord(c) < 0x20 for c in path):
        raise ValueError("RSDS PDB filename contains control characters")
    normalized = path.replace("/", "\\")
    components = [part for part in normalized.split("\\") if part]
    if not components or any(part in (".", "..") for part in components):
        raise ValueError("RSDS PDB path contains an invalid or traversal component")
    if ':' in path or '\\' in path or '/' in path:
        # Accept directory components from the compiler's recorded absolute path,
        # but normalize with Windows semantics and keep only the final name.
        path = ntpath.basename(normalized)
    if not path or path in (".", ".."):
        raise ValueError("RSDS PDB filename has no basename")
    if any(ord(c) < 0x20 or c in '<>:"|?*' for c in path):
        raise ValueError("RSDS PDB filename contains invalid characters")
    if len(path) > 255:
        raise ValueError("RSDS PDB filename is too long")
    return path


def resolve_pdb_path(exe_path, cv, explicit):
    """Return (pdb_path, recorded_basename) after validating RSDS name safety."""
    recorded = _safe_pdb_basename(cv["pdb_path"])
    exe_dir = os.path.dirname(os.path.abspath(exe_path))
    if explicit is None:
        return os.path.join(exe_dir, recorded), recorded
    # Normalize both separators with ntpath: the RSDS path is Windows-native,
    # but the verifier/manifest also run on Linux CI, where os.path.basename
    # would treat a backslash as an ordinary character.
    staged = ntpath.basename(explicit.replace("/", "\\"))
    if staged != recorded:
        raise ValueError(f"staged PDB filename {staged!r} != RSDS-recorded {recorded!r}")
    return explicit, recorded


def _write(path, report):
    if path:
        with open(path, "w", encoding="utf-8") as f:
            json.dump(report, f, indent=2, ensure_ascii=False)
            f.write("\n")


def _fail(report, json_path, verdict, message, code):
    # Print to STDOUT: pwsh with $ErrorActionPreference='Stop' can escalate
    # native stderr into a terminating ErrorRecord before exit code is checked.
    print(f"\nFAIL[{verdict}]: {message}")
    report["verdict"] = verdict
    report["message"] = message
    _write(json_path, report)
    return code, report


def verify(exe_path, explicit_pdb=None, json_path=None, min_tpi_records=5000,
           min_pdb_bytes=100_000, min_source_paths=20):
    """Run all mandatory stages; return (exit_code, report). Never raises."""
    report = {"exe": exe_path}
    if not os.path.exists(exe_path):
        return _fail(report, json_path, "exe_missing", f"EXE not found: {exe_path}", EXIT_INPUT)

    # Stage 1: PE / RSDS.
    try:
        pe = read_pe_codeview(exe_path)
    except (OSError, ValueError, struct.error) as e:
        return _fail(report, json_path, "exe_unreadable", f"PE parse failed: {e}", EXIT_INPUT)
    report["exe_size"] = os.path.getsize(exe_path)
    report["pe_sections"] = len([e for e in pe["entries"]])
    cv = pe["codeview"]
    if cv is None:
        return _fail(report, json_path, "no_codeview",
                     "EXE has no CodeView RSDS record; no PDB is referenced.", EXIT_INPUT)
    report["exe_identity"] = {"guid": cv["guid_hex"], "age": cv["age"], "pdb": cv["pdb_path"]}
    print(f"EXE CodeView: GUID={cv['guid_hex']} Age={cv['age']} PDB={cv['pdb_path']!r}")

    # RSDS filename validation is mandatory: no assumed fallback if invalid.
    try:
        pdb_path, recorded_basename = resolve_pdb_path(exe_path, cv, explicit_pdb)
    except ValueError as e:
        return _fail(report, json_path, "pdb_name_mismatch", str(e), EXIT_PDB_NAME)
    report["expected_pdb_name"] = recorded_basename
    if not os.path.exists(pdb_path):
        return _fail(report, json_path, "pdb_missing", f"PDB not found: {pdb_path}", EXIT_INPUT)
    report["pdb"] = pdb_path
    report["pdb_size"] = os.path.getsize(pdb_path)
    print(f"PDB {pdb_path}: {report['pdb_size']} bytes")

    # Stages 2-6: MSF, PDB info, GUID+Age identity, TPI count. All mandatory.
    try:
        page_size, streams, _ = resolve_streams(pdb_path)
        report["pdb_stream_count"] = len(streams)
        idrec = read_pdb_guid_age(pdb_path, streams=streams, page_size=page_size)
        report["pdb_identity"] = {"guid": idrec["guid_hex"], "age": idrec["age"]}
        print(f"PDB identity: GUID={idrec['guid_hex']} Age={idrec['age']}")

        guid_match = cv["guid_bytes"] == idrec["guid_bytes"]
        age_match = cv["age"] == idrec["age"]
        report["identity_match"] = {
            "guid_match": guid_match,
            "age_match": age_match,
            "complete_match": guid_match and age_match,
        }
        if not guid_match or not age_match:
            return _fail(
                report, json_path, "identity_mismatch",
                f"PDB identity mismatch: GUID match={guid_match}, Age match={age_match} "
                f"(EXE GUID={cv['guid_hex']} Age={cv['age']}; "
                f"PDB GUID={idrec['guid_hex']} Age={idrec['age']}).",
                EXIT_IDENTITY,
            )

        tpi_records = tpi_record_count(pdb_path, streams=streams, page_size=page_size)
        report["tpi_records"] = tpi_records
        print(f"PDB TPI (type-info) records: {tpi_records}")
        if tpi_records < min_tpi_records:
            return _fail(
                report, json_path, "insufficient_symbols",
                f"PDB has only {tpi_records} type-info (TPI) records "
                f"(< {min_tpi_records}). It cannot resolve functions or source locations.",
                EXIT_STUB,
            )
    except (OSError, ValueError, struct.error) as e:
        return _fail(report, json_path, "pdb_malformed",
                     f"mandatory PDB verification failed: {e}", EXIT_INPUT)

    # Optional diagnostics: failures must never erase the mandatory verdict.
    try:
        src_paths = scan_source_paths(pdb_path)
        report["source_path_tokens"] = len(src_paths)
        report["sample_source_paths"] = src_paths[:20]
        print(f"PDB distinct embedded source-file paths: {len(src_paths)}")
        if len(src_paths) < min_source_paths:
            report.setdefault("warnings", []).append(
                f"only {len(src_paths)} embedded source paths; verify manually"
            )
    except (OSError, ValueError) as e:
        report.setdefault("warnings", []).append(f"source path diagnostic failed: {e}")
    if report["pdb_size"] < min_pdb_bytes:
        report.setdefault("warnings", []).append(
            f"PDB size {report['pdb_size']} < {min_pdb_bytes}"
        )
    try:
        diag = count_records_diagnostic(pdb_path)
        report["diagnostic"] = diag
        print(f"[diagnostic MSF-walk] modules={diag.get('module_count')} "
              f"function_symbols={diag.get('function_symbols')}")
    except Exception as e:  # noqa: BLE001 - optional only
        report.setdefault("warnings", []).append(f"DBI diagnostic failed: {e}")

    print("\nOK: EXE/PDB identity (GUID+Age) matches and the PDB has substantive "
          "debug type information.")
    report["verdict"] = "ok"
    _write(json_path, report)
    return 0, report


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--self-test", action="store_true",
                    help="Run built-in counter sanity checks and exit")
    ap.add_argument("--exe", required=False, help="Path to the Release EXE")
    ap.add_argument("--pdb", default=None, help="PDB path; auto-resolved if omitted")
    ap.add_argument("--json", default=None, help="Write a JSON report to this path")
    ap.add_argument("--min-pdb-bytes", type=int, default=100_000,
                    help="PDB below this size only gets a warning (default 100000)")
    ap.add_argument("--min-source-paths", type=int, default=20,
                    help="Fewer distinct source paths only gets a warning (default 20)")
    ap.add_argument("--min-tpi-records", type=int, default=5000,
                    help="Fewer TPI records => failure (default 5000)")
    args = ap.parse_args(argv)
    if args.self_test:
        return _self_test()
    if not args.exe:
        ap.error("--exe is required unless --self-test is given")
    code, _ = verify(
        args.exe, explicit_pdb=args.pdb, json_path=args.json,
        min_tpi_records=args.min_tpi_records,
        min_pdb_bytes=args.min_pdb_bytes,
        min_source_paths=args.min_source_paths,
    )
    return code


def _self_test():
    """Verify the record counter distinguishes a stub from a real sequence."""
    assert count_records(b"\x00\x00") == 0
    recs = struct.pack("<H", 2) + struct.pack("<H", 0x1234)
    recs += struct.pack("<H", 4) + struct.pack("<H", 0x5678) + b"\x00\x00"
    recs += b"\x00\x00"
    assert count_records(recs) == 2
    assert count_records(b"\x00" * 56) == 0
    for malformed in (b"\x08\x00\x01", b"\xff\xff\x00", b"\x04\x00ab"):
        try:
            count_records(malformed)
        except ValueError:
            pass
        else:
            raise AssertionError(f"malformed record accepted: {malformed!r}")
    print("symbols_check self-test: PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
