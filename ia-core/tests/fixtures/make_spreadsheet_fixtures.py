"""Write the .xls and .ods test fixtures of the bulk-upload guide's sheet.

Run from this folder with the Python standard library only:

    python3 make_spreadsheet_fixtures.py

It writes bulk-upload-example.xls (a BIFF8 workbook in an OLE2 compound
file, as Excel 97-2003 saves it) and bulk-upload-example.ods (OpenDocument).
Each holds the sheet of bulk-upload-example.csv as its first sheet, with
`1920` as a number cell and `1985-05-01` as a date cell, and a second
sheet that a reader must ignore.
"""

import struct
import zipfile

HEADER = ["identifier", "file", "REMOTE_NAME", "mediatype", "collection",
          "title", "creator", "date"]
# A cell is a string, an int (number cell), ("date", serial, iso), or None.
ROWS = [
    ["acme-letters-1920", "my-scans/letter-1.pdf", None, "texts", "opensource",
     "Letters 1920", "Acme Society", 1920],
    ["acme-letters-1920", "my-scans/letter-2.pdf", None, None, None, None, None, None],
    ["acme-photo-box1", "my-scans/box1/photo.jpg", "box1-photo.jpg", "image", "opensource",
     "Box 1 photo", None, ("date", 31168, "1985-05-01")],
]
SECOND_SHEET = [["identifier", "title"], ["not-read", "Second sheet"]]


# ── .xls ────────────────────────────────────────────────────────────────────

def record(typ, data):
    return struct.pack("<HH", typ, len(data)) + data


def bof(dt):
    # BIFF8, dt 0x0005 = workbook globals, 0x0010 = worksheet.
    return record(0x0809, struct.pack("<HHHHII", 0x0600, dt, 0x0DBB, 0x07CC, 0, 0x0006))


def xf(ifmt, cell):
    # XF: font 0, number format ifmt; a cell XF has parent style XF 0.
    type_prot = 0x0001 if cell else 0xFFF5
    return record(0x00E0, struct.pack("<HHHBBBBIIH", 0, ifmt, type_prot, 0x20, 0, 0, 0, 0, 0, 0x20C0))


def sheet_stream(rows, sst):
    out = bof(0x0010)
    ncols = max(len(r) for r in rows)
    out += record(0x0200, struct.pack("<IIHHH", 0, len(rows), 0, ncols, 0))
    for r, row in enumerate(rows):
        for c, cell in enumerate(row):
            if cell is None:
                continue
            if isinstance(cell, str):
                if cell not in sst:
                    sst.append(cell)
                out += record(0x00FD, struct.pack("<HHHI", r, c, 0, sst.index(cell)))
            elif isinstance(cell, tuple):
                # XF 1 has built-in format 14, a date.
                out += record(0x0203, struct.pack("<HHHd", r, c, 1, float(cell[1])))
            else:
                out += record(0x0203, struct.pack("<HHHd", r, c, 0, float(cell)))
    return out + record(0x000A, b"")


def workbook_stream():
    sst = []
    sheets = [sheet_stream([HEADER] + ROWS, sst), sheet_stream(SECOND_SHEET, sst)]
    names = ["Sheet1", "Sheet2"]

    def sst_record():
        data = struct.pack("<II", len(sst), len(sst))
        for s in sst:
            data += struct.pack("<HB", len(s), 0) + s.encode("latin-1")
        return record(0x00FC, data)

    def globals_stream(positions):
        out = bof(0x0005)
        out += record(0x0042, struct.pack("<H", 1200))  # CodePage: UTF-16
        out += record(0x0022, struct.pack("<H", 0))  # DateMode: 1900
        font_name = "Arial"
        out += record(0x0031, struct.pack("<HHHHHBBBB", 200, 0, 0x7FFF, 400, 0, 0, 0, 0, 0)
                      + struct.pack("<BB", len(font_name), 0) + font_name.encode("latin-1"))
        out += xf(0, cell=False) + xf(14, cell=True)
        for pos, name in zip(positions, names):
            out += record(0x0085, struct.pack("<IBB", pos, 0, 0)
                          + struct.pack("<BB", len(name), 0) + name.encode("latin-1"))
        out += sst_record()
        return out + record(0x000A, b"")

    # BoundSheet8 holds each sheet's offset, which depends on the length of
    # the globals; that length does not depend on the offsets' values.
    head = len(globals_stream([0, 0]))
    positions, at = [], head
    for s in sheets:
        positions.append(at)
        at += len(s)
    stream = globals_stream(positions) + b"".join(sheets)
    # Under 4096 bytes a stream goes in the mini stream; pad past it.
    return stream + b"\0" * max(0, 4096 - len(stream))


