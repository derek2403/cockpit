//! One page of a conversation, read backwards from a byte cursor.

use std::{fs::File, io, path::Path};

use protocol::{HistoryBody, HistoryItem};

use super::{
    lines::{Backward, LineClass, MAX_LINE, PREFIX, classify},
    record::Record,
};

#[derive(Debug)]
pub enum HistoryError {
    BadCursor,
    Io(io::Error),
}

impl From<io::Error> for HistoryError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// Returns the last `limit` or so items of `0..end` that lie before `before`, oldest
/// first, and the cursor of the page before them. All items of a line stay together, so a
/// page can be a few items longer than asked. Blocking.
pub fn page(
    path: &Path,
    end: u64,
    before: Option<u64>,
    limit: usize,
) -> Result<(Vec<HistoryItem>, Option<u64>), HistoryError> {
    let file = File::open(path)?;
    let end = before.map_or(end, |b| b.min(end));
    let mut lines = Backward::new(&file, end)?;
    if before.is_some_and(|b| b == end && lines.position() != b) {
        return Err(HistoryError::BadCursor);
    }

    let mut groups: Vec<Vec<HistoryItem>> = Vec::new();
    let mut count = 0;
    while count < limit {
        let Some((start, end)) = lines.next_range()? else {
            break;
        };
        let items = parse_line(&lines, start, end)?;
        count += items.len();
        if !items.is_empty() {
            groups.push(items);
        }
    }
    let items = groups.into_iter().rev().flatten().collect();
    Ok((items, Some(lines.position()).filter(|&at| at > 0)))
}

fn parse_line(lines: &Backward<'_>, start: u64, end: u64) -> io::Result<Vec<HistoryItem>> {
    let prefix = lines.read(start, end.min(start + PREFIX as u64))?;
    if classify(&prefix) == LineClass::Bookkeeping {
        return Ok(Vec::new());
    }
    let len = end - start;
    if len > MAX_LINE as u64 {
        let text = format!("A message of {} MB is too large to show", len >> 20);
        return Ok(vec![HistoryItem {
            id: format!("{start}:0"),
            timestamp_ms: None,
            body: HistoryBody::Notice { text },
        }]);
    }
    let line = lines.read(start, end)?;
    Ok(serde_json::from_slice::<Record>(&line)
        .map(|r| r.into_items(start))
        .unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn pages_cover_everything_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let mut text = String::new();
        for i in 0..50 {
            text += &format!(
                "{}\n",
                json!({"type":"data-flow-records","x":"z".repeat(i * 100)})
            );
            text += &format!(
                "{}\n",
                json!({"type":"user","message":{"content":format!("u{i}")}})
            );
            text += &format!(
                "{}\n",
                json!({"type":"assistant","message":{"content":[
                    {"type":"text","text":format!("a{i}")},
                    {"type":"tool_use","id":format!("t{i}"),"name":"Bash","input":{}}]}})
            );
        }
        text += "{\"type\":\"user\",\"mess";
        std::fs::write(&path, &text).unwrap();
        let end = text.len() as u64;

        let (all, none) = page(&path, end, None, 1000).unwrap();
        assert_eq!((all.len(), none), (150, None));
        for limit in [1, 2, 7, 40] {
            let mut pages = Vec::new();
            let mut cursor = None;
            loop {
                let (items, prev) = page(&path, end, cursor, limit).unwrap();
                assert!(items.len() <= limit + 1);
                pages.push(items);
                if prev.is_none() {
                    break;
                }
                cursor = prev;
            }
            assert_eq!(pages.into_iter().rev().flatten().collect::<Vec<_>>(), all);
        }
        assert!(matches!(
            page(&path, end, Some(3), 10),
            Err(HistoryError::BadCursor)
        ));
        assert_eq!(page(&path, 0, None, 10).unwrap().0, []);
        assert_eq!(page(&path, end, Some(u64::MAX), 1000).unwrap().0, all);
    }
}
