"""
Large uploads: fetched from the api's upload spool and read FROM DISK under a text budget.

Files up to 25 MB travel base64-encoded inside the job and are parsed in memory by
``file_handler``. A file above that arrives by reference (api-rs ``routes/kex_stream.rs``):
the worker downloads it to a temp file with the one-time token from its job, and this module
reads it without ever holding more than a bounded part of it in memory. The worker's memory
limit stays what it was; what grows with the file is disk and time.

How each format is read:

* PDF: page by page from the file (PyMuPDF); a scanned PDF is OCRed page by page.
* Excel (.xlsx/.xlsm): row by row from the file (openpyxl read-only); of the workbook's
  string table only the entries those rows use are read, so its size does not matter.
* Word / PowerPoint: with the regular reader up to ``KEX_LARGE_FILE_INMEMORY_MB``; above
  that, straight from the XML parts, so embedded pictures and media are never loaded.
* CSV, text, Markdown, JSON, XML, YAML, TOML, HTML: only the first part of the file is read.
* Everything else (images, e-mail, EPUB, ...): with the regular reader, up to
  ``KEX_LARGE_FILE_INMEMORY_MB``.

The text budget (``KEX_LARGE_FILE_MAX_CHARS``, default 2,000,000 characters, roughly a
thousand pages) exists because extraction time grows with the text: every character passes
entity recognition and embedding. A reader stops once it has collected the budget, the result
is cut to it, and the job reports that as a warning instead of running for days. A table with
hundreds of megabytes of cell text is not knowledge-graph material; it belongs in a database.

Deliberately free of ``bytes``/``dict``/``list`` parameter annotations: the production image
is Cython-compiled, where such an annotation is an exact-type check at call time.
"""

import io
import logging
import os
import re
import tempfile
import time
import zipfile

import requests

try:
    # Uploaded Office files are untrusted XML: defusedxml refuses entity expansion and
    # external entities outright.
    from defusedxml import ElementTree as ET
except ImportError:  # pragma: no cover - present in every kex image
    # The stdlib parser does not fetch external entities and its expat (>= 2.4.1) bounds
    # entity amplification; good enough as a fallback, not as the default.
    import xml.etree.ElementTree as ET

from . import file_handler

logger = logging.getLogger(__name__)

MB = 1024 * 1024
_TMP_PREFIX = "kex-large-"

# Formats where a prefix of the file is still meaningful text.
_TEXT_EXTENSIONS = (
    ".csv", ".txt", ".text", ".log", ".md", ".markdown",
    ".json", ".xml", ".yaml", ".yml", ".toml", ".html", ".htm",
)

_A_NS = "{http://schemas.openxmlformats.org/drawingml/2006/main}"
_W_NS = "{http://schemas.openxmlformats.org/wordprocessingml/2006/main}"
_P_NS = "{http://schemas.openxmlformats.org/presentationml/2006/main}"
_R_NS = "{http://schemas.openxmlformats.org/officeDocument/2006/relationships}"
_MC_FALLBACK = "{http://schemas.openxmlformats.org/markup-compatibility/2006}Fallback"
_PKG_REL = "{http://schemas.openxmlformats.org/package/2006/relationships}Relationship"
_SLIDE_RE = re.compile(r"^ppt/slides/slide(\d+)\.xml$")

# One XML part larger than this is not read (a slide or document body never is).
_XML_PART_MAX = 512 * MB

# A reader that builds the whole XML tree in memory (python-docx, python-pptx, odf) gets a
# container only while its largest XML part unpacks to less than this. Deflate shrinks
# repetitive XML a thousandfold: a 30 MB file can hold gigabytes of markup.
_XML_INMEMORY_MAX = 64 * MB


def _env_int(name, default):
    try:
        value = int(str(os.environ.get(name, "")).strip() or default)
    except ValueError:
        return default
    return value if value > 0 else default


def max_chars():
    """Text budget for one large file, in characters."""
    return _env_int("KEX_LARGE_FILE_MAX_CHARS", 2_000_000)


def _ocr_max_pages():
    return _env_int("KEX_LARGE_FILE_OCR_MAX_PAGES", 300)


def _inmemory_max_bytes():
    return _env_int("KEX_LARGE_FILE_INMEMORY_MB", 128) * MB


