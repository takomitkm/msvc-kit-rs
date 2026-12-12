#!/usr/bin/env python3
"""Unit tests for scripts/symbols_check.py and scripts/symbols_manifest.py.

Run via `python3 -m unittest discover -s scripts -p "test_*.py"` (the same
command CI's test-scripts job uses). No MSVC or Windows required: minimal PE,
MSF 7.00 PDB and DBI fixtures are synthesized in temp files to exercise the
real mandatory verification entry point deterministically.
"""

import json
import os
import struct
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

import symbols_check  # noqa: E402
import symbols_manifest  # noqa: E402


GUID_A = bytes.fromhex("00112233445566778899AABBCCDDEEFF")
GUID_B = bytes.fromhex("FFEEDDCCBBAA99887766554433221100")


def _make_msf(streams, page_size=4096):
    """Build a minimal MSF 7.00 file with the given list of byte strings."""
    page = 1
    stream_pages = []
    for s in streams:
        n = (len(s) + page_size - 1) // page_size
        stream_pages.append(list(range(page, page + n)) if n else [])
        page += n
    dir_data = struct.pack("<I", len(streams))
    dir_data += b"".join(struct.pack("<I", len(s) if s else 0xFFFFFFFF) for s in streams)
    for pages in stream_pages:
        dir_data += b"".join(struct.pack("<I", p) for p in pages)
    padding = (-len(dir_data)) % page_size
    dir_data += b"\x00" * padding
    n_dir = len(dir_data) // page_size
    dir_pages = list(range(page, page + n_dir))

    superblock = bytearray(page_size)
    sig = b"Microsoft C/C++ MSF 7.00\r\n\x1aDS\x00\x00\x00"
    superblock[0:len(sig)] = sig
    struct.pack_into("<I", superblock, 32, page_size)
    struct.pack_into("<I", superblock, 36, 1)
    struct.pack_into("<I", superblock, 40, page + n_dir)
    struct.pack_into("<I", superblock, 44, len(dir_data))
    struct.pack_into("<I", superblock, 52, 0)
    for i, p in enumerate(dir_pages):
        struct.pack_into("<I", superblock, 56 + 4 * i, p)

    out = bytearray(superblock)
    for s in streams:
        if s:
            out += s + b"\x00" * ((-len(s)) % page_size)
    out += dir_data
    return bytes(out)


def _pdb_info(guid, age):
    return struct.pack("<III", 20000404, 0x12345678, age) + guid


def _tpi(records):
    header = struct.pack("<II", 20040203, 56) + b"\x00" * 48
    body = b""
    for i in range(records):
        body += struct.pack("<HHI", 6, 0x1001, i)
    return header + body + b"\x00\x00"


def _malformed_tpi():
    header = struct.pack("<II", 20040203, 56) + b"\x00" * 48
    return header + struct.pack("<H", 32) + b"\x00\x01"


def _make_pe(guid, age, pdb_name):
    """Build a minimal PE32+ with one .rdata section and a CodeView RSDS entry."""
    header = bytearray(0x200)
    header[0:2] = b"MZ"
    struct.pack_into("<I", header, 0x3C, 0x80)
    header[0x80:0x84] = b"PE\0\0"
    coff = 0x84
    struct.pack_into("<H", header, coff + 2, 1)      # one section
    struct.pack_into("<H", header, coff + 16, 240)   # size of optional header
    opt = coff + 20
    struct.pack_into("<H", header, opt, 0x20B)       # PE32+
    # Debug directory data entry 6 (IMAGE_DIRECTORY_ENTRY_DEBUG): RVA 0x1000.
    struct.pack_into("<II", header, opt + 112 + 6 * 8, 0x1000, 28)
    sec_off = opt + 240
    header[sec_off:sec_off + 8] = b".rdata\0\0"
    struct.pack_into("<IIII", header, sec_off + 8, 0x100, 0x1000, 0x400, 0x200)
    pe = bytes(header) + b"\x00" * (0x200 - len(header))

    cv = b"RSDS" + guid + struct.pack("<I", age) + pdb_name.encode() + b"\x00"
    debug_dir = struct.pack("<IIHHIII", 0, 0, 0, 0, 2, len(cv), 0x1100)
    rdata = bytearray(0x200)
    rdata[0:28] = debug_dir
    rdata[0x100:0x100 + len(cv)] = cv
    return pe + bytes(rdata)


