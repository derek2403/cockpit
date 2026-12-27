//! The coloured lines beside the commits. Each branch keeps its place and its colour from its
//! last commit down to where it began.

use std::collections::HashSet;

use leptos::prelude::*;
use protocol::PastCommit;

/// As many as `--lane-…` in app.css. The first is for the branch that is checked out.
const COLOURS: usize = 7;
/// What does not fit is drawn on the last one.
const MAX_LANES: usize = 6;
const STEP: usize = 11;
const LEFT: usize = 14;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Line {
    lane: usize,
    colour: usize,
}

/// What is drawn beside one commit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct Row {
    lane: usize,
    colour: usize,
    is_head: bool,
    /// From above into the dot.
    into: Vec<Line>,
    past: Vec<Line>,
    /// From the dot to below.
    out: Vec<Line>,
}

struct Lane {
    /// The commit that the line leads to.
    to: String,
    colour: usize,
}

/// For commits of which none comes before one that builds on it.
pub fn rows(commits: &[PastCommit], head: Option<&str>) -> Vec<Row> {
    let mut lanes: Vec<Option<Lane>> = Vec::new();
    let mut colours = (1..COLOURS).cycle();
    let mut fresh = move || colours.next().unwrap_or(1);
    let mut seen = HashSet::new();
    let row = |commit: &PastCommit| {
        seen.insert(commit.id.clone());
        let is_head = head == Some(&commit.id);
        let (mut into, mut past) = (Vec::new(), Vec::new());
        for (lane, at) in lanes.iter_mut().enumerate() {
            let Some(Lane { to, colour }) = at else {
                continue;
            };
            let line = Line {
                lane,
                colour: *colour,
            };
            if *to == commit.id {
                into.push(line);
                *at = None;
            } else {
                past.push(line);
            }
        }
        // The branch that is checked out goes on, whatever joins it.
        let own = into.iter().find(|line| line.colour == 0);
        let (lane, colour) = match own.or(into.first()) {
            Some(line) => (line.lane, line.colour),
            None => (free(&lanes), fresh()),
        };
        let colour = if is_head { 0 } else { colour };
        let mut out = Vec::new();
        // A page may have shifted, and then a line would lead nowhere.
        let parents = commit.parents.iter().filter(|id| !seen.contains(*id));
        for (nth, id) in parents.enumerate() {
            let known = lanes
                .iter()
                .position(|at| at.as_ref().is_some_and(|at| at.to == *id));
            let (to, colour) = match known {
                _ if nth == 0 => (lane, colour),
                Some(known) => (known, lanes[known].as_ref().map_or(1, |at| at.colour)),
                None => (free(&lanes), fresh()),
            };
            if to == lanes.len() {
                lanes.push(None);
            }
            // Beside a merge, a lane can be both passed by and joined.
            if nth == 0 || known.is_none() {
                lanes[to] = Some(Lane {
                    to: id.clone(),
                    colour,
                });
            }
            out.push(Line { lane: to, colour });
        }
        while lanes.last().is_some_and(Option::is_none) {
            lanes.pop();
        }
        Row {
            lane,
            colour,
            is_head,
            into,
            past,
            out,
        }
    };
    commits.iter().map(row).collect()
}

fn free(lanes: &[Option<Lane>]) -> usize {
    let free = lanes.iter().position(Option::is_none);
    free.unwrap_or(lanes.len())
}

fn x(lane: usize) -> usize {
    LEFT + lane.min(MAX_LANES - 1) * STEP
}

fn paint(colour: usize) -> String {
    format!("stroke:var(--lane-{colour})")
}

impl Row {
    pub fn colour(&self) -> usize {
        self.colour
    }

    /// Where the text begins.
    pub fn width(&self) -> usize {
        let lines = self.into.iter().chain(&self.past).chain(&self.out);
        let last = lines.map(|line| line.lane).max().unwrap_or(0);
        x(last.max(self.lane)) + 13
    }
}

