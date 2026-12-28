//! Tables: CSV files, and the sheets of a workbook.

use leptos::prelude::*;
use protocol::Sheet;

use crate::markdown::escape;

const MAX_ROWS: usize = 2000;
const MAX_COLUMNS: usize = 100;
/// Each is an element on the page.
const MAX_CELLS: usize = 40_000;

/// The sign between the cells: the one that the first line has most of.
fn separator(text: &str) -> char {
    let mut counts = [(',', 0), (';', 0), ('\t', 0), ('|', 0)];
    let mut is_quoted = false;
    for c in text.chars() {
        match c {
            '"' => is_quoted = !is_quoted,
            '\n' if !is_quoted => break,
            c if !is_quoted => {
                for (sign, count) in &mut counts {
                    *count += usize::from(*sign == c);
                }
            }
            _ => {}
        }
    }
    let mut best = counts[0];
    for next in counts {
        if next.1 > best.1 {
            best = next;
        }
    }
    best.0
}

/// The rows of a CSV file, and whether there are more.
fn parse(text: &str) -> (Vec<Vec<String>>, bool) {
    let sign = separator(text);
    let mut rows = Vec::new();
    let (mut row, mut cell) = (Vec::new(), String::new());
    let mut is_quoted = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if is_quoted && chars.peek() == Some(&'"') => {
                chars.next();
                cell.push('"');
            }
            '"' if is_quoted => is_quoted = false,
            // Elsewhere in a cell it is a quote like any other.
            '"' if cell.is_empty() => is_quoted = true,
            c if is_quoted => cell.push(c),
            c if c == sign => row.push(std::mem::take(&mut cell)),
            '\r' if chars.peek() == Some(&'\n') => {}
            '\n' | '\r' => {
                row.push(std::mem::take(&mut cell));
                rows.push(std::mem::take(&mut row));
                if rows.len() == MAX_ROWS {
                    return (rows, chars.peek().is_some());
                }
            }
            c => cell.push(c),
        }
    }
    if !row.is_empty() || !cell.is_empty() {
        row.push(cell);
        rows.push(row);
    }
    (rows, false)
}

/// A, B, … Z, AA, …
fn letters(mut column: usize) -> String {
    let mut out = String::new();
    loop {
        out.insert(0, char::from(b'A' + (column % 26) as u8));
        if column < 26 {
            return out;
        }
        column = column / 26 - 1;
    }
}

fn is_number(text: &str) -> bool {
    let text = text.trim().trim_end_matches('%');
    text.ends_with(|c: char| c.is_ascii_digit())
        && text
            .replace(',', "")
            .parse::<f64>()
            .is_ok_and(f64::is_finite)
}

/// The table, and whether all of it is in there. `named` if the first row says what the
/// columns are; otherwise they get letters.
fn html(rows: &[Vec<String>], named: bool) -> (String, bool) {
    let widest = rows.iter().map(Vec::len).max().unwrap_or(0);
    let columns = widest.min(MAX_COLUMNS);
    let fitting = (MAX_CELLS / columns.max(1)).min(rows.len());
    let mut out = String::from("<table><thead><tr><th></th>");
    let (head, body) = match rows.split_first() {
        Some((head, body)) if named => (head.clone(), body),
        _ => ((0..columns).map(letters).collect(), rows),
    };
    for column in 0..columns {
        let name = head.get(column).map_or("", String::as_str);
        out += &format!(r#"<th scope="col">{}</th>"#, escape(name));
    }
    out += "</tr></thead><tbody>";
    for (at, row) in body.iter().take(fitting).enumerate() {
        out += &format!(r#"<tr><th scope="row">{}</th>"#, at + 1);
        for column in 0..columns {
            let cell = row.get(column).map_or("", String::as_str);
            let class = if is_number(cell) {
                r#" class="is-number""#
            } else {
                ""
            };
            out += &format!("<td{class}>{}</td>", escape(cell));
        }
        out += "</tr>";
    }
    out += "</tbody></table>";
    (out, columns == widest && fitting >= body.len())
}

fn table(rows: &[Vec<String>], named: bool, cut: bool) -> impl IntoView + use<> {
    let (html, is_whole) = html(rows, named);
    let is_empty = rows.iter().all(|row| row.iter().all(String::is_empty));
    view! {
        {(cut || !is_whole).then(|| view! { <p class="file-cut">"This is only the beginning. Download the file to see all of it."</p> })}
        {if is_empty {
            view! { <p class="files-note">"There is nothing in it."</p> }.into_any()
        } else {
            view! { <div class="file-table" tabindex="0" role="region" aria-label="Table" inner_html=html></div> }.into_any()
        }}
    }
}

#[component]
pub fn Csv(text: String, cut: bool) -> impl IntoView {
    let (rows, more) = parse(&text);
    table(&rows, true, cut || more)
}

#[component]
pub fn Workbook(sheets: Vec<Sheet>) -> impl IntoView {
    let shown = RwSignal::new(0);
    let names: Vec<_> = sheets.iter().map(|sheet| sheet.name.clone()).collect();
    let sheets = StoredValue::new(sheets);
    view! {
        {(names.len() > 1).then(|| view! {
            <div class="file-sheets" role="group" aria-label="Sheets">
                {names.into_iter().enumerate().map(|(at, name)| view! {
                    <button type="button" aria-pressed=move || (shown.get() == at).to_string() on:click=move |_| shown.set(at)>{name}</button>
                }).collect_view()}
            </div>
        })}
        {move || sheets.with_value(|sheets| sheets.get(shown.get()).map(|sheet| table(&sheet.rows, false, sheet.cut)))}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_csv() {
        let rows = |text| parse(text).0;
        assert_eq!(
            rows("a,b\r\n\"x, \"\"y\"\"\nz\",2\n"),
            [["a", "b"], ["x, \"y\"\nz", "2"]]
        );
        assert_eq!(rows("a;b,c;d\n1;2;3"), [["a", "b,c", "d"], ["1", "2", "3"]]);
        assert_eq!(rows("a\tb"), [["a", "b"]]);
        assert_eq!(rows("5\" nail,1"), [["5\" nail", "1"]]);
        assert_eq!(rows("a,"), [["a", ""]]);
        assert!(rows("").is_empty());
        let (many, more) = parse(&"1\n".repeat(MAX_ROWS + 1));
        assert!(many.len() == MAX_ROWS && more);
    }

    #[test]
    fn cells_are_text() {
        let rows = [
            vec!["<b>".to_owned(), "n".into()],
            vec!["<script>".into(), "1,200.5".into()],
        ];
        let (html, is_whole) = html(&rows, true);
        assert!(is_whole && !html.contains("<b>") && !html.contains("<script>"));
        assert!(html.contains(r#"<td class="is-number">1,200.5</td>"#));
        assert!(!is_number("nan") && !is_number("") && !is_number("v1") && is_number("-3%"));
        assert_eq!(
            [0, 25, 26, 701, 702].map(letters),
            ["A", "Z", "AA", "ZZ", "AAA"]
        );
    }
}
