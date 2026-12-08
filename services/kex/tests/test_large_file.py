"""Large uploads are read from disk under a text budget (sources/large_file.py).

The contract under test: memory does not grow with the file (readers stop at the budget,
text formats read only a prefix), a partly read file says so in a warning, and a file that
cannot be read safely fails with a sentence the uploader can act on.
"""
import io
import os
import re
import sys
import zipfile
from pathlib import Path

import pytest
from openpyxl import Workbook

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src"))

from sources import file_handler, large_file  # noqa: E402
from sources.large_file import extract_large_file  # noqa: E402


def _regular(mimetype, filename):
    """The in-memory extractor the worker passes in."""
    return lambda data: file_handler.extract_text(data, mimetype, filename=filename)


def _never(data):
    raise AssertionError("the in-memory extractor must not be used here")


# ── Excel ─────────────────────────────────────────────────────────────────────


_INLINE_RE = re.compile(rb't="inlineStr"><is><t(?: [^>]*)?>(.*?)</t></is>', re.DOTALL)


def _with_shared_strings(path):
    """Rewrite a workbook so its text lives in xl/sharedStrings.xml, the way Excel saves
    it. Newer openpyxl versions write inline strings instead, which would leave the string
    table - the part this reader is about - out of the tests."""
    src = zipfile.ZipFile(path)
    members = {item.filename: src.read(item.filename) for item in src.infolist()}
    src.close()
    if "xl/sharedStrings.xml" in members:
        return
    table = []
    index = {}

    def ref(m):
        text = m.group(1)
        if text not in index:
            index[text] = len(table)
            table.append(text)
        return b't="s"><v>%d</v>' % index[text]

    for name in list(members):
        if name.startswith("xl/worksheets/") and name.endswith(".xml"):
            members[name] = _INLINE_RE.sub(ref, members[name])
    ns = b"http://schemas.openxmlformats.org/spreadsheetml/2006/main"
    members["xl/sharedStrings.xml"] = (
        b'<sst xmlns="' + ns + b'">' + b"".join(b"<si><t>" + t + b"</t></si>" for t in table) + b"</sst>"
    )
    members["[Content_Types].xml"] = members["[Content_Types].xml"].replace(
        b"</Types>",
        b'<Override PartName="/xl/sharedStrings.xml" ContentType="application/vnd.openxmlformats-'
        b'officedocument.spreadsheetml.sharedStrings+xml"/></Types>',
    )
    members["xl/_rels/workbook.xml.rels"] = members["xl/_rels/workbook.xml.rels"].replace(
        b"</Relationships>",
        b'<Relationship Id="rIdSst" Type="http://schemas.openxmlformats.org/officeDocument/2006/'
        b'relationships/sharedStrings" Target="sharedStrings.xml"/></Relationships>',
    )
    with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED) as dst:
        for name, data in members.items():
            dst.writestr(name, data)


def _xlsx(tmp_path, rows, name="big.xlsx"):
    wb = Workbook()
    ws = wb.active
    ws.title = "Daten"
    for r in range(rows):
        ws.append([f"Zeile {r}", r, "Wert " + "x" * 20])
    path = tmp_path / name
    wb.save(path)
    _with_shared_strings(path)
    return str(path)


def test_the_fixture_really_has_a_shared_string_table(tmp_path):
    z = zipfile.ZipFile(_xlsx(tmp_path, 3))
    assert z.read("xl/sharedStrings.xml").count(b"<si>") == 4  # 3 row labels + the repeated value
    assert b"inlineStr" not in z.read("xl/worksheets/sheet1.xml")


def test_xlsx_with_inline_strings_reads_the_same(tmp_path):
    wb = Workbook()
    wb.active.append(["Direkt in der Zelle", 7])
    path = tmp_path / "inline.xlsx"
    wb.save(path)
    text, warning = extract_large_file(str(path), "", "inline.xlsx", _never, budget=10_000)
    assert text == file_handler._extract_xlsx(path.read_bytes())
    assert "Direkt in der Zelle | 7" in text


def test_xlsx_stops_at_the_budget_and_says_so(tmp_path):
    path = _xlsx(tmp_path, 5000)
    text, warning = extract_large_file(path, "application/octet-stream", "big.xlsx", _never, budget=2000)
    assert text.startswith("Sheet: Daten\nZeile 0 | 0 | Wert")
    assert len(text) <= 2000
    assert "Zeile 4999" not in text
    assert "only the first 2,000 characters" in warning
    assert "not in the knowledge base" in warning