def _read_seconds():
    """Longest time the readers spend on one file before they stop with what they have.
    OCR is bounded by its page cap instead: it is slow by nature."""
    return _env_int("KEX_LARGE_FILE_READ_SECONDS", 900)


def _out_of_time(info):
    """True once the reading time of this file is used up; remembers it for the warning."""
    if info is None or "deadline" not in info:
        return False
    if time.monotonic() > info["deadline"]:
        info["time_cap"] = True
        return True
    return False


class _ReadTimeUp(Exception):
    """The reading time of this file is used up."""


class _TimedFile:
    """A file object that stops answering once the reading time is used up.

    A reader that walks a container without yielding (openpyxl over a sheet of empty rows)
    never reaches a check in our own loops; every byte it wants comes through here.
    """

    def __init__(self, fh, info):
        self._fh = fh
        self._info = info

    def read(self, *args):
        if _out_of_time(self._info):
            raise _ReadTimeUp()
        return self._fh.read(*args)

    def __getattr__(self, name):
        return getattr(self._fh, name)


def _largest_xml_member(path):
    """Unpacked size of the largest XML part of a zip container (0 when it is no zip).
    zipfile never yields more than the size a member declares, so the figure is a bound."""
    try:
        with zipfile.ZipFile(path) as z:
            return max(
                (i.file_size for i in z.infolist()
                 if i.filename.lower().endswith((".xml", ".rels", ".xhtml", ".html", ".htm"))),
                default=0,
            )
    except (zipfile.BadZipFile, OSError):
        return 0


# ── fetching ──────────────────────────────────────────────────────────────────


def _internal_api_url():
    return (os.environ.get("GCTRL_INTERNAL_API_URL") or "http://gctrl-api:4000").rstrip("/")


def remove_stale_temp_files():
    """Delete temp files an earlier, interrupted large job left behind. Call only while no
    large job is running in this process (the worker serialises them)."""
    tmp = tempfile.gettempdir()
    try:
        names = os.listdir(tmp)
    except OSError:
        return
    for name in names:
        if name.startswith(_TMP_PREFIX):
            try:
                os.remove(os.path.join(tmp, name))
            except OSError:
                pass


def fetch_spooled_upload(file_ref, token, expected_size=None):
    """Download a spooled upload to a temp file and return its path.

    The api deletes nothing by itself here: after a complete download this function asks it
    to drop the spool entry (best effort; the api's sweep catches what is left). The caller
    owns the returned file and must remove it.
    """
    url = f"{_internal_api_url()}/api/internal/kex-upload/{file_ref}"
    headers = {"X-Upload-Token": token or ""}
    fd, path = tempfile.mkstemp(prefix=_TMP_PREFIX)
    written = 0
    try:
        with os.fdopen(fd, "wb") as out:
            with requests.get(url, headers=headers, stream=True, timeout=(10, 300),
                              allow_redirects=False) as resp:
                if resp.status_code == 404:
                    raise ValueError(
                        "The uploaded file is no longer on the server (it was removed before "
                        "extraction started). Please upload it again."
                    )
                if resp.status_code != 200:
                    raise ValueError(f"Could not fetch the uploaded file (HTTP {resp.status_code})")
                for chunk in resp.iter_content(chunk_size=MB):
                    if chunk:
                        out.write(chunk)
                        written += len(chunk)
        if expected_size is not None and int(expected_size) != written:
            raise ValueError(
                f"The uploaded file arrived incomplete ({written} of {expected_size} bytes). "
                "Please upload it again."
            )
    except BaseException:
        try:
            os.remove(path)
        except OSError:
            pass
        raise
    try:
        requests.delete(url, headers=headers, timeout=10, allow_redirects=False)
    except Exception as exc:  # noqa: BLE001 - the api's sweep removes it later
        logger.info(f"large upload {file_ref}: spool entry not released ({type(exc).__name__})")
    return path


# ── reading ───────────────────────────────────────────────────────────────────


