//! Rows of the chat in groups. Laying out thousands of siblings for every streamed word is
//! slow in Safari. Of a group out of view, the browser needs to know only the height.

use std::collections::{HashMap, HashSet};

use leptos::prelude::*;

use crate::timeline::{Body, Entry};

const SIZE: usize = 50;

#[derive(Clone)]
pub struct Chunk {
    pub id: u64,
    pub rows: ArcRwSignal<Vec<Entry>>,
    /// Whether the line between steps comes from the group above, and goes on below.
    pub line: ArcRwSignal<(bool, bool)>,
}

/// Keeps rows in the group they are in, so that loading, streaming and refreshing the chat
/// leave the others alone.
#[derive(Default)]
pub struct Chunks {
    list: Vec<Chunk>,
    next_id: u64,
}

/// What Claude did, as opposed to prompts and notices. A group ends only with a step: the
/// others have a margin that may have to merge with that of the next row.
fn is_step(row: &Entry) -> bool {
    !matches!(row.body, Body::User { .. } | Body::Notice(_))
}

impl Chunks {
    /// Takes the current rows, and gives the groups if there are others than before.
    pub fn update(&mut self, entries: &[Entry]) -> Option<Vec<Chunk>> {
        let mut home = HashMap::new();
        for chunk in &self.list {
            chunk.rows.with_untracked(|rows| {
                home.extend(rows.iter().map(|row| (row.key, chunk.id)));
            });
        }
        let mut groups: Vec<(u64, Vec<Entry>)> = Vec::new();
        let mut used = HashSet::new();
        for entry in entries {
            let known = home.get(&entry.key).copied();
            let last = groups.last();
            let stays = last.is_some_and(|(id, rows)| match known {
                Some(home) => home == *id || used.contains(&home),
                None => rows.len() < SIZE || !rows.last().is_some_and(is_step),
            });
            if !stays {
                let id = known.unwrap_or_else(|| {
                    self.next_id += 1;
                    self.next_id
                });
                used.insert(id);
                groups.push((id, Vec::new()));
            }
            if let Some((_, rows)) = groups.last_mut() {
                rows.push(entry.clone());
            }
        }

        let edges = groups.iter().map(|(_, rows)| {
            let is_step = |row: Option<&Entry>| row.is_some_and(is_step);
            (is_step(rows.first()), is_step(rows.last()))
        });
        let edges: Vec<_> = edges.collect();
        let same = groups.len() == self.list.len()
            && groups
                .iter()
                .zip(&self.list)
                .all(|(new, old)| new.0 == old.id);
        let mut old: HashMap<u64, Chunk> =
            self.list.drain(..).map(|chunk| (chunk.id, chunk)).collect();
        for (id, rows) in groups {
            let chunk = match old.remove(&id) {
                Some(chunk) => {
                    let keys = |rows: &[Entry]| rows.iter().map(|row| row.key).collect::<Vec<_>>();
                    if chunk.rows.with_untracked(|old| keys(old)) != keys(&rows) {
                        chunk.rows.set(rows);
                    }
                    chunk
                }
                None => Chunk {
                    id,
                    rows: ArcRwSignal::new(rows),
                    line: ArcRwSignal::default(),
                },
            };
            self.list.push(chunk);
        }
        for (at, chunk) in self.list.iter().enumerate() {
            let above = at > 0 && edges[at - 1].1 && edges[at].0;
            let below = edges.get(at + 1).is_some_and(|next| edges[at].1 && next.0);
            if chunk.line.get_untracked() != (above, below) {
                chunk.line.set((above, below));
            }
        }
        (!same).then(|| self.list.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn steps(keys: std::ops::Range<u64>) -> Vec<Entry> {
        keys.map(|key| Entry::sample(key, Body::Error(String::new())))
            .collect()
    }

    fn shape(chunks: &Chunks) -> Vec<(u64, usize)> {
        let list = chunks.list.iter();
        list.map(|chunk| (chunk.id, chunk.rows.with_untracked(Vec::len)))
            .collect()
    }

    #[test]
    fn older_and_newer_rows_leave_groups_alone() {
        let mut chunks = Chunks::default();
        assert!(chunks.update(&steps(1000..1060)).is_some());
        assert_eq!(shape(&chunks), [(1, 50), (2, 10)]);
        // Streaming fills up the last one.
        assert!(chunks.update(&steps(1000..1061)).is_none());
        assert!(chunks.update(&steps(1000..1101)).is_some());
        assert_eq!(shape(&chunks), [(1, 50), (2, 50), (3, 1)]);
        // An older page goes in front.
        chunks.update(&steps(930..1101));
        assert_eq!(shape(&chunks), [(4, 50), (5, 20), (1, 50), (2, 50), (3, 1)]);
        // The first row of a group goes, and another takes its place.
        let mut rows = steps(930..1101);
        rows[70] = Entry::sample(5000, Body::Error(String::new()));
        assert!(chunks.update(&rows).is_none());
        assert_eq!(shape(&chunks), [(4, 50), (5, 21), (1, 49), (2, 50), (3, 1)]);
        assert!(chunks.update(&steps(1..3)).is_some());
        assert_eq!(shape(&chunks), [(6, 2)]);
        assert!(chunks.update(&[]).is_some());
        assert!(shape(&chunks).is_empty());
    }

    #[test]
    fn rows_that_come_back_elsewhere_are_not_lost() {
        let mut chunks = Chunks::default();
        chunks.update(&steps(0..120));
        let mut rows = steps(0..120);
        rows.rotate_left(70);
        chunks.update(&rows);
        let shown: usize = shape(&chunks).iter().map(|(_, len)| len).sum();
        assert_eq!(shown, 120);
        let ids: HashSet<u64> = shape(&chunks).iter().map(|(id, _)| *id).collect();
        assert_eq!(ids.len(), shape(&chunks).len());
    }

    #[test]
    fn groups_do_not_end_with_a_prompt() {
        let mut rows = steps(0..49);
        rows.push(Entry::sample(49, Body::Notice(String::new())));
        rows.extend(steps(50..53));
        let mut chunks = Chunks::default();
        chunks.update(&rows);
        assert_eq!(shape(&chunks), [(1, 51), (2, 2)]);
        let lines = |chunks: &Chunks| {
            let list = chunks.list.iter();
            list.map(|chunk| chunk.line.get_untracked())
                .collect::<Vec<_>>()
        };
        assert_eq!(lines(&chunks), [(false, true), (true, false)]);
        // A prompt interrupts the line.
        rows[51] = Entry::sample(99, Body::Notice(String::new()));
        chunks.update(&rows);
        assert_eq!(lines(&chunks), [(false, false); 3]);
    }
}