def test_xlsx_within_budget_is_complete_and_silent(tmp_path):
    path = _xlsx(tmp_path, 50)
    text, warning = extract_large_file(path, "application/octet-stream", "big.xlsx", _never, budget=1_000_000)
    assert "Zeile 0 |" in text and "Zeile 49 |" in text
    assert warning is None


def test_xlsx_output_matches_the_regular_reader(tmp_path):
    path = _xlsx(tmp_path, 30)
    text, _ = extract_large_file(path, "application/octet-stream", "big.xlsx", _never, budget=1_000_000)
    assert text == file_handler._extract_xlsx(Path(path).read_bytes())


def test_xlsx_formula_only_workbook_lists_formulas(tmp_path):
    wb = Workbook()
    wb.active["A1"] = "=SUM(B2:B13)"
    path = tmp_path / "model.xlsx"
    wb.save(path)
    text, warning = extract_large_file(str(path), "", "model.xlsx", _never, budget=10_000)
    assert "formulas without cached results" in text
    assert "=SUM(B2:B13)" in text
    assert warning is None


def test_xlsx_string_table_is_never_loaded_whole(tmp_path, monkeypatch):
    """The reason this reader exists: memory must not follow the workbook's string table."""
    import openpyxl.reader.excel as xl_reader
    import openpyxl.reader.strings as xl_strings

    def boom(*a, **k):
        raise AssertionError("the shared string table was loaded whole")

    monkeypatch.setattr(xl_reader, "read_string_table", boom)
    monkeypatch.setattr(xl_strings, "read_string_table", boom)
    path = _xlsx(tmp_path, 200)
    text, warning = extract_large_file(path, "", "big.xlsx", _never, budget=1_000_000)
    assert "Zeile 199 | 199 | Wert" in text
    assert warning is None


def test_xlsx_only_the_strings_the_rows_use_are_resolved(tmp_path):
    path = _xlsx(tmp_path, 5000)
    seen = {}
    original = large_file._resolve_strings

    def spy(p, part, wanted, limit, info=None):
        seen["wanted"] = len(wanted)
        return original(p, part, wanted, limit, info)

    large_file._resolve_strings = spy
    try:
        extract_large_file(path, "", "big.xlsx", _never, budget=2000)
    finally:
        large_file._resolve_strings = original
    # 5000 rows carry 5001 distinct strings; a 2000-character budget reads a few dozen rows.
    assert 0 < seen["wanted"] < 200


def test_xlsx_formatted_and_phonetic_strings_resolve_like_plain_text(tmp_path):
    sml = "http://schemas.openxmlformats.org/spreadsheetml/2006/main"
    path = _xlsx(tmp_path, 2)
    # Rewrite the string table: entry 0 becomes rich text with a phonetic guide.
    src = zipfile.ZipFile(path)
    out = tmp_path / "rich.xlsx"
    with zipfile.ZipFile(out, "w", zipfile.ZIP_DEFLATED) as dst:
        for item in src.infolist():
            data = src.read(item.filename)
            if item.filename == "xl/sharedStrings.xml":
                data = data.replace(
                    b"<si><t>Zeile 0</t></si>",
                    b"<si><r><t>Zeile </t></r><r><rPr/><t>Null</t></r><rPh sb=\"0\" eb=\"1\"><t>LESEHILFE</t></rPh></si>",
                )
                assert b"LESEHILFE" in data, "fixture drifted: the first string is not 'Zeile 0'"
            dst.writestr(item, data)
    src.close()
    assert sml.encode() in zipfile.ZipFile(out).read("xl/sharedStrings.xml")
    text, _ = extract_large_file(str(out), "", "rich.xlsx", _never, budget=100_000)
    assert "Zeile Null | 0 | Wert" in text
    assert "LESEHILFE" not in text
    assert text == file_handler._extract_xlsx(out.read_bytes())


def test_xlsx_dates_and_numbers_read_as_in_the_regular_reader(tmp_path):
    import datetime
    wb = Workbook()
    ws = wb.active
    ws.title = "Termine"
    ws.append(["Abnahme", datetime.date(2026, 12, 8), 1234.5, True, None, "  "])
    ws.append([None, None])
    ws.append(["Zweite Zeile", datetime.datetime(2026, 1, 2, 3, 4, 5)])
    path = tmp_path / "termine.xlsx"
    wb.save(path)
    _with_shared_strings(path)
    text, _ = extract_large_file(str(path), "", "termine.xlsx", _never, budget=100_000)
    assert text == file_handler._extract_xlsx(path.read_bytes())
    assert "2026-12-08" in text