class _FixtureTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)

    def _write(self, name, data):
        path = os.path.join(self.tmp.name, name)
        with open(path, "wb") as f:
            f.write(data)
        return path

    def pair(self, *, cv_guid=GUID_A, cv_age=1, pdb_guid=GUID_A, pdb_age=1,
             pdb_name=b"symbols.pdb", tpi_records=6000, malformed_tpi=False,
             explicit_pdb=None, rdp_name=None, pdb_info=None, streams=None,
             min_tpi_records=5000, json_name=None):
        exe = self._write("sample.exe", _make_pe(cv_guid, cv_age, rdp_name or pdb_name.decode()))
        if streams is None:
            streams = [b"", pdb_info if pdb_info is not None else _pdb_info(pdb_guid, pdb_age),
                       _malformed_tpi() if malformed_tpi else _tpi(tpi_records)]
        pdb = self._write(pdb_name.decode().replace("/", "_").replace("\\", "_"),
                          _make_msf(streams))
        report_path = os.path.join(self.tmp.name, json_name or "report.json")
        code, report = symbols_check.verify(
            exe, explicit_pdb=explicit_pdb or pdb, json_path=report_path,
            min_tpi_records=min_tpi_records,
        )
        with open(report_path, encoding="utf-8") as f:
            on_disk = json.load(f)
        self.assertEqual(on_disk, report)
        return code, report


class TestRecordCounter(unittest.TestCase):
    def test_empty(self):
        self.assertEqual(symbols_check.count_records(b"\x00\x00"), 0)

    def test_two_records(self):
        recs = struct.pack("<HH", 2, 0x1234) + struct.pack("<HHI", 4, 0x5678, 0)
        self.assertEqual(symbols_check.count_records(recs + b"\x00\x00"), 2)

    def test_zero_length_stops(self):
        self.assertEqual(symbols_check.count_records(b"\x00\x00" + b"\xff" * 20), 0)

    def test_malformed_record_raises(self):
        with self.assertRaises(ValueError):
            symbols_check.count_records(b"\x08\x00\x01")


class TestMandatoryVerification(_FixtureTest):
    def test_guid_match_age_match_passes_with_complete_identity(self):
        code, report = self.pair()
        self.assertEqual(code, 0)
        self.assertEqual(report["verdict"], "ok")
        self.assertTrue(report["identity_match"]["guid_match"])
        self.assertTrue(report["identity_match"]["age_match"])
        self.assertTrue(report["identity_match"]["complete_match"])

    def test_guid_match_age_mismatch_fails(self):
        code, report = self.pair(pdb_age=2)
        self.assertEqual(code, symbols_check.EXIT_IDENTITY)
        self.assertEqual(report["verdict"], "identity_mismatch")
        self.assertTrue(report["identity_match"]["guid_match"])
        self.assertFalse(report["identity_match"]["age_match"])
        self.assertIn("GUID match=True", report["message"])
        self.assertIn("Age match=False", report["message"])

    def test_guid_mismatch_age_match_fails(self):
        code, report = self.pair(pdb_guid=GUID_B)
        self.assertEqual(code, symbols_check.EXIT_IDENTITY)
        self.assertFalse(report["identity_match"]["guid_match"])
        self.assertTrue(report["identity_match"]["age_match"])

    def test_pdb_identity_parse_failure_fails(self):
        code, report = self.pair(streams=[b"", b"bad", _tpi(6000)])
        self.assertEqual(code, symbols_check.EXIT_INPUT)
        self.assertEqual(report["verdict"], "pdb_malformed")

    def test_missing_pdb_info_stream_fails(self):
        code, report = self.pair(streams=[b"", _pdb_info(GUID_A, 1)])
        self.assertEqual(code, symbols_check.EXIT_INPUT)
        self.assertEqual(report["verdict"], "pdb_malformed")
        self.assertIn("TPI", report["message"])

    def test_missing_tpi_stream_fails(self):
        code, report = self.pair(streams=[b"", _pdb_info(GUID_A, 1)])
        self.assertEqual(code, symbols_check.EXIT_INPUT)
        self.assertEqual(report["verdict"], "pdb_malformed")
        self.assertIn("TPI", report["message"])

    def test_malformed_tpi_stream_fails(self):
        code, report = self.pair(malformed_tpi=True)
        self.assertEqual(code, symbols_check.EXIT_INPUT)
        self.assertEqual(report["verdict"], "pdb_malformed")

    def test_unreadable_pdb_never_passes(self):
        exe = self._write("sample.exe", _make_pe(GUID_A, 1, "symbols.pdb"))
        pdb = self._write("symbols.pdb", b"not an MSF file")
        report_path = os.path.join(self.tmp.name, "report.json")
        code, report = symbols_check.verify(exe, explicit_pdb=pdb, json_path=report_path)
        self.assertEqual(code, symbols_check.EXIT_INPUT)
        self.assertEqual(report["verdict"], "pdb_malformed")

    def test_diagnostic_failure_after_tpi_parse_still_enforces_mandatory_gate(self):
        code, report = self.pair()
        self.assertEqual(code, 0)
        # A broken DBI stream must not turn the successful mandatory result into OK-by-accident
        # or erase the TPI count. It is optional and only adds a warning.
        self.assertIn("tpi_records", report)
        self.assertEqual(report["tpi_records"], 6000)
        original = symbols_check.count_records_diagnostic
        try:
            symbols_check.count_records_diagnostic = lambda _: (_ for _ in ()).throw(RuntimeError("boom"))
            code2, report2 = symbols_check.verify(
                os.path.join(self.tmp.name, "sample.exe"),
                explicit_pdb=os.path.join(self.tmp.name, "symbols.pdb"),
                min_tpi_records=5000,
            )
            self.assertEqual(code2, 0)
            self.assertTrue(any("DBI diagnostic failed" in w for w in report2.get("warnings", [])))
            self.assertEqual(report2["tpi_records"], 6000)
        finally:
            symbols_check.count_records_diagnostic = original

    def test_below_minimum_tpi_fails(self):
        code, report = self.pair(tpi_records=3)
        self.assertEqual(code, symbols_check.EXIT_STUB)
        self.assertEqual(report["verdict"], "insufficient_symbols")


