//! The beginning of the sheets of a workbook, as text.
//!
//! A small file can claim a sheet with billions of cells, or unpack to gigabytes. So cells are
//! read one after the other, only as many as are shown, and never into a grid of the size that
//! the file states. What has to be unpacked before is limited in size, and all of it in time.

use std::{
    borrow::Cow,
    fs::File,
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom},
    mem,
    path::Path,
    time::{Duration, Instant},
};

use calamine::{DataRef, ExcelDateTime, Reader, Xlsx};
use protocol::{FileContent, Sheet};

const MAX_FILE: u64 = 20 << 20;
const MAX_UNPACKED: u64 = 100 << 20;
/// What the styles and the list of sheets may take in memory.
const MAX_COPIES: u64 = 128 << 20;
const MAX_TIME: Duration = Duration::from_secs(3);
const MAX_SHEETS: usize = 20;
const MAX_ROWS: u32 = 1000;
const MAX_COLUMNS: u32 = 60;
const MAX_CELL: usize = 500;
/// Over all sheets, in bytes. Empty cells count a little too.
const MAX_TEXT: usize = 4 << 20;

pub fn is_workbook(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("xlsx") || e.eq_ignore_ascii_case("xlsm"))
}

/// The file, until the time is up.
struct Timed<'a> {
    file: &'a File,
    end: Instant,
}

impl Read for Timed<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if Instant::now() >= self.end {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.file.read(buffer)
    }
}

impl Seek for Timed<'_> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.file.seek(to)
    }
}

type Book<'a> = Xlsx<BufReader<Timed<'a>>>;

/// `None` if it is too large, takes too long to open, is protected by a password, or no
/// workbook.
pub fn read(file: &File, len: u64) -> Option<FileContent> {
    read_until(file, len, Instant::now() + MAX_TIME)
}

fn read_until(mut file: &File, len: u64, end: Instant) -> Option<FileContent> {
    if len > MAX_FILE || !is_modest(BufReader::new(Timed { file, end })).ok()? {
        return None;
    }
    file.seek(SeekFrom::Start(0)).ok()?;
    let mut book = Book::new(BufReader::new(Timed { file, end })).ok()?;
    let mut left = MAX_TEXT;
    let mut sheets = Vec::new();
    for name in book.sheet_names().into_iter().take(MAX_SHEETS) {
        // A sheet may also be a chart.
        if let Some(sheet) = sheet(&mut book, name, &mut left, end) {
            sheets.push(sheet);
        }
    }
    (!sheets.is_empty()).then_some(FileContent::Sheets { sheets })
}

/// Whether the parts are small enough, also once calamine has copied the name of a font into
/// each style that uses it, and the path of a sheet into each entry for it. A few kilobytes
/// can hold a long name and a great many styles.
fn is_modest(file: BufReader<Timed>) -> zip::result::ZipResult<bool> {
    let mut parts = zip::ZipArchive::new(file)?;
    let mut unpacked = 0u64;
    for index in 0..parts.len() {
        unpacked = unpacked.saturating_add(parts.by_index_raw(index)?.size());
    }
    if unpacked > MAX_UNPACKED {
        return Ok(false);
    }
    let (mut counts, mut longest_path) = (Vec::new(), 0);
    for index in 0..parts.len() {
        // Calamine cannot open it either.
        let Ok(part) = parts.by_index(index) else {
            continue;
        };
        // Paths are in parts of their own.
        let is_paths = part.name_raw().to_ascii_lowercase().ends_with(b".rels");
        let (copies, longest) = copies(BufReader::with_capacity(64 << 10, part))?;
        if is_paths {
            longest_path = longest_path.max(longest);
        }
        counts.push((copies, longest));
    }
    // Every style also takes some hundred bytes of its own.
    Ok(counts.into_iter().all(|(copies, longest)| {
        copies.saturating_mul(512 + longest.max(longest_path)) <= MAX_COPIES
    }))
}