# ── PDF ───────────────────────────────────────────────────────────────────────


def _pdf(tmp_path, pages):
    fitz = pytest.importorskip("fitz")
    doc = fitz.open()
    for n in range(pages):
        page = doc.new_page()
        page.insert_text((72, 72), f"Seite {n + 1}: " + "Der Vertrag regelt die Lieferung. " * 20, fontsize=8)
    path = tmp_path / "bericht.pdf"
    doc.save(path)
    doc.close()
    return str(path)


def test_pdf_is_read_page_by_page_until_the_budget(tmp_path):
    path = _pdf(tmp_path, 40)
    text, warning = extract_large_file(path, "application/pdf", "bericht.pdf", _never, budget=3000)
    assert text.startswith("Seite 1:")
    assert "Seite 40:" not in text
    assert len(text) <= 3000
    assert "only the first 3,000 characters" in warning


def test_pdf_within_budget_is_complete(tmp_path):
    path = _pdf(tmp_path, 5)
    text, warning = extract_large_file(path, "application/pdf", "bericht.pdf", _never, budget=1_000_000)
    assert "Seite 1:" in text and "Seite 5:" in text
    assert warning is None


def test_pdf_is_recognised_by_its_type_when_the_name_has_no_extension(tmp_path):
    path = _pdf(tmp_path, 2)
    text, _ = extract_large_file(path, "application/pdf", "bericht", _never, budget=1_000_000)
    assert "Seite 2:" in text


# ── text-like formats ─────────────────────────────────────────────────────────


def test_text_reads_only_a_prefix_of_a_huge_file(tmp_path):
    path = tmp_path / "log.txt"
    line = "Messwert an Station Nord: 42,7 Grad\n"
    path.write_bytes((line * 20_000).encode("utf-8"))  # ~700 KB
    text, warning = extract_large_file(str(path), "text/plain", "log.txt", _never, budget=1000)
    assert text.startswith("Messwert an Station Nord")
    assert len(text) <= 1000
    assert text.endswith("Grad")  # cut on a line break, not mid-line
    assert "only the first 1,000 characters" in warning


def test_text_within_reach_uses_the_regular_parser(tmp_path):
    path = tmp_path / "daten.json"
    path.write_bytes(('{"titel": "Jahresbericht der Stadtwerke", "ort": "Kiel"}').encode("utf-8"))
    text, warning = extract_large_file(
        str(path), "application/json", "daten.json", _regular("application/json", "daten.json"),
        budget=10_000,
    )
    assert text == "Jahresbericht der Stadtwerke\nKiel"
    assert warning is None


def test_csv_prefix_is_still_parsed_as_rows(tmp_path):
    path = tmp_path / "export.csv"
    path.write_bytes(("name,ort\n" + "Meier,Kiel\n" * 50_000).encode("utf-8"))
    text, warning = extract_large_file(str(path), "text/csv", "export.csv", _never, budget=2000)
    assert text.startswith("Columns: name, ort")
    assert "Row 1: name: Meier | ort: Kiel" in text
    assert warning is not None


def test_cut_off_html_keeps_the_words_and_drops_the_tags(tmp_path):
    path = tmp_path / "seite.html"
    path.write_bytes(("<html><body>" + "<p>Die Anlage läuft stabil.</p>\n" * 20_000).encode("utf-8"))
    text, warning = extract_large_file(str(path), "text/html", "seite.html", _never, budget=1000)
    assert "Die Anlage läuft stabil." in text
    assert "<p>" not in text
    assert warning is not None


def test_a_byte_prefix_never_ends_inside_a_character():
    data = ("ä" * 10).encode("utf-8")  # two bytes each, no line break
    for cut in range(1, len(data) + 1):
        large_file._trim_to_boundary(data[:cut]).decode("utf-8")  # must not raise
    assert large_file._trim_to_boundary(b"eins\nzwei\ndre") == b"eins\nzwei\n"


def test_text_with_umlauts_survives_the_cut_as_utf8(tmp_path):
    path = tmp_path / "notiz.md"
    path.write_bytes(("Übergröße " * 100_000).encode("utf-8"))  # one line, multi-byte
    text, _ = extract_large_file(str(path), "text/markdown", "notiz.md", _never, budget=500)
    assert text.startswith("Übergröße Übergröße")
    assert "Ã" not in text  # not decoded as latin-1


# ── Word / PowerPoint above the in-memory limit ───────────────────────────────