class TestPdbFilename(_FixtureTest):
    def test_expected_filename_passes(self):
        code, _ = self.pair(pdb_name=b"symbols.pdb")
        self.assertEqual(code, 0)

    def test_explicit_pdb_filename_mismatch_fails(self):
        other = self._write("wrong.pdb", _make_msf([b"", _pdb_info(GUID_A, 1), _tpi(6000)]))
        code, report = self.pair(explicit_pdb=other)
        self.assertEqual(code, symbols_check.EXIT_PDB_NAME)
        self.assertEqual(report["verdict"], "pdb_name_mismatch")

    def test_rsds_path_with_directory_components_uses_basename(self):
        code, report = self.pair(
            pdb_name=b"symbols.pdb",
            rdp_name=r"C:\build\out\symbols.pdb",
            explicit_pdb=os.path.join(self.tmp.name, "symbols.pdb"),
        )
        self.assertEqual(code, 0)
        self.assertEqual(report["expected_pdb_name"], "symbols.pdb")

    def test_invalid_rsds_filename_fails(self):
        code, report = self.pair(pdb_name=b"symbols.pdb", rdp_name=r"C:\build\..\..\etc\passwd")
        self.assertEqual(code, symbols_check.EXIT_PDB_NAME)
        self.assertEqual(report["verdict"], "pdb_name_mismatch")

    def test_empty_rsds_filename_fails(self):
        with self.assertRaises(ValueError):
            symbols_check._safe_pdb_basename("")
        with self.assertRaises(ValueError):
            symbols_check._safe_pdb_basename("\\")
        # The mandatory entry point must reject an EXE whose RSDS name is empty:
        # its filename validator raises before any PDB fallback is considered.
        exe = self._write("sample.exe", _make_pe(GUID_A, 1, ""))
        pdb = self._write("symbols.pdb", _make_msf([b"", _pdb_info(GUID_A, 1), _tpi(6000)]))
        code, report = symbols_check.verify(exe, explicit_pdb=pdb)
        self.assertEqual(code, symbols_check.EXIT_PDB_NAME)
        self.assertEqual(report["verdict"], "pdb_name_mismatch")