/// How many styles and sheets a part lists, and the length of its longest attribute. Both may
/// be too high, but never too low, whatever the XML looks like. So nothing here depends on
/// where a tag ends: an attribute begins at a quote after `=` and ends at the next such quote.
fn copies(mut part: impl BufRead) -> io::Result<(u64, u64)> {
    let (mut copies, mut longest) = (0, 0);
    let (mut last, mut at) = (0u64, 0u64);
    let mut after_equals = false;
    // Where an attribute in double and one in single quotes may have begun.
    let mut begun = [None, None];
    loop {
        let bytes = part.fill_buf()?;
        if bytes.is_empty() {
            // Calamine also takes one that is never closed.
            let open = begun.into_iter().flatten().map(|before| at - before);
            return Ok((copies, open.fold(longest, u64::max)));
        }
        for &byte in bytes {
            // The names may have a prefix, but `<sheetData` is something else.
            if !byte.is_ascii_alphanumeric() {
                let last = last.to_be_bytes();
                let is_style = matches!(&last[5..], b"<xf" | b":xf");
                if is_style || matches!(&last[2..], b"<sheet" | b":sheet") {
                    copies += 1;
                }
            }
            last = last << 8 | u64::from(byte);
            if let b'"' | b'\'' = byte {
                let begun = &mut begun[usize::from(byte == b'\'')];
                let before = mem::replace(begun, after_equals.then_some(at));
                longest = longest.max(before.map_or(0, |before| at - before));
            }
            after_equals = byte == b'=' || after_equals && byte.is_ascii_whitespace();
            at += 1;
        }
        let len = bytes.len();
        part.consume(len);
    }
}

fn sheet(book: &mut Book, name: String, left: &mut usize, end: Instant) -> Option<Sheet> {
    let mut cells = book.worksheet_cells_reader(&name).ok()?;
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut cut = false;
    loop {
        let cell = match cells.next_cell() {
            Ok(Some(cell)) => cell,
            Ok(None) => break,
            Err(_) => {
                cut = true;
                break;
            }
        };
        if *left == 0 || Instant::now() >= end {
            cut = true;
            break;
        }
        let (row, column) = cell.get_position();
        let text = text(cell.get_value());
        *left = left.saturating_sub(8 + text.len());
        if text.is_empty() {
            continue;
        }
        if row >= MAX_ROWS {
            cut = true;
            break;
        }
        if column >= MAX_COLUMNS {
            cut = true;
            continue;
        }
        let (row, column) = (row as usize, column as usize);
        if rows.len() <= row {
            rows.resize(row + 1, Vec::new());
        }
        let row = &mut rows[row];
        if row.len() <= column {
            row.resize(column + 1, String::new());
        }
        row[column] = text;
    }
    Some(Sheet { name, rows, cut })
}

fn text(value: &DataRef) -> String {
    // Any number of cells may share one huge text, so it is cut before it is copied.
    let text: Cow<str> = match value {
        DataRef::Empty => return String::new(),
        DataRef::Int(number) => number.to_string().into(),
        DataRef::Float(number) => plain(*number).into(),
        DataRef::String(text) | DataRef::DateTimeIso(text) | DataRef::DurationIso(text) => {
            text.into()
        }
        DataRef::SharedString(text) => (*text).into(),
        DataRef::Bool(true) => "TRUE".into(),
        DataRef::Bool(false) => "FALSE".into(),
        DataRef::DateTime(at) => moment(at).into(),
        DataRef::Error(error) => error.to_string().into(),
    };
    match text.char_indices().nth(MAX_CELL) {
        Some((end, _)) => format!("{}\u{2026}", &text[..end]),
        None => text.into_owned(),
    }
}

/// With the 15 digits that Excel keeps, so 0.1 + 0.2 is 0.3.
fn plain(number: f64) -> String {
    let rounded: f64 = format!("{number:.14e}").parse().unwrap_or(number);
    if rounded != 0.0 && !(1e-6..1e16).contains(&rounded.abs()) {
        format!("{rounded:e}")
    } else {
        rounded.to_string()
    }
}