def extract_large_file(path, mimetype, filename, extract_bytes, page_hook=None, budget=None):
    """Extract text from the file at ``path`` within ``budget`` characters.

    ``extract_bytes(data) -> str`` is the regular in-memory extractor (file_handler plus the
    worker's vision layer); it is used where a format has no streaming reader and the file is
    small enough to hold.

    Returns ``(text, warning)``: ``warning`` is ``None`` when the whole file was read, else
    one sentence saying what was left out.
    """
    budget = budget or max_chars()
    ext = file_handler._ext_of(filename)
    base_mime = (mimetype or "").split(";")[0].strip().lower()
    info = {"cut": False, "ocr_page_cap": 0, "time_cap": False,
            "deadline": time.monotonic() + _read_seconds()}

    if ext == ".pdf" or (not ext and base_mime == "application/pdf"):
        text = _read_pdf(path, budget, page_hook, filename, info)
    elif ext in (".xlsx", ".xlsm"):
        text = _read_xlsx(path, budget, info, extract_bytes)
    elif ext in (".docx", ".pptx") and (
        os.path.getsize(path) > _inmemory_max_bytes()
        or _largest_xml_member(path) > _XML_INMEMORY_MAX
    ):
        text = _read_pptx(path, budget, info) if ext == ".pptx" else _read_docx(path, budget, info)
    elif ext in _TEXT_EXTENSIONS:
        text = _read_text_like(path, ext, budget, info, extract_bytes)
    else:
        text = _read_in_memory(path, ext, extract_bytes)

    if len(text) > budget:
        text = _cut(text, budget)
        info["cut"] = True
    return text, _warning(info, budget)


def _warning(info, budget):
    parts = []
    if info.get("ocr_page_cap"):
        parts.append(
            f"only the first {info['ocr_page_cap']} scanned pages were read "
            "(KEX_LARGE_FILE_OCR_MAX_PAGES)"
        )
    if info.get("time_cap"):
        parts.append(
            f"reading stopped after {_read_seconds() // 60} minutes (KEX_LARGE_FILE_READ_SECONDS)"
        )
    elif info.get("cut"):
        parts.append(f"only the first {budget:,} characters were extracted (KEX_LARGE_FILE_MAX_CHARS)")
    if not parts:
        return None
    return ("Large file, partly ingested: " + " and ".join(parts)
            + ". The rest of the file is not in the knowledge base.")