class TestManifest(_FixtureTest):
    def _manifest(self, **kwargs):
        exe = self._write("sample.exe", _make_pe(kwargs.get("cv_guid", GUID_A),
                                                  kwargs.get("cv_age", 1),
                                                  kwargs.get("rdp_name", "symbols.pdb")))
        pdb = self._write("symbols.pdb", _make_msf([
            b"", _pdb_info(kwargs.get("pdb_guid", GUID_A), kwargs.get("pdb_age", 1)),
            _tpi(6000),
        ]))
        output = os.path.join(self.tmp.name, "manifest.json")
        code = symbols_manifest.main([
            "--exe", exe, "--pdb", pdb, "--tag", "v1.2.3", "--sha", "abc123",
            "--target", "x86_64-pc-windows-msvc", "--output", output,
        ])
        return code, output

    def test_manifest_reports_full_identity_match(self):
        code, output = self._manifest()
        self.assertEqual(code, 0)
        with open(output, encoding="utf-8") as f:
            manifest = json.load(f)
        pdb = manifest["pdb"]
        self.assertTrue(pdb["guid_match"])
        self.assertTrue(pdb["age_match"])
        self.assertTrue(pdb["complete_identity_match"])
        self.assertEqual(pdb["guid"], GUID_A.hex().upper())
        self.assertEqual(pdb["age"], 1)
        self.assertEqual(pdb["codeview_guid"], GUID_A.hex().upper())
        self.assertEqual(pdb["codeview_age"], 1)
        self.assertEqual(manifest["release_tag"], "v1.2.3")
        self.assertEqual(manifest["source_commit_sha"], "abc123")
        self.assertEqual(manifest["target_triple"], "x86_64-pc-windows-msvc")
        self.assertIn("sha256", manifest["exe"])
        self.assertIn("sha256", manifest["pdb"])

    def test_manifest_identity_mismatch_fails_without_output(self):
        with self.assertRaises(SystemExit):
            self._manifest(pdb_age=42)
        self.assertFalse(os.path.exists(os.path.join(self.tmp.name, "manifest.json")))

    def test_manifest_filename_mismatch_fails_without_output(self):
        exe = self._write("sample.exe", _make_pe(GUID_A, 1, "symbols.pdb"))
        pdb = self._write("other.pdb", _make_msf([b"", _pdb_info(GUID_A, 1), _tpi(6000)]))
        output = os.path.join(self.tmp.name, "manifest.json")
        with self.assertRaises(SystemExit):
            symbols_manifest.main([
                "--exe", exe, "--pdb", pdb, "--tag", "v1.2.3", "--sha", "abc123",
                "--target", "x86_64-pc-windows-msvc", "--output", output,
            ])
        self.assertFalse(os.path.exists(output))


class TestTpiGate(unittest.TestCase):
    def test_stub_pdb_has_few_records(self):
        guid = bytes(range(16))
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "stub.pdb")
            with open(path, "wb") as f:
                f.write(_make_msf([b"", _pdb_info(guid, 1), _tpi(3)]))
            self.assertEqual(symbols_check.tpi_record_count(path), 3)
            rec = symbols_check.read_pdb_guid_age(path)
            self.assertEqual(rec["guid_bytes"], guid)
            self.assertEqual(rec["age"], 1)

    def test_full_pdb_has_many_records(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "full.pdb")
            with open(path, "wb") as f:
                f.write(_make_msf([b"", _pdb_info(bytes(16), 7), _tpi(6000)]))
            self.assertEqual(symbols_check.tpi_record_count(path), 6000)

    def test_missing_tpi_stream_raises(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "notpi.pdb")
            with open(path, "wb") as f:
                f.write(_make_msf([b"", _pdb_info(GUID_A, 1)]))
            with self.assertRaises(ValueError):
                symbols_check.tpi_record_count(path)


class TestSourcePathScan(unittest.TestCase):
    def test_finds_paths(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "paths.pdb")
            with open(path, "wb") as f:
                f.write(b"\x00C:\\work\\src\\main.rs\x00/rustc/abc/library/core/src/lib.rs\x00")
            hits = symbols_check.scan_source_paths(path)
            self.assertEqual(len(hits), 2)
            self.assertTrue(any("main.rs" in h for h in hits))

    def test_ignores_bare_filenames(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "paths.pdb")
            with open(path, "wb") as f:
                f.write(b"\x00main.rs\x00")
            self.assertEqual(symbols_check.scan_source_paths(path), [])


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
