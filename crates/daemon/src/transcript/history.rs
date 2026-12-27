//! One page of a conversation, read backwards from a byte cursor.

use std::{fs::File, io, path::Path};

use protocol::{HistoryBody, HistoryItem};

use super::{
    lines::{Backward, LineClass, MAX_LINE, PREFIX, classify},
    record::Record,
    task,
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

#[derive(Debug, Default)]
pub struct Page {
    pub items: Vec<HistoryItem>,
    /// Where the page before this one ends.
    pub prev_cursor: Option<u64>,
    /// The model of the last assistant message.
    pub model: Option<String>,
    /// How many tokens of context were in use at the end.
    pub used_tokens: Option<u64>,
}

/// Returns the last `limit` or so items of `0..end` that lie before `before`, oldest
/// first, and the cursor of the page before them. All items of a line stay together, so a
/// page can be a few items longer than asked; reports on tasks do not count. If another
/// process has the session open, `alive_since` is when it started. Blocking.
pub fn page(
    path: &Path,
    end: u64,
    before: Option<u64>,
    limit: usize,
    alive_since: Option<u64>,
) -> Result<Page, HistoryError> {
    read_page(path, end, before, limit, alive_since, false)
}

/// In the subagent's own file, sidechain messages belong on screen.
pub(super) fn read_page(
    path: &Path,
    end: u64,
    before: Option<u64>,
    limit: usize,
    alive_since: Option<u64>,
    child: bool,
) -> Result<Page, HistoryError> {
    let file = File::open(path)?;
    let end = before.map_or(end, |b| b.min(end));
    let mut lines = Backward::new(&file, end)?;
    if before.is_some_and(|b| b == end && lines.position() != b) {
        return Err(HistoryError::BadCursor);
    }

    let mut groups: Vec<Vec<HistoryItem>> = Vec::new();
    let mut page = Page::default();
    let mut count = 0;
    while count < limit {
        let Some((start, end)) = lines.next_range()? else {
            break;
        };
        let items = parse_line(&lines, start, end, &mut page, child)?;
        count += items
            .iter()
            .filter(|item| !matches!(item.body, HistoryBody::Task { .. }))
            .count();
        if !items.is_empty() {
            groups.push(items);
        }
    }
    page.items = groups.into_iter().rev().flatten().collect();
    task::connect(&mut page.items, alive_since);
    page.prev_cursor = Some(lines.position()).filter(|&at| at > 0);
    Ok(page)
}

fn parse_line(
    lines: &Backward<'_>,
    start: u64,
    end: u64,
    page: &mut Page,
    child: bool,
) -> io::Result<Vec<HistoryItem>> {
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
    let Ok(mut record) = super::parse::<Record>(&line) else {
        return Ok(Vec::new());
    };
    if child {
        record.is_sidechain = None;
    }
    page.note(&record);
    Ok(record.into_items(start))
}

impl Page {
    /// Takes what is known only from the latest record that has it. Records come latest
    /// first.
    fn note(&mut self, record: &Record) {
        let used = if let Some(model) = record.main_model() {
            self.model.get_or_insert_with(|| model.to_owned());
            let usage = record.message.as_ref().and_then(|m| m.usage);
            usage.and_then(|usage| usage.context())
        } else if record.subtype.as_deref() == Some("compact_boundary") && record.is_visible() {
            record.compact_metadata.as_ref().and_then(|c| c.post_tokens)
        } else {
            None
        };
        self.used_tokens = self.used_tokens.or(used);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::TaskInfo;
    use serde_json::{Value, json};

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

        let read = |end, before, limit| page(&path, end, before, limit, None);
        let Page {
            items: all,
            prev_cursor,
            ..
        } = read(end, None, 1000).unwrap();
        assert_eq!((all.len(), prev_cursor), (150, None));
        for limit in [1, 2, 7, 40] {
            let mut pages = Vec::new();
            let mut cursor = None;
            loop {
                let page = read(end, cursor, limit).unwrap();
                assert!(page.items.len() <= limit + 1);
                pages.push(page.items);
                if page.prev_cursor.is_none() {
                    break;
                }
                cursor = page.prev_cursor;
            }
            assert_eq!(pages.into_iter().rev().flatten().collect::<Vec<_>>(), all);
        }
        assert!(matches!(
            read(end, Some(3), 10),
            Err(HistoryError::BadCursor)
        ));
        assert_eq!(read(0, None, 10).unwrap().items, []);
        assert_eq!(read(end, Some(u64::MAX), 1000).unwrap().items, all);
    }

    fn page_of(records: &[Value], alive_since: Option<u64>) -> Page {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let text: String = records.iter().map(|r| format!("{r}\n")).collect();
        std::fs::write(&path, &text).unwrap();
        page(&path, text.len() as u64, None, 1000, alive_since).unwrap()
    }

    fn at(second: u64) -> String {
        format!("1970-01-01T00:00:{second:02}.000Z")
    }

    fn call(second: u64, id: &str, name: &str, input: Value) -> Value {
        json!({"type":"assistant","timestamp":at(second),"message":{"content":[
            {"type":"tool_use","id":id,"name":name,"input":input}]}})
    }

    fn result(second: u64, id: &str, is_error: bool, text: &str, extra: Value) -> Value {
        json!({"type":"user","timestamp":at(second),"message":{"content":[
            {"type":"tool_result","tool_use_id":id,"content":text,"is_error":is_error}]},
            "toolUseResult":extra})
    }

    /// The last report on each task, as `key title state seconds`.
    fn tasks(page: &Page) -> Vec<String> {
        let mut last: Vec<&TaskInfo> = Vec::new();
        for item in &page.items {
            if let HistoryBody::Task { task } = &item.body {
                last.retain(|t| t.key != task.key);
                last.push(task);
            }
        }
        last.sort_by_key(|t| &t.key);
        last.iter()
            .map(|t| {
                let took = t
                    .started_at_ms
                    .zip(t.ended_at_ms)
                    .map(|(a, b)| (b - a) / 1000);
                format!("{} {} {:?} {took:?}", t.key, t.title, t.state)
            })
            .collect()
    }

    #[test]
    fn tasks_are_put_together() {
        let ended = |id: &str, status: &str| {
            format!(
                "<task-notification><tool-use-id>{id}</tool-use-id><status>{status}</status>\
                 <summary>Background command \"?\" {status}</summary></task-notification>"
            )
        };
        let records = [
            call(
                1,
                "a",
                "Agent",
                json!({"description":"Look","subagent_type":"Explore"}),
            ),
            call(
                2,
                "b",
                "Bash",
                json!({"command":"make","description":"Build"}),
            ),
            call(3, "c", "Workflow", json!({"script":"x"})),
            call(4, "d", "Agent", json!({"description":"Bad"})),
            call(5, "e", "Agent", json!({"description":"Cut"})),
            call(6, "f", "Bash", json!({"command":"ls"})),
            call(
                7,
                "g",
                "Agent",
                json!({"description":"Lost","run_in_background":true}),
            ),
            result(
                11,
                "a",
                false,
                "done",
                json!({"status":"completed","agentType":"Explore",
                "resolvedModel":"m","totalDurationMs":9000,"totalToolUseCount":4}),
            ),
            result(12, "b", false, "moved", json!({"backgroundTaskId":"x"})),
            result(
                13,
                "c",
                false,
                "ok",
                json!({"status":"async_launched",
                "taskType":"local_workflow","summary":"Review all"}),
            ),
            result(
                14,
                "d",
                true,
                "no such agent",
                json!("Error: no such agent"),
            ),
            result(
                15,
                "e",
                true,
                "[Request interrupted by user for tool use]",
                json!("x"),
            ),
            result(16, "f", true, "exit 1", json!("Error")),
            json!({"type":"user","timestamp":at(20),"origin":{"kind":"task-notification"},
                "message":{"content":ended("b", "failed")}}),
            json!({"timestamp":at(21),"attachment":{"type":"queued_command",
                "commandMode":"task-notification","prompt":ended("c", "completed")},"type":"attachment"}),
        ];
        let page = page_of(&records, None);
        assert_eq!(
            tasks(&page),
            [
                "a Look Completed Some(10)",
                "b ? Failed Some(18)",
                "c ? Completed Some(18)",
                "d Bad Failed Some(10)",
                "e Cut Stopped Some(10)",
                "g Lost Unknown None",
            ]
        );
        let mut ids: Vec<_> = page.items.iter().map(|i| &i.id).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), page.items.len());
        let moved = page.items.iter().find_map(|i| match &i.body {
            HistoryBody::Task { task } if task.key == "b" => Some(task),
            _ => None,
        });
        assert_eq!(moved.unwrap().title, "Build");
        // Another process may still be working on what it started itself.
        assert!(tasks(&page_of(&records, Some(7000))).contains(&"g Lost Running None".into()));
        assert!(tasks(&page_of(&records, Some(7001))).contains(&"g Lost Unknown None".into()));
    }

    #[test]
    fn the_last_main_message_tells_model_and_context() {
        let answer = |model: &str, sidechain: bool, tokens: u64| {
            json!({"type":"assistant","isSidechain":sidechain,"message":{"model":model,
                "content":[{"type":"text","text":"x"}],
                "usage":{"input_tokens":1,"cache_read_input_tokens":tokens,
                    "cache_creation_input_tokens":20,"output_tokens":3,"service_tier":"standard"}}})
        };
        let mut records = vec![
            answer("old", false, 100),
            answer("new", false, 200),
            answer("side", true, 900),
            answer("<synthetic>", false, 0),
        ];
        let read = |records: &[Value]| {
            let page = page_of(records, None);
            (page.model, page.used_tokens)
        };
        assert_eq!(read(&records), (Some("new".into()), Some(224)));
        records.push(json!({"type":"system","subtype":"compact_boundary",
            "compactMetadata":{"trigger":"auto","postTokens":50}}));
        assert_eq!(read(&records), (Some("new".into()), Some(50)));
        records.push(answer("newer", false, 60));
        assert_eq!(read(&records), (Some("newer".into()), Some(84)));
        assert_eq!(read(&records[4..5]), (None, Some(50)));
        assert_eq!(read(&[]), (None, None));
    }
}