def _cut(text, budget):
    """The first ``budget`` characters, ending on a line break when one is near."""
    head = text[:budget]
    nl = head.rfind("\n", max(0, budget - max(200, budget // 20)))
    return head[:nl] if nl > 0 else head


def _read_in_memory(path, ext, extract_bytes):
    limit = _inmemory_max_bytes()
    size = os.path.getsize(path)
    if size > limit:
        kind = f"'{ext}' files" if ext else "Files of this type"
        raise ValueError(
            f"{kind} are read up to {limit // MB} MB; this one has {size // MB} MB. "
            "PDF, Excel, Word, PowerPoint, CSV and plain-text files are read at any size."
        )
    _refuse_inflated(path)
    with open(path, "rb") as fh:
        return extract_bytes(fh.read())


def _refuse_inflated(path):
    """Stop before a reader that holds the whole XML tree gets a container that unpacks
    to far more than its size."""
    unpacked = _largest_xml_member(path)
    if unpacked > _XML_INMEMORY_MAX:
        raise ValueError(
            f"This file unpacks to {unpacked // MB} MB of markup in one part, too much to read "
            "in memory. Split it, or save it as PDF, and upload it again."
        )


# ── PDF ───────────────────────────────────────────────────────────────────────


def _read_pdf(path, budget, page_hook, filename, info):
    try:
        import fitz  # PyMuPDF
    except ImportError:
        raise ValueError("PyMuPDF is required to read large PDF files")

    doc = fitz.open(path, filetype="pdf")
    try:
        parts = []
        total = 0
        pages = doc.page_count
        for num in range(pages):
            t = doc.load_page(num).get_text("text")
            if t and t.strip():
                parts.append(t.strip())
                total += len(t)
            if total > budget:
                if num + 1 < pages:
                    info["cut"] = True
                break
            if _out_of_time(info):
                break
        if parts:
            return file_handler._clean_pdf_text("\n\n".join(parts))
        logger.info("Large PDF has no embedded text - OCR page by page")
        return file_handler._clean_pdf_text(_ocr_pdf(doc, budget, page_hook, filename, info))
    finally:
        doc.close()


def _ocr_pdf(doc, budget, page_hook, filename, info):
    """file_handler._ocr_pdf on an open document, with a page cap and the text budget."""
    try:
        import fitz  # PyMuPDF
        import pytesseract  # type: ignore
        from PIL import Image  # type: ignore
    except ImportError as exc:
        raise ValueError(f"OCR dependencies missing ({exc})")

    matrix = fitz.Matrix(2.5, 2.5)
    vision_pages = _env_int("KEX_VISION_PDF_MAX_PAGES", 5)
    cap = _ocr_max_pages()
    pages = doc.page_count
    parts = []
    total = 0
    for num in range(pages):
        if num >= cap:
            info["ocr_page_cap"] = cap
            break
        try:
            png = doc.load_page(num).get_pixmap(matrix=matrix).tobytes("png")
            text = ""
            if page_hook is not None and num < vision_pages:
                try:
                    text = page_hook(png, num, filename) or ""
                except Exception as exc:  # noqa: BLE001 - vision is best-effort per page
                    logger.warning(f"vision transcription failed on PDF page {num} -> OCR: {exc}")
                    text = ""
            if not text.strip():
                text = pytesseract.image_to_string(Image.open(io.BytesIO(png)), lang=file_handler.OCR_LANGS)
            if text and text.strip():
                parts.append(text.strip())
                total += len(text)
        except Exception as exc:  # noqa: BLE001 - one bad page must not lose the rest
            logger.warning(f"OCR failed on PDF page {num}: {exc}")
        if total > budget:
            if num + 1 < pages:
                info["cut"] = True
            break
    if not parts:
        raise ValueError("PDF contained no extractable text (OCR found nothing)")
    logger.info(f"OCR extracted text from {len(parts)} page(s)")
    return "\n\n".join(parts)


# ── Excel ─────────────────────────────────────────────────────────────────────
#
# openpyxl streams the sheets in read-only mode but loads the workbook's shared string
# table whole, and that table costs about four times its XML size in memory (measured:
# 145 MB of XML, 573 MB resident). A text-heavy workbook of 170 MB would take the worker
# down before the first row is read.
#
# So the rows are read with a stand-in table that hands out a marker per string index and
# remembers which indexes were asked for; afterwards the real table is streamed once and
# only those entries are kept. Memory follows the text budget, not the workbook.

_SML_NS = "{http://schemas.openxmlformats.org/spreadsheetml/2006/main}"
_REF_RE = re.compile("\x00([0-9]+)\x00")
# What one string cell is assumed to cost against the budget before it is resolved.
_REF_ESTIMATE = 16


class _StringRefs:
    """Stands in for openpyxl's shared string table while the rows are read."""

    def __init__(self):
        self.wanted = set()

    def __getitem__(self, index):
        self.wanted.add(index)
        return f"\x00{index}\x00"

    def __len__(self):
        return 0


def _open_workbook_lean(fh, data_only):
    """A read-only workbook whose string cells come back as markers (see above).
    Returns ``(workbook, refs, strings_part_name_or_None)``."""
    from openpyxl.reader.excel import ExcelReader  # type: ignore
    from openpyxl.xml.constants import SHARED_STRINGS  # type: ignore

    refs = _StringRefs()
    holder = {"part": None}

    class _Reader(ExcelReader):
        def read_strings(self):
            ct = self.package.find(SHARED_STRINGS)
            if ct is not None:
                holder["part"] = ct.PartName[1:]
            self.shared_strings = refs

    reader = _Reader(fh, read_only=True, data_only=data_only, keep_links=False)
    reader.read()
    return reader.wb, refs, holder["part"]


def _resolve_strings(path, part, wanted, char_limit, info=None):
    """The shared strings at the ``wanted`` indexes, streamed from the workbook. Stops at
    the highest wanted index, or once ``char_limit`` characters are collected (a table of
    huge cells must not undo the budget)."""
    out = {}
    if not wanted or not part:
        return out
    last = max(wanted)
    total = 0
    index = -1
    si_tag, t_tag, r_tag = f"{_SML_NS}si", f"{_SML_NS}t", f"{_SML_NS}r"
    with zipfile.ZipFile(path) as z:
        with z.open(part) as fh:
            for _event, elem in ET.iterparse(fh, events=("end",)):
                if elem.tag != si_tag:
                    continue
                index += 1
                if index in wanted:
                    # Plain text sits in <t>, formatted text in <r><t> runs. Phonetic
                    # guides (<rPh>) are reading aids, not content - as in openpyxl.
                    pieces = []
                    for child in elem:
                        if child.tag == t_tag:
                            pieces.append(child.text or "")
                        elif child.tag == r_tag:
                            t = child.find(t_tag)
                            if t is not None:
                                pieces.append(t.text or "")
                    text = "".join(pieces)
                    out[index] = text
                    total += len(text)
                elem.clear()
                if index >= last or total > char_limit:
                    break
                if index % 5000 == 0 and _out_of_time(info):
                    break
    return out


def _xlsx_parts(path, data_only, budget, info):
    """file_handler._xlsx_sheet_parts_raw, from a file, stopping at the budget and without
    loading the string table."""
    sheets = []  # (name, [[cell, ...], ...]) with string cells still as markers
    total = 0
    # A file OBJECT, not the path: openpyxl rejects a path without a known extension. It is
    # wrapped so the clock also ends a read that never yields a row (a sheet of nothing but
    # empty rows never touches the text budget).
    with open(path, "rb") as raw:
        try:
            wb, refs, strings_part = _open_workbook_lean(_TimedFile(raw, info), data_only)
        except _ReadTimeUp:
            return []
        try:
            for sheet_name in wb.sheetnames:
                rows = []
                try:
                    for row in wb[sheet_name].iter_rows(values_only=True):
                        cells = [str(c) for c in row if c is not None]
                        if not cells:
                            continue
                        rows.append(cells)
                        for c in cells:
                            total += _REF_ESTIMATE if c.startswith("\x00") else len(c) + 3
                        if total > budget:
                            break
                except _ReadTimeUp:
                    pass  # keep the rows read so far; info["time_cap"] is set
                if rows:
                    sheets.append((sheet_name, rows))
                if total > budget:
                    info["cut"] = True
                    break
                if info.get("time_cap"):
                    break
        finally:
            wb.close()

    # The rows collected so far still need their strings, also when the clock ended the row
    # pass: the table gets its own allowance.
    strings_info = {"deadline": time.monotonic() + _read_seconds()}
    strings = _resolve_strings(path, strings_part, refs.wanted, budget * 8, strings_info)
    if strings_info.get("time_cap"):
        info["time_cap"] = True

    def resolved(cell):
        return _REF_RE.sub(lambda m: strings.get(int(m.group(1)), ""), cell).strip()

    parts = []
    for sheet_name, rows in sheets:
        lines = []
        for cells in rows:
            cells = [c for c in (resolved(c) for c in cells) if c]
            if cells:
                lines.append(" | ".join(cells))
        if lines:
            parts.append(f"Sheet: {sheet_name}\n" + "\n".join(lines))
    return parts


def _read_xlsx(path, budget, info, extract_bytes):
    try:
        import openpyxl  # type: ignore  # noqa: F401
    except ImportError:
        raise ValueError("openpyxl is not installed")

    try:
        parts = _xlsx_parts(path, True, budget, info)
        if not parts and not info.get("time_cap"):
            formula_parts = _xlsx_parts(path, False, budget, info)
            if formula_parts:
                parts = [
                    "Note: this workbook stores formulas without cached results; the formulas are "
                    "listed instead of computed values."
                ] + formula_parts
    except ValueError as exc:
        # Filter criteria openpyxl rejects while loading: the regular reader rewrites the
        # workbook without its autofilters, which needs the whole file in memory.
        if "wildcard" not in str(exc):
            raise
        info["cut"] = False
        if os.path.getsize(path) > _inmemory_max_bytes():
            raise ValueError(
                "This workbook carries filter criteria the reader rejects, and it is too large to "
                "repair in memory. Remove the autofilters in Excel and upload it again."
            )
        _refuse_inflated(path)
        with open(path, "rb") as fh:
            return extract_bytes(fh.read())
    if not parts:
        if info.get("time_cap"):
            raise ValueError(
                f"Reading this workbook took longer than {_read_seconds() // 60} minutes and "
                "produced no text (KEX_LARGE_FILE_READ_SECONDS). It may consist of empty rows."
            )
        raise ValueError("Excel file contained no data")
    return "\n\n".join(parts)


# ── Word / PowerPoint above the in-memory limit ───────────────────────────────


def _part_paragraphs(z, name, para_tag, text_tag, budget, info=None):
    """Text of the paragraphs in one XML part, streamed, until more than ``budget``
    characters are collected. Paragraphs under an ``mc:Fallback`` are skipped: they repeat
    the ``mc:Choice`` beside them (the legacy copy of a text box)."""
    try:
        item = z.getinfo(name)
    except KeyError:
        return []
    if item.file_size > _XML_PART_MAX:
        raise ValueError(f"'{name}' is too large to read ({item.file_size // MB} MB)")
    out = []
    total = 0
    fallback_depth = 0
    events = 0
    with z.open(item) as fh:
        for event, elem in ET.iterparse(fh, events=("start", "end")):
            events += 1
            if events % 20000 == 0 and _out_of_time(info):
                break
            if event == "start":
                if elem.tag == _MC_FALLBACK:
                    fallback_depth += 1
                continue
            if elem.tag == _MC_FALLBACK:
                fallback_depth -= 1
                elem.clear()
            elif elem.tag == para_tag:
                if not fallback_depth:
                    text = "".join(t.text or "" for t in elem.iter(text_tag)).strip()
                    if text:
                        out.append(text)
                        total += len(text)
                # Cleared either way: a nested paragraph (text box) is emitted once, by
                # itself, and memory stays flat on a body of any length.
                elem.clear()
                if total > budget:
                    break
    return out


def _pptx_slide_parts(z):
    """Slide part names in presentation order, falling back to their file numbers."""
    numbered = sorted(
        (int(m.group(1)), n) for n in z.namelist() for m in [_SLIDE_RE.match(n)] if m
    )
    by_number = [n for _, n in numbered]
    try:
        rels = {}
        with z.open("ppt/_rels/presentation.xml.rels") as fh:
            for rel in ET.parse(fh).getroot().iter(_PKG_REL):
                target = (rel.get("Target") or "").lstrip("/")
                rels[rel.get("Id")] = target if target.startswith("ppt/") else "ppt/" + target
        ordered = []
        with z.open("ppt/presentation.xml") as fh:
            for sld in ET.parse(fh).getroot().iter(f"{_P_NS}sldId"):
                name = rels.get(sld.get(f"{_R_NS}id"))
                if name and name in by_number and name not in ordered:
                    ordered.append(name)
        return ordered or by_number
    except Exception:  # noqa: BLE001 - any oddity in the package: file order is good enough
        return by_number


def _read_pptx(path, budget, info):
    texts = []
    total = 0
    with zipfile.ZipFile(path) as z:
        slides = _pptx_slide_parts(z)
        for pos, name in enumerate(slides, 1):
            lines = _part_paragraphs(z, name, f"{_A_NS}p", f"{_A_NS}t", budget, info)
            if lines:
                block = f"Slide {pos}:\n" + "\n".join(lines)
                texts.append(block)
                total += len(block)
            if total > budget:
                if pos < len(slides):
                    info["cut"] = True
                break
            if info.get("time_cap"):
                break
    if not texts:
        raise ValueError("PPTX contained no extractable text")
    return "\n\n".join(texts)


def _read_docx(path, budget, info):
    with zipfile.ZipFile(path) as z:
        parts = _part_paragraphs(z, "word/document.xml", f"{_W_NS}p", f"{_W_NS}t", budget, info)
    if not parts:
        raise ValueError("DOCX contained no extractable text")
    return "\n\n".join(parts)


# ── text-like formats ─────────────────────────────────────────────────────────


def _trim_to_boundary(data):
    """A byte prefix that ends on a line break, or at least not inside a UTF-8 character."""
    nl = data.rfind(b"\n", max(0, len(data) - 64 * 1024))
    if nl > 0:
        return data[: nl + 1]
    end = len(data)
    # Drop a trailing run of continuation bytes together with their lead byte.
    while end > 0 and end > len(data) - 4 and (data[end - 1] & 0xC0) == 0x80:
        end -= 1
    if end > 0 and data[end - 1] >= 0xC0:
        end -= 1
    return data[:end]


def _read_text_like(path, ext, budget, info, extract_bytes):
    limit = budget * 4  # a character is at most four bytes of UTF-8
    with open(path, "rb") as fh:
        data = fh.read(limit + 1)
    if len(data) <= limit:
        # The whole file is within reach: the regular parser gives the better text.
        return extract_bytes(data)

    info["cut"] = True
    data = _trim_to_boundary(data[:limit])
    if ext == ".csv":
        return file_handler._extract_csv(data)
    text = file_handler._extract_plaintext(data)
    if ext in (".xml", ".html", ".htm"):
        # A cut-off document does not parse; dropping the tags keeps the words.
        text = re.sub(r"<[^>]*>", " ", text)
        text = re.sub(r"[ \t]{2,}", " ", text)
    return text