def compound_file(stream):
    sector = 512
    stream += b"\0" * (-len(stream) % sector)
    n_stream = len(stream) // sector
    dir_sector = n_stream
    fat_sector = n_stream + 1
    end, free, fatsect, nostream = 0xFFFFFFFE, 0xFFFFFFFF, 0xFFFFFFFD, 0xFFFFFFFF

    fat = [i + 1 for i in range(n_stream - 1)] + [end, end, fatsect]
    fat += [free] * (sector // 4 - len(fat))

    def entry(name, typ, child, start, size):
        raw = name.encode("utf-16-le")
        return (raw + b"\0" * (64 - len(raw))
                + struct.pack("<HBB", len(raw) + 2 if name else 0, typ, 1)
                + struct.pack("<III", nostream, nostream, child)
                + b"\0" * 16 + struct.pack("<I", 0) + b"\0" * 16
                + struct.pack("<IQ", start, size))

    directory = (entry("Root Entry", 5, 1, end, 0)
                 + entry("Workbook", 2, nostream, 0, len(stream))
                 + entry("", 0, nostream, 0, 0) * 2)

    header = (bytes.fromhex("D0CF11E0A1B11AE1") + b"\0" * 16
              + struct.pack("<HHHHH", 0x003E, 0x0003, 0xFFFE, 9, 6) + b"\0" * 6
              + struct.pack("<IIIIIIIII", 0, 1, dir_sector, 0, 4096, end, 0, end, 0)
              + struct.pack("<I", fat_sector) + struct.pack("<I", free) * 108)
    assert len(header) == sector
    return header + stream + directory + struct.pack("<%dI" % len(fat), *fat)


# ── .ods ────────────────────────────────────────────────────────────────────

def ods_table(name, rows):
    out = '<table:table table:name="%s">' % name
    for row in rows:
        out += "<table:table-row>"
        for cell in row:
            if cell is None:
                out += "<table:table-cell/>"
            elif isinstance(cell, str):
                out += ('<table:table-cell office:value-type="string"><text:p>%s</text:p>'
                        "</table:table-cell>" % cell)
            elif isinstance(cell, tuple):
                out += ('<table:table-cell office:value-type="date" office:date-value="%s">'
                        "<text:p>%s</text:p></table:table-cell>" % (cell[2], cell[2]))
            else:
                out += ('<table:table-cell office:value-type="float" office:value="%d">'
                        "<text:p>%d</text:p></table:table-cell>" % (cell, cell))
        out += "</table:table-row>"
    return out + "</table:table>"


def write_ods(path):
    content = (
        '<?xml version="1.0" encoding="UTF-8"?>'
        '<office:document-content'
        ' xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"'
        ' xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0"'
        ' xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0"'
        ' office:version="1.2"><office:body><office:spreadsheet>'
        + ods_table("Sheet1", [HEADER] + ROWS) + ods_table("Sheet2", SECOND_SHEET)
        + "</office:spreadsheet></office:body></office:document-content>")
    manifest = (
        '<?xml version="1.0" encoding="UTF-8"?>'
        '<manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0"'
        ' manifest:version="1.2">'
        '<manifest:file-entry manifest:full-path="/"'
        ' manifest:media-type="application/vnd.oasis.opendocument.spreadsheet"/>'
        '<manifest:file-entry manifest:full-path="content.xml" manifest:media-type="text/xml"/>'
        "</manifest:manifest>")
    fixed = (2026, 1, 1, 0, 0, 0)  # a fixed time keeps the file byte-for-byte stable
    with zipfile.ZipFile(path, "w") as z:
        z.writestr(zipfile.ZipInfo("mimetype", fixed),
                   "application/vnd.oasis.opendocument.spreadsheet",
                   compress_type=zipfile.ZIP_STORED)
        z.writestr(zipfile.ZipInfo("content.xml", fixed), content,
                   compress_type=zipfile.ZIP_DEFLATED)
        z.writestr(zipfile.ZipInfo("META-INF/manifest.xml", fixed), manifest,
                   compress_type=zipfile.ZIP_DEFLATED)


if __name__ == "__main__":
    with open("bulk-upload-example.xls", "wb") as f:
        f.write(compound_file(workbook_stream()))
    write_ods("bulk-upload-example.ods")