def test_pptx_is_read_from_its_xml_in_presentation_order(tmp_path):
    pptx = pytest.importorskip("pptx")
    prs = pptx.Presentation()
    for title in ("Ausgangslage", "Vorschlag", "Kosten"):
        slide = prs.slides.add_slide(prs.slide_layouts[5])
        slide.shapes.title.text = title
    path = tmp_path / "deck.pptx"
    prs.save(path)
    info = {"cut": False}
    text = large_file._read_pptx(str(path), 100_000, info)
    assert text == "Slide 1:\nAusgangslage\n\nSlide 2:\nVorschlag\n\nSlide 3:\nKosten"
    assert text == file_handler._extract_pptx(path.read_bytes())
    assert info["cut"] is False

    info = {"cut": False}
    text = large_file._read_pptx(str(path), 15, info)
    assert "Kosten" not in text
    assert info["cut"] is True


def test_docx_body_is_streamed_and_a_text_box_counts_once(tmp_path):
    w = "http://schemas.openxmlformats.org/wordprocessingml/2006/main"
    mc = "http://schemas.openxmlformats.org/markup-compatibility/2006"
    box = "<w:txbxContent><w:p><w:r><w:t>Im Kasten</w:t></w:r></w:p></w:txbxContent>"
    body = (
        f'<w:document xmlns:w="{w}" xmlns:mc="{mc}"><w:body>'
        "<w:p><w:r><w:t>Erster </w:t></w:r><w:r><w:t>Absatz</w:t></w:r></w:p>"
        f"<w:p><w:r><mc:AlternateContent><mc:Choice>{box}</mc:Choice>"
        f"<mc:Fallback>{box}</mc:Fallback></mc:AlternateContent></w:r></w:p>"
        "<w:tbl><w:tr><w:tc><w:p><w:r><w:t>Zelle A</w:t></w:r></w:p></w:tc></w:tr></w:tbl>"
        "</w:body></w:document>"
    )
    path = tmp_path / "bericht.docx"
    with zipfile.ZipFile(path, "w") as z:
        z.writestr("word/document.xml", body)
        z.writestr("word/media/bild.png", os.urandom(2048))
    text = large_file._read_docx(str(path), 100_000, {"cut": False})
    assert text == "Erster Absatz\n\nIm Kasten\n\nZelle A"


def test_office_files_take_the_lean_reader_only_above_the_in_memory_limit(tmp_path, monkeypatch):
    w = "http://schemas.openxmlformats.org/wordprocessingml/2006/main"
    path = tmp_path / "gross.docx"
    with zipfile.ZipFile(path, "w", zipfile.ZIP_STORED) as z:
        z.writestr("word/document.xml",
                   f'<w:document xmlns:w="{w}"><w:body><w:p><w:r><w:t>Kernaussage</w:t></w:r></w:p></w:body></w:document>')
        z.writestr("word/media/film.bin", os.urandom(2 * 1024 * 1024))
    monkeypatch.setenv("KEX_LARGE_FILE_INMEMORY_MB", "1")
    text, warning = extract_large_file(str(path), "", "gross.docx", _never, budget=10_000)
    assert text == "Kernaussage"
    assert warning is None


def test_xml_with_entities_is_refused(tmp_path):
    w = "http://schemas.openxmlformats.org/wordprocessingml/2006/main"
    bomb = (
        '<?xml version="1.0"?><!DOCTYPE d [<!ENTITY a "aaaaaaaaaa"><!ENTITY b "&a;&a;&a;&a;">]>'
        f'<w:document xmlns:w="{w}"><w:body><w:p><w:r><w:t>&b;</w:t></w:r></w:p></w:body></w:document>'
    )
    path = tmp_path / "boese.docx"
    with zipfile.ZipFile(path, "w") as z:
        z.writestr("word/document.xml", bomb)
    with pytest.raises(Exception) as exc:
        large_file._read_docx(str(path), 100_000, {"cut": False})
    assert "Entit" in type(exc.value).__name__ or "entit" in str(exc.value).lower()


# ── formats without a streaming reader ────────────────────────────────────────


