//! The beginning of the sheets of a workbook, as text.
//!
//! A small file can claim a sheet with billions of cells, or unpack to gigabytes. So cells are
//! read one after the other, only as many as are shown, and never into a grid of the size that
//! the file states.

use std::{
    fs::File,
    io::{BufReader, Seek, SeekFrom},
    path::Path,
};

use calamine::{DataRef, ExcelDateTime, Reader, Xlsx};
use protocol::{FileContent, Sheet};

const MAX_FILE: u64 = 20 << 20;
const MAX_UNPACKED: u64 = 200 << 20;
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

/// `None` if it is too large, protected by a password, or no workbook.
pub fn read(mut file: &File, len: u64) -> Option<FileContent> {
    if len > MAX_FILE {
        return None;
    }
    let mut parts = zip::ZipArchive::new(BufReader::new(file)).ok()?;
    let mut unpacked = 0u64;
    for index in 0..parts.len() {
        unpacked = unpacked.saturating_add(parts.by_index_raw(index).ok()?.size());
    }
    if unpacked > MAX_UNPACKED {
        return None;
    }
    file.seek(SeekFrom::Start(0)).ok()?;
    let mut book = Xlsx::new(BufReader::new(file)).ok()?;
    let mut left = MAX_TEXT;
    let mut sheets = Vec::new();
    for name in book.sheet_names().into_iter().take(MAX_SHEETS) {
        // A sheet may also be a chart.
        if let Some(sheet) = sheet(&mut book, name, &mut left) {
            sheets.push(sheet);
        }
    }
    (!sheets.is_empty()).then_some(FileContent::Sheets { sheets })
}

fn sheet(book: &mut Xlsx<BufReader<&File>>, name: String, left: &mut usize) -> Option<Sheet> {
    let mut cells = book.worksheet_cells_reader(&name).ok()?;
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut cut = false;
    while let Ok(Some(cell)) = cells.next_cell() {
        if *left == 0 {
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
    let text = match value {
        DataRef::Empty => return String::new(),
        DataRef::Int(number) => number.to_string(),
        DataRef::Float(number) => plain(*number),
        DataRef::String(text) => text.clone(),
        DataRef::SharedString(text) => (*text).to_owned(),
        DataRef::Bool(true) => "TRUE".into(),
        DataRef::Bool(false) => "FALSE".into(),
        DataRef::DateTime(at) => moment(at),
        DataRef::DateTimeIso(text) | DataRef::DurationIso(text) => text.clone(),
        DataRef::Error(error) => error.to_string(),
    };
    match text.char_indices().nth(MAX_CELL) {
        Some((end, _)) => format!("{}\u{2026}", &text[..end]),
        None => text,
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
}
