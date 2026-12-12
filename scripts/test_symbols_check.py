#!/usr/bin/env python3
"""Unit tests for scripts/symbols_check.py and scripts/symbols_manifest.py.

Run via `python3 -m unittest discover -s scripts -p "test_*.py"` (the same
command CI's test-scripts job uses). No MSVC or Windows required: a minimal
MSF 7.00 PDB is synthesised in a temp file to exercise the real parser.
"""

import os
import struct
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

import symbols_check  # noqa: E402
import symbols_manifest  # noqa: E402


def _make_msf(pdb_info: bytes, tpi: bytes, page_size: int = 4096) -> bytes:
    """Build a minimal MSF 7.00 file with streams: 0 empty, 1 pdb_info, 2 tpi."""
    streams = [b"", pdb_info, tpi]
    n_streams = len(streams)
    # Directory stream layout: num_streams, sizes[], then page lists.
    # Place streams on pages starting at page 1.
    page = 1
    stream_pages = []
    for s in streams:
        n = (len(s) + page_size - 1) // page_size
        stream_pages.append(list(range(page, page + n)) if n else [])
        page += n
    dir_data = struct.pack("<I", n_streams)
    dir_data += b"".join(struct.pack("<I", len(s) if s else 0xFFFFFFFF) for s in streams)
    for pages in stream_pages:
        dir_data += b"".join(struct.pack("<I", p) for p in pages)
    # Directory stream itself occupies pages after the data streams.
    padding = (-len(dir_data)) % page_size   # bounded to one page (< page_size)
    dir_data += b"\x00" * padding
    n_dir = len(dir_data) // page_size
    dir_pages = list(range(page, page + n_dir))
    page += n_dir

    superblock = bytearray(page_size)
    sig = b"Microsoft C/C++ MSF 7.00\r\n\x1aDS\x00\x00\x00"
    superblock[0:len(sig)] = sig
    struct.pack_into("<I", superblock, 32, page_size)
    struct.pack_into("<I", superblock, 36, 1)          # free block map
    struct.pack_into("<I", superblock, 40, page)       # num pages
    struct.pack_into("<I", superblock, 44, len(dir_data))
    struct.pack_into("<I", superblock, 52, 0)          # block map addr (inline mode)
    for i, p in enumerate(dir_pages):
        struct.pack_into("<I", superblock, 56 + 4 * i, p)

    out = bytearray(superblock)
    for s in streams:
        if not s:
            continue
        padded = s + b"\x00" * ((-len(s)) % page_size)
        out += padded
    out += dir_data
    return bytes(out)


def _pdb_info(guid: bytes, age: int) -> bytes:
    # version, signature, age, guid
    return struct.pack("<I", 20000404) + struct.pack("<I", 0x12345678) + \
        struct.pack("<I", age) + guid


def _tpi(records: int) -> bytes:
    header = struct.pack("<I", 20040203) + struct.pack("<I", 56) + b"\x00" * 48
    body = b""
    for i in range(records):
        # record = 2-byte length prefix (6) + type u16 + data u32
        body += struct.pack("<H", 6) + struct.pack("<H", 0x1001) + struct.pack("<I", i)
    return header + body + b"\x00"  # trailing terminator record (length 0)


class TestRecordCounter(unittest.TestCase):
    def test_empty(self):
        self.assertEqual(symbols_check.count_records(b""), 0)

    def test_two_records(self):
        recs = struct.pack("<H", 2) + struct.pack("<H", 0x1234)
        recs += struct.pack("<H", 4) + struct.pack("<H", 0x5678) + b"\x00\x00"
        self.assertEqual(symbols_check.count_records(recs), 2)

    def test_zero_length_stops(self):
        self.assertEqual(symbols_check.count_records(b"\x00\x00" + b"\xff" * 20), 0)


class TestTpiGate(unittest.TestCase):
    def test_stub_pdb_has_few_records(self):
        guid = bytes(range(16))
        blob = _make_msf(_pdb_info(guid, 1), _tpi(3))
        with tempfile.NamedTemporaryFile(suffix=".pdb", delete=False) as f:
            f.write(blob)
            path = f.name
        try:
            self.assertEqual(symbols_check.tpi_record_count(path), 3)
            rec = symbols_check.read_pdb_guid_age(path)
            self.assertEqual(rec["guid_bytes"], guid)
            self.assertEqual(rec["age"], 1)
        finally:
            os.unlink(path)

    def test_full_pdb_has_many_records(self):
        blob = _make_msf(_pdb_info(bytes(16), 7), _tpi(6000))
        with tempfile.NamedTemporaryFile(suffix=".pdb", delete=False) as f:
            f.write(blob)
            path = f.name
        try:
            self.assertEqual(symbols_check.tpi_record_count(path), 6000)
        finally:
            os.unlink(path)


class TestSourcePathScan(unittest.TestCase):
    def test_finds_paths(self):
        with tempfile.NamedTemporaryFile(suffix=".pdb", delete=False) as f:
            f.write(b"\x00C:\\work\\src\\main.rs\x00/rustc/abc/library/core/src/lib.rs\x00")
            path = f.name
        try:
            hits = symbols_check.scan_source_paths(path)
            self.assertEqual(len(hits), 2)
            self.assertTrue(any("main.rs" in h for h in hits))
        finally:
            os.unlink(path)

    def test_ignores_bare_filenames(self):
        with tempfile.NamedTemporaryFile(suffix=".pdb", delete=False) as f:
            f.write(b"\x00main.rs\x00")
            path = f.name
        try:
            self.assertEqual(symbols_check.scan_source_paths(path), [])
        finally:
            os.unlink(path)


class TestRustcVersionParser(unittest.TestCase):
    def test_parse(self):
        text = ("rustc 1.100.1 (20ddd0171 2026-11-25)\n"
                "binary: rustc\n"
                "commit-hash: 20ddd01716a87c0fcf06ae4752d85a4abc15bcdf\n"
                "commit-date: 2026-11-25\n"
                "host: x86_64-pc-windows-msvc\n"
                "release: 1.100.1\n"
                "LLVM version: 23.1.5\n")
        out = symbols_manifest.parse_rustc_version(text)
        self.assertEqual(out["host"], "x86_64-pc-windows-msvc")
        self.assertEqual(out["release"], "1.100.1")
        self.assertEqual(out["commit-hash"], "20ddd01716a87c0fcf06ae4752d85a4abc15bcdf")


if __name__ == "__main__":
    unittest.main()