def test_other_formats_are_read_in_memory_up_to_the_limit(tmp_path, monkeypatch):
    small = tmp_path / "mail.eml"
    small.write_bytes(b"Subject: Angebot\n\nHallo")
    seen = []
    text, warning = extract_large_file(str(small), "", "mail.eml", lambda d: seen.append(len(d)) or "ok", budget=100)
    assert (text, warning, seen) == ("ok", None, [23])

    big = tmp_path / "buch.epub"
    big.write_bytes(os.urandom(2 * 1024 * 1024))
    monkeypatch.setenv("KEX_LARGE_FILE_INMEMORY_MB", "1")
    with pytest.raises(ValueError, match=r"'\.epub' files are read up to 1 MB; this one has 2 MB"):
        extract_large_file(str(big), "", "buch.epub", _never, budget=100)


# ── files built to cost time or memory ────────────────────────────────────────


def _inflated(tmp_path, name, member):
    """A small container whose one XML part unpacks to far more than the file weighs."""
    w = "http://schemas.openxmlformats.org/wordprocessingml/2006/main"
    body = (f'<w:document xmlns:w="{w}"><w:body><w:p><w:r><w:t>Kernaussage</w:t></w:r></w:p>'
            + "<w:p/>" * 4000 + "</w:body></w:document>")
    path = tmp_path / name
    with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED) as z:
        z.writestr(member, body)
    assert os.path.getsize(path) < len(body) // 20
    return str(path), len(body)


def test_a_small_docx_that_unpacks_large_is_streamed_not_loaded(tmp_path, monkeypatch):
    path, unpacked = _inflated(tmp_path, "aufgeblaeht.docx", "word/document.xml")
    assert large_file._largest_xml_member(path) == unpacked
    monkeypatch.setattr(large_file, "_XML_INMEMORY_MAX", 1024)
    # Far below the in-memory file limit, and still not handed to the tree-building reader.
    text, warning = extract_large_file(path, "", "aufgeblaeht.docx", _never, budget=10_000)
    assert (text, warning) == ("Kernaussage", None)


def test_a_container_without_a_streaming_reader_is_refused_when_it_unpacks_large(tmp_path, monkeypatch):
    path, _ = _inflated(tmp_path, "aufgeblaeht.odt", "content.xml")
    monkeypatch.setattr(large_file, "_XML_INMEMORY_MAX", 1024)
    with pytest.raises(ValueError, match=r"unpacks to \d+ MB of markup"):
        extract_large_file(path, "", "aufgeblaeht.odt", _never, budget=10_000)
    # The same file is fine while its markup stays under the bound.
    monkeypatch.setattr(large_file, "_XML_INMEMORY_MAX", 64 * 1024 * 1024)
    assert extract_large_file(path, "", "aufgeblaeht.odt", lambda d: "gelesen", budget=10_000) == ("gelesen", None)


def test_not_a_zip_has_no_xml_member(tmp_path):
    path = tmp_path / "mail.eml"
    path.write_bytes(b"Subject: x\n\ny")
    assert large_file._largest_xml_member(str(path)) == 0


class _Switch:
    """Stands in for the time module: the time is up once ``late`` is set."""

    def __init__(self):
        self.late = False

    def monotonic(self):
        return 1e9 if self.late else 0.0


def _late_after_reads(monkeypatch, reads):
    """Let the reading time run out after ``reads`` reads that follow the opening of the
    workbook, i.e. somewhere inside the sheet."""
    clock = _Switch()
    monkeypatch.setattr(large_file, "time", clock)
    opener = large_file._open_workbook_lean
    plain_read = large_file._TimedFile.read
    count = {"n": None}

    def open_then_count(fh, data_only):
        result = opener(fh, data_only)
        count["n"] = 0
        return result

    def counted_read(self, *args):
        if count["n"] is not None:
            count["n"] += 1
            if count["n"] > reads:
                clock.late = True
        return plain_read(self, *args)

    monkeypatch.setattr(large_file, "_open_workbook_lean", open_then_count)
    monkeypatch.setattr(large_file._TimedFile, "read", counted_read)
    return clock


def test_reading_stops_when_the_time_is_up_and_keeps_what_it_has(tmp_path, monkeypatch):
    path = _xlsx(tmp_path, 9000)
    _late_after_reads(monkeypatch, 4)
    text, warning = extract_large_file(path, "", "big.xlsx", _never, budget=10_000_000)
    lines = text.splitlines()
    assert lines[0] == "Sheet: Daten"
    rows = lines[1:]
    assert 0 < len(rows) < 9000
    # Every row read before the time ran out has its text: the string table is resolved
    # under its own allowance.
    for n, line in enumerate(rows):
        assert line == f"Zeile {n} | {n} | Wert " + "x" * 20
    assert warning == (
        "Large file, partly ingested: reading stopped after 15 minutes (KEX_LARGE_FILE_READ_SECONDS). "
        "The rest of the file is not in the knowledge base."
    )