fn moment(at: &ExcelDateTime) -> String {
    let value = at.as_f64();
    if at.is_duration() {
        let seconds = (value.abs() * 86_400.0).round() as u64;
        let sign = if value < 0.0 { "-" } else { "" };
        let (h, m, s) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
        return format!("{sign}{h}:{m:02}:{s:02}");
    }
    let (year, month, day, h, m, s, _) = at.to_ymd_hms_milli();
    let clock = match s {
        0 => format!("{h:02}:{m:02}"),
        _ => format!("{h:02}:{m:02}:{s:02}"),
    };
    // Below one there is only a time.
    if (0.0..1.0).contains(&value) {
        return clock;
    }
    let date = format!("{year}-{month:02}-{day:02}");
    if (h, m, s) == (0, 0, 0) {
        date
    } else {
        format!("{date} {clock}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn pack(parts: &[(&str, &[u8])]) -> File {
        let mut zip = zip::ZipWriter::new(tempfile::tempfile().unwrap());
        for (name, content) in parts {
            let options = zip::write::SimpleFileOptions::default();
            zip.start_file(*name, options).unwrap();
            zip.write_all(content).unwrap();
        }
        zip.finish().unwrap()
    }

    const TYPES: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";

    /// A workbook of one sheet with `rows`, and more parts.
    fn book(rows: &str, more: &[(&str, &[u8])]) -> File {
        let package = format!(
            r#"<Relationships><Relationship Id="r" Type="{TYPES}/officeDocument" Target="xl/workbook.xml"/></Relationships>"#
        );
        let sheets = format!(
            r#"<Relationships><Relationship Id="s" Type="{TYPES}/worksheet" Target="worksheets/a.xml"/></Relationships>"#
        );
        let workbook =
            r#"<workbook><sheets><sheet name="A" sheetId="1" r:id="s"/></sheets></workbook>"#;
        let sheet = format!("<worksheet><sheetData>{rows}</sheetData></worksheet>");
        let mut parts = vec![
            ("_rels/.rels", package.as_bytes()),
            ("xl/_rels/workbook.xml.rels", sheets.as_bytes()),
            ("xl/workbook.xml", workbook.as_bytes()),
            ("xl/worksheets/a.xml", sheet.as_bytes()),
        ];
        parts.extend(more);
        pack(&parts)
    }

    fn show(file: &File) -> Option<Sheet> {
        match read(file, file.metadata().unwrap().len())? {
            FileContent::Sheets { mut sheets } => sheets.pop(),
            _ => None,
        }
    }

    #[test]
    fn numbers_look_as_in_excel() {
        for (number, text) in [
            (0.1 + 0.2, "0.3"),
            (4.0, "4"),
            (-12.5, "-12.5"),
            (0.0, "0"),
            (1234567.891, "1234567.891"),
            (1e20, "1e20"),
        ] {
            assert_eq!(plain(number), text);
        }
    }

    /// Six times as many cells as are shown, each with the same huge text.
    #[test]
    fn a_huge_text_in_many_cells() {
        let huge = "\u{e9}".repeat(1 << 20);
        let row = format!("<row>{}</row>", r#"<c t="s"><v>0</v></c>"#.repeat(360));
        let strings = format!("<sst><si><t>{huge}</t></si></sst>");
        let began = Instant::now();
        let sheet = show(&book(
            &row.repeat(50),
            &[("xl/sharedStrings.xml", strings.as_bytes())],
        ));
        let sheet = sheet.unwrap();
        assert!(began.elapsed() < MAX_TIME && sheet.cut);
        let shown = format!("{}\u{2026}", "\u{e9}".repeat(MAX_CELL));
        assert!(sheet.rows.iter().flatten().all(|text| *text == shown));

        let inline = format!(r#"<row><c t="inlineStr"><is><t>{huge}</t></is></c></row>"#);
        let sheet = show(&book(&inline, &[])).unwrap();
        assert_eq!(sheet.rows, [[shown]]);
    }

    #[test]
    fn stops_when_the_time_is_up() {
        let file = book("<row><c><v>1</v></c></row>", &[]);
        let len = file.metadata().unwrap().len();
        assert!(read_until(&file, len, Instant::now()).is_none());

        let later = Instant::now() + MAX_TIME;
        let mut book = Book::new(BufReader::new(Timed {
            file: &file,
            end: later,
        }))
        .unwrap();
        let sheet = |book: &mut Book, end| sheet(book, "A".into(), &mut MAX_TEXT.clone(), end);
        let read = sheet(&mut book, later).unwrap();
        assert_eq!((read.rows, read.cut), (vec![vec!["1".to_owned()]], false));
        let read = sheet(&mut book, Instant::now()).unwrap();
        assert!(read.rows.is_empty() && read.cut);
    }

    /// Calamine would copy the name 20,000 times, which takes 4 GB.
    #[test]
    fn a_long_name_in_many_styles() {
        let styles = |name: usize| {
            let name = "x".repeat(name);
            let uses = r#"<xf fontId="0"/>"#.repeat(20_000);
            let xml = format!(
                r#"<styleSheet><fonts><font><name val="{name}"/></font></fonts>
                <cellXfs>{uses}</cellXfs></styleSheet>"#
            );
            show(&book(
                "<row><c><v>1</v></c></row>",
                &[("xl/styles.xml", xml.as_bytes())],
            ))
        };
        assert_eq!(styles(30).unwrap().rows, [["1"]]);
        assert!(styles(200_000).is_none());
    }

    /// A lone apostrophe in a name before the styles and one after them.
    #[test]
    fn many_styles_between_apostrophes() {
        let uses = r#"<xf fontId="0"/>"#.repeat(3000);
        let xml = format!(
            r#"<styleSheet><fonts><font><name val="Ann's"/></font></fonts>
            <cellXfs>{uses}</cellXfs><cellStyles><cellStyle name="Bob's"/></cellStyles></styleSheet>"#
        );
        let parts = [("xl/styles.xml", xml.as_bytes())];
        let sheet = show(&book("<row><c><v>1</v></c></row>", &parts));
        assert_eq!(sheet.unwrap().rows, [["1"]]);
    }

    /// Two formulas that name a sheet, far apart.
    #[test]
    fn a_sheet_between_apostrophes() {
        let quoted = "<row><c><f>'My sheet'!A1</f><v>1</v></c></row>";
        let gap = "<sheetView/>".repeat(5000);
        let sheet = show(&book(&format!("{quoted}{gap}{quoted}"), &[])).unwrap();
        assert_eq!(sheet.rows[0], ["1"]);
    }

    #[test]
    fn counts_what_is_copied() {
        for (part, counted) in [
            ("", (0, 0)),
            (r#"<xf a="12"/><x:xf b='"1"' /></xf>"#, (2, 4)),
            (r#"<sheets><sheet name="A'b'"/><s:sheet/>"#, (2, 5)),
            ("<sheetData/><sheetView a = \n'1>\"<2'/><xfer/>", (0, 6)),
            // Text between quotes is no attribute.
            (
                "<f>'My sheet'!A1</f><c a=\"1\"/><f>'My sheet'!A1</f>",
                (0, 2),
            ),
            ("<!-- \" ' --><a b=\"1=\" c=\"2\"/>", (0, 4)),
            ("<xf a'b=\"123'>", (1, 6)),
        ] {
            let whole = copies(part.as_bytes()).unwrap();
            assert_eq!(whole, counted, "{part}");
            // Nothing is missed where one read ends and the next begins.
            let pieces = BufReader::with_capacity(1, part.as_bytes());
            assert_eq!(copies(pieces).unwrap(), counted, "{part}");
        }
    }
}