/// `height` is that of a row that is not unfolded.
#[component]
pub fn Graph(row: Row, height: usize, #[prop(into)] is_local: Signal<bool>) -> impl IntoView {
    let own = x(row.lane);
    // Where the dot is, and where the lines to its parents have reached their places.
    let (dot, turn) = (height / 2, height);
    let line = |line: &Line, d: String| view! { <path d=d style=paint(line.colour) /> };
    let half = (dot / 2, dot + (turn - dot) / 2);
    let into = row.into.iter().map(|at| {
        let from = x(at.lane);
        let way = format!("M{from} 0C{from} {0} {own} {0} {own} {dot}", half.0);
        line(at, way)
    });
    let out = row.out.iter().map(|at| {
        let to = x(at.lane);
        let way = format!("M{own} {dot}C{own} {0} {to} {0} {to} {turn}", half.1);
        line(at, way)
    });
    let past = row
        .past
        .iter()
        .map(|at| line(at, format!("M{0} 0V{turn}", x(at.lane))));
    // As far as the row is high, which only the browser knows.
    let down = row.past.iter().chain(&row.out).map(|at| {
        let at_x = x(at.lane);
        view! { <line x1=at_x x2=at_x y1=turn y2="100%" style=paint(at.colour) /> }
    });
    let fill = format!("--lane:var(--lane-{})", row.colour);
    view! {
        <svg class="past-graph" width=row.width() aria-hidden="true">
            {past.collect_view()}
            {into.collect_view()}
            {out.collect_view()}
            {down.collect_view()}
            {row.is_head.then(|| view! { <circle class="past-head" cx=own cy=dot r="6" style=fill.clone() /> })}
            <circle class="past-dot" class:is-local=is_local cx=own cy=dot r="3.5" style=fill />
        </svg>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drawn(commits: &[(&str, &[&str])], head: &str) -> Vec<String> {
        let commits: Vec<_> = commits
            .iter()
            .map(|(id, parents)| PastCommit {
                id: (*id).into(),
                short: String::new(),
                author: String::new(),
                time_ms: 0,
                refs: Vec::new(),
                subject: String::new(),
                parents: parents.iter().map(|id| (*id).into()).collect(),
            })
            .collect();
        let lines = |lines: &[Line]| {
            let lines = lines.iter().map(|at| format!("{}:{}", at.lane, at.colour));
            lines.collect::<Vec<_>>().join(" ")
        };
        let words = |row: Row| {
            let own = format!("{}:{}", row.lane, row.colour);
            let (into, past, out) = (lines(&row.into), lines(&row.past), lines(&row.out));
            format!("{own} | {into} | {past} | {out}")
        };
        rows(&commits, Some(head)).into_iter().map(words).collect()
    }

    #[test]
    fn one_branch() {
        assert_eq!(
            drawn(&[("b", &["a"]), ("a", &[])], "b"),
            ["0:0 |  |  | 0:0", "0:0 | 0:0 |  | "]
        );
    }

    #[test]
    fn a_merge() {
        let commits: [(&str, &[&str]); 5] = [
            ("m", &["b", "s"]),
            ("s", &["a"]),
            ("b", &["a"]),
            ("a", &["z"]),
            ("z", &[]),
        ];
        assert_eq!(
            drawn(&commits, "m"),
            [
                "0:0 |  |  | 0:0 1:2",
                "1:2 | 1:2 | 0:0 | 1:2",
                "0:0 | 0:0 | 1:2 | 0:0",
                "0:0 | 0:0 1:2 |  | 0:0",
                "0:0 | 0:0 |  | ",
            ]
        );
    }

    #[test]
    fn the_branch_here_keeps_its_colour() {
        // Another branch is newer, and both come from the same commit.
        let commits: [(&str, &[&str]); 4] =
            [("s", &["a"]), ("h", &["a"]), ("a", &["z"]), ("z", &[])];
        assert_eq!(
            drawn(&commits, "h"),
            [
                "0:1 |  |  | 0:1",
                "1:0 |  | 0:1 | 1:0",
                "1:0 | 0:1 1:0 |  | 1:0",
                "1:0 | 1:0 |  | ",
            ]
        );
        // The remote is ahead on the same line.
        assert_eq!(
            drawn(&[("r", &["h"]), ("h", &[])], "h"),
            ["0:1 |  |  | 0:1", "0:0 | 0:1 |  | "]
        );
    }

    #[test]
    fn a_line_never_leads_back() {
        assert_eq!(
            drawn(&[("a", &[]), ("b", &["a"])], ""),
            ["0:1 |  |  | ", "0:2 |  |  | "]
        );
    }
}
