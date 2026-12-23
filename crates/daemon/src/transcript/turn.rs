//! When the present turn of a chat began, or that the last one is over.

use std::{
    fs::File,
    io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

use protocol::{HistoryBody, TaskInfo, TaskKind, TaskState};
use serde::Deserialize;

use super::{
    history::page,
    lines::{self, Backward, LineClass, MAX_LINE, PREFIX, classify},
    record::{Record, parse_timestamp},
};

/// How far back to look for the beginning of a turn.
const REACH: u64 = 64 << 20;
/// How many items to go through for subagents that are still at work.
const RECENT: usize = 200;

/// What a record says about turns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mark {
    Begin(Option<u64>),
    /// Something that only happens within a turn.
    Step,
    End {
        at: Option<u64>,
        /// Subagents that go on in the background; not every client writes this down.
        agents: Option<u32>,
    },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Turn {
    /// `None` if the transcript does not say.
    pub began: Option<u64>,
    pub end: Option<End>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct End {
    pub at: Option<u64>,
    pub agents: Option<u32>,
}

impl Turn {
    fn apply(&mut self, mark: Mark) {
        match mark {
            Mark::Begin(at) => {
                // A prompt that waited for the end of the turn before is dated earlier.
                let before = self.end.and_then(|end| end.at);
                self.began = at.map(|at| before.map_or(at, |before| at.max(before)));
                self.end = None;
            }
            // A hook can send Claude back to work.
            Mark::Step => self.end = None,
            Mark::End { at, agents } => {
                let known = self.end.and_then(|end| end.agents);
                let agents = agents.or(known);
                self.end = Some(End { at, agents });
            }
        }
    }
}

/// The parts of an `assistant` or `system` record that tell.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Line {
    #[serde(rename = "type")]
    kind: String,
    subtype: Option<String>,
    timestamp: Option<String>,
    is_sidechain: Option<bool>,
    pending_background_agent_count: Option<u32>,
    message: Option<Message>,
}

#[derive(Deserialize)]
struct Message {
    stop_reason: Option<String>,
}

fn mark(line: &[u8]) -> Option<Mark> {
    match classify(&line[..line.len().min(PREFIX)]) {
        LineClass::Bookkeeping | LineClass::Queued => return None,
        LineClass::ToolResult => return Some(Mark::Step),
        LineClass::Candidate => {}
    }
    let head: Line = super::parse(line).ok()?;
    if head.is_sidechain == Some(true) {
        return None;
    }
    let at = head.timestamp.as_deref().and_then(parse_timestamp);
    match (head.kind.as_str(), head.subtype.as_deref()) {
        ("system", Some("turn_duration")) => Some(Mark::End {
            at,
            // Left out if there are none.
            agents: Some(head.pending_background_agent_count.unwrap_or(0)),
        }),
        ("assistant", _) => match head.message?.stop_reason?.as_str() {
            "tool_use" | "pause_turn" => Some(Mark::Step),
            _ => Some(Mark::End { at, agents: None }),
        },
        ("user", _) => user_mark(super::parse(line).ok()?, at),
        _ => None,
    }
}

/// Everything that is given to Claude begins a turn, whether a person typed it or a
/// subagent reported back.
fn user_mark(record: Record, at: Option<u64>) -> Option<Mark> {
    let origin = record
        .origin
        .as_ref()
        .and_then(|origin| origin.kind.as_deref());
    let is_told = origin.is_some_and(|kind| kind != "human");
    record
        .into_items(0)
        .iter()
        .find_map(|item| match &item.body {
            HistoryBody::User { .. }
            | HistoryBody::LiveMessage { .. }
            | HistoryBody::Task { .. } => Some(Mark::Begin(at)),
            HistoryBody::Notice { text } if text == "Interrupted" => {
                Some(Mark::End { at, agents: None })
            }
            HistoryBody::Notice { .. } if is_told => Some(Mark::Begin(at)),
            _ => None,
        })
}

/// Follows a growing transcript and reads only what is new.
#[derive(Default)]
pub struct TurnScan {
    path: PathBuf,
    inode: u64,
    offset: u64,
    turn: Turn,
}

impl TurnScan {
    /// Blocking.
    pub fn update(&mut self, path: &Path) -> io::Result<Turn> {
        let file = File::open(path)?;
        let meta = file.metadata()?;
        let (inode, size) = (meta.ino(), meta.len());
        if self.path != path || self.inode != inode || size < self.offset || self.offset == 0 {
            let (turn, offset) = look_back(&file, size)?;
            *self = Self {
                path: path.to_owned(),
                inode,
                offset,
                turn,
            };
            return Ok(turn);
        }
        let turn = &mut self.turn;
        self.offset = lines::for_each(
            &file,
            self.offset,
            size,
            |class| matches!(class, LineClass::Candidate | LineClass::ToolResult),
            |line| {
                if let Some(mark) = mark(line) {
                    turn.apply(mark);
                }
                true
            },
        )?;
        Ok(*turn)
    }
}

/// Reads backwards to where the last turn began, and on to the end of the one before it.
fn look_back(file: &File, size: u64) -> io::Result<(Turn, u64)> {
    let mut lines = Backward::new(file, size)?;
    let end = lines.position();
    let mut marks = Vec::new();
    let mut begun = false;
    while let Some((start, stop)) = lines.next_range()? {
        if size - start > REACH {
            break;
        }
        let prefix = lines.read(start, stop.min(start + PREFIX as u64))?;
        let found = match classify(&prefix) {
            LineClass::Bookkeeping | LineClass::Queued => None,
            LineClass::ToolResult => Some(Mark::Step),
            LineClass::Candidate if stop - start > MAX_LINE as u64 => None,
            LineClass::Candidate => mark(&lines.read(start, stop)?),
        };
        let Some(found) = found else { continue };
        // One step is as good as many.
        if found != Mark::Step || marks.last() != Some(&Mark::Step) {
            marks.push(found);
        }
        if begun {
            break;
        }
        begun = matches!(found, Mark::Begin(_));
    }
    let mut turn = Turn::default();
    for mark in marks.into_iter().rev() {
        turn.apply(mark);
    }
    if !begun {
        turn.began = None;
    }
    Ok((turn, end))
}

/// Whether a subagent or workflow goes on, for clients that do not write that down with the
/// end of a turn. `alive_since` is when the process that has the session open started.
/// Blocking.
pub fn has_running_agents(path: &Path, alive_since: u64) -> bool {
    let Ok(size) = path.metadata().map(|meta| meta.len()) else {
        return false;
    };
    let Ok(page) = page(path, size, None, RECENT, Some(alive_since)) else {
        return false;
    };
    let mut latest: Vec<&TaskInfo> = Vec::new();
    for item in &page.items {
        if let HistoryBody::Task { task } = &item.body {
            latest.retain(|known| known.key != task.key);
            latest.push(task);
        }
    }
    latest.iter().any(|task| {
        task.state == TaskState::Running
            && matches!(task.kind, TaskKind::Agent | TaskKind::Workflow)
    })
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use serde_json::{Value, json};

    use super::*;

    fn at(second: u64) -> String {
        format!("1970-01-01T00:00:{second:02}.000Z")
    }

    fn prompt(second: u64, text: &str) -> Value {
        json!({"type":"user","timestamp":at(second),"message":{"content":text}})
    }

    fn told(second: u64, kind: &str, text: &str) -> Value {
        json!({"type":"user","timestamp":at(second),"origin":{"kind":kind},"message":{"content":text}})
    }

    fn call(second: u64) -> Value {
        json!({"type":"assistant","timestamp":at(second),"message":{"stop_reason":"tool_use",
            "content":[{"type":"tool_use","id":"t","name":"Bash","input":{}}]}})
    }

    fn result(second: u64) -> Value {
        json!({"type":"user","timestamp":at(second),"message":{"content":[
            {"type":"tool_result","tool_use_id":"t","content":"x"}]}})
    }

    fn answer(second: u64) -> Value {
        json!({"type":"assistant","timestamp":at(second),"message":{"stop_reason":"end_turn",
            "content":[{"type":"text","text":"x"}]}})
    }

    fn working(second: u64) -> Turn {
        Turn {
            began: Some(second * 1000),
            end: None,
        }
    }

    fn over(began: u64, end: u64, agents: Option<u32>) -> Turn {
        Turn {
            began: Some(began * 1000),
            end: Some(End {
                at: Some(end * 1000),
                agents,
            }),
        }
    }

    /// Reads a growing file record by record, and each time afresh as well.
    fn follow(steps: &[(Value, Turn)]) {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        let mut scan = TurnScan::default();
        for (i, (record, expected)) in steps.iter().enumerate() {
            writeln!(file, "{}", json!({"type":"last-prompt","x":"y"})).unwrap();
            write!(file, "{record}").unwrap();
            // Half a line changes nothing.
            scan.update(file.path()).unwrap();
            writeln!(file).unwrap();
            assert_eq!(scan.update(file.path()).unwrap(), *expected, "step {i}");
            let fresh = TurnScan::default().update(file.path()).unwrap();
            assert_eq!(fresh, *expected, "step {i}, read afresh");
        }
    }

    #[test]
    fn a_turn_begins_with_what_claude_is_given() {
        let queued = json!({"timestamp":at(5),"attachment":{"type":"queued_command",
            "commandMode":"prompt","prompt":"faster"},"type":"attachment"});
        let meta = json!({"type":"user","isMeta":true,"timestamp":at(4),"message":{"content":"m"}});
        let side = json!({"type":"user","isSidechain":true,"timestamp":at(4),
            "message":{"content":"to a subagent"}});
        let duration = json!({"type":"system","subtype":"turn_duration","timestamp":at(8),
            "durationMs":7000,"pendingBackgroundAgentCount":2});
        let note = "<task-notification><tool-use-id>t</tool-use-id><status>completed</status>\
                    <summary>Agent done</summary></task-notification>";
        follow(&[
            (prompt(1, "go"), working(1)),
            (meta, working(1)),
            (side, working(1)),
            (call(3), working(1)),
            (result(4), working(1)),
            (queued, working(1)),
            (answer(7), over(1, 7, None)),
            (duration, over(1, 8, Some(2))),
            (told(20, "task-notification", note), working(20)),
            (answer(21), over(20, 21, None)),
            (told(30, "peer", "hello"), working(30)),
            (answer(31), over(30, 31, None)),
            // Waited for the end of the turn.
            (prompt(29, "and this"), working(31)),
        ]);
    }

    #[test]
    fn interruptions_and_hooks() {
        let stop = "[Request interrupted by user for tool use]";
        follow(&[
            (prompt(1, "go"), working(1)),
            (prompt(3, stop), over(1, 3, None)),
            (prompt(5, "again"), working(5)),
            (answer(6), over(5, 6, None)),
            // A hook did not let it end.
            (call(7), working(5)),
        ]);
    }

    #[test]
    fn unknown_beginnings_stay_unknown() {
        follow(&[
            (call(3), Turn::default()),
            (
                json!({"type":"user","message":{"content":"no date"}}),
                Turn::default(),
            ),
        ]);
    }

    #[test]
    fn running_subagents_are_found() {
        let agent = |id: &str, second: u64| {
            json!({"type":"assistant","timestamp":at(second),"message":{"stop_reason":"tool_use","content":[
                {"type":"tool_use","id":id,"name":"Agent","input":{"description":"Look","run_in_background":true}}]}})
        };
        let mut file = tempfile::NamedTempFile::new().unwrap();
        writeln!(file, "{}\n{}", prompt(1, "go"), answer(2)).unwrap();
        assert!(!has_running_agents(file.path(), 0));
        writeln!(file, "{}\n{}", agent("a", 5), answer(6)).unwrap();
        assert!(has_running_agents(file.path(), 1_000));
        // Left behind by an earlier process.
        assert!(!has_running_agents(file.path(), 9_000));
        let note = "<task-notification><tool-use-id>a</tool-use-id><status>completed</status>\
                    <summary>x</summary></task-notification>";
        writeln!(file, "{}", told(8, "task-notification", note)).unwrap();
        assert!(!has_running_agents(file.path(), 1_000));
    }
}