def test_a_sheet_of_empty_rows_ends_by_the_clock(tmp_path, monkeypatch):
    # No cell ever counts against the text budget here, and the reader yields nothing while
    # it walks the rows: only the clock on the file itself can end the read.
    wb = Workbook()
    path = tmp_path / "leer.xlsx"
    wb.save(path)
    members = {}
    with zipfile.ZipFile(path) as z:
        for item in z.infolist():
            members[item.filename] = z.read(item.filename)
    sheet = members["xl/worksheets/sheet1.xml"]
    rows = b"".join(b'<row r="%d"/>' % n for n in range(1, 200001))
    filled, hits = re.subn(rb"<sheetData\s*/>|<sheetData></sheetData>", b"<sheetData>" + rows + b"</sheetData>", sheet)
    assert hits == 1
    members["xl/worksheets/sheet1.xml"] = filled
    with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED) as z:
        for name, data in members.items():
            z.writestr(name, data)

    _late_after_reads(monkeypatch, 2)
    with pytest.raises(ValueError, match=r"took longer than 15 minutes and produced no text"):
        extract_large_file(str(path), "", "leer.xlsx", _never, budget=10_000_000)


def test_a_timed_file_reads_until_the_time_is_up(tmp_path, monkeypatch):
    clock = _Switch()
    monkeypatch.setattr(large_file, "time", clock)
    path = tmp_path / "daten.bin"
    path.write_bytes(b"abcdef")
    info = {"deadline": 10.0}
    with open(path, "rb") as fh:
        timed = large_file._TimedFile(fh, info)
        assert timed.read(3) == b"abc"
        assert timed.tell() == 3 and timed.seekable()
        clock.late = True
        with pytest.raises(large_file._ReadTimeUp):
            timed.read(3)
    assert info["time_cap"] is True


# ── fetching from the api's spool ─────────────────────────────────────────────


class _Resp:
    def __init__(self, status, chunks=()):
        self.status_code = status
        self._chunks = list(chunks)

    def iter_content(self, chunk_size=1):
        yield from self._chunks

    def __enter__(self):
        return self

    def __exit__(self, *a):
        return False


def _temp_leftovers():
    import tempfile
    return [n for n in os.listdir(tempfile.gettempdir()) if n.startswith("kex-large-")]


def test_fetch_streams_to_a_temp_file_and_releases_the_spool_entry(monkeypatch):
    calls = []

    def fake_get(url, headers=None, **kw):
        calls.append(("GET", url, headers, kw.get("stream")))
        return _Resp(200, [b"abc", b"", b"defg"])

    def fake_delete(url, headers=None, **kw):
        calls.append(("DELETE", url, headers, None))
        return _Resp(204)

    monkeypatch.setenv("GCTRL_INTERNAL_API_URL", "http://api:4000/")
    monkeypatch.setattr(large_file.requests, "get", fake_get)
    monkeypatch.setattr(large_file.requests, "delete", fake_delete)
    path = large_file.fetch_spooled_upload("job-1", "tok", expected_size=7)
    try:
        assert Path(path).read_bytes() == b"abcdefg"
    finally:
        os.remove(path)
    url = "http://api:4000/api/internal/kex-upload/job-1"
    assert calls == [("GET", url, {"X-Upload-Token": "tok"}, True),
                     ("DELETE", url, {"X-Upload-Token": "tok"}, None)]


def test_fetch_failures_leave_no_temp_file_and_keep_the_spool_entry(monkeypatch):
    large_file.remove_stale_temp_files()
    deleted = []
    monkeypatch.setattr(large_file.requests, "delete", lambda *a, **k: deleted.append(1))

    monkeypatch.setattr(large_file.requests, "get", lambda *a, **k: _Resp(404))
    with pytest.raises(ValueError, match="no longer on the server"):
        large_file.fetch_spooled_upload("job-2", "tok")

    monkeypatch.setattr(large_file.requests, "get", lambda *a, **k: _Resp(200, [b"abc"]))
    with pytest.raises(ValueError, match="arrived incomplete"):
        large_file.fetch_spooled_upload("job-2", "tok", expected_size=10)

    assert _temp_leftovers() == []
    assert deleted == []


def test_stale_temp_files_are_removed():
    import tempfile
    fd, path = tempfile.mkstemp(prefix="kex-large-")
    os.close(fd)
    large_file.remove_stale_temp_files()
    assert not os.path.exists(path)
