//! What is selected in the Finder, and the way back.

use std::collections::BTreeSet;

use super::items::Item;

/// By full paths, as unfolded folders bring items of several folders into one list.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Selection {
    paths: BTreeSet<String>,
    /// Where a range starts.
    anchor: Option<String>,
    /// Where the arrow keys go on from.
    pub lead: Option<String>,
}

impl Selection {
    pub fn one(path: &str) -> Self {
        Self {
            paths: [path.to_owned()].into(),
            anchor: Some(path.to_owned()),
            lead: Some(path.to_owned()),
        }
    }

    pub fn many(paths: impl IntoIterator<Item = String>) -> Self {
        let paths: BTreeSet<_> = paths.into_iter().collect();
        Self {
            anchor: paths.first().cloned(),
            lead: paths.last().cloned(),
            paths,
        }
    }

    pub fn has(&self, path: &str) -> bool {
        self.paths.contains(path)
    }

    pub fn single(&self) -> Option<&str> {
        self.paths
            .first()
            .filter(|_| self.paths.len() == 1)
            .map(String::as_str)
    }

    /// Cmd and a click.
    pub fn toggle(&mut self, path: &str) {
        if !self.paths.remove(path) {
            self.paths.insert(path.to_owned());
        }
        self.anchor = Some(path.to_owned());
        self.lead = self.anchor.clone();
    }

    /// Shift and a click: everything from the anchor to there.
    pub fn extend(&mut self, order: &[Item], path: &str) {
        let at = |path: &str| order.iter().position(|item| item.path == path);
        let anchor = self.anchor.as_deref().and_then(at);
        let (Some(from), Some(to)) = (anchor, at(path)) else {
            *self = Self::one(path);
            return;
        };
        let range = &order[from.min(to)..=from.max(to)];
        self.paths = range.iter().map(|item| item.path.clone()).collect();
        self.lead = Some(path.to_owned());
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Way {
    New,
    Back,
    Forward,
}

/// The folders seen, for the two arrows in the toolbar.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct History {
    places: Vec<String>,
    at: usize,
}

impl History {
    /// Where an arrow leads.
    pub fn next(&self, way: Way) -> Option<&String> {
        match way {
            Way::New => None,
            Way::Back => self.places.get(self.at.checked_sub(1)?),
            Way::Forward => self.places.get(self.at + 1),
        }
    }

    pub fn arrive(&mut self, way: Way, path: &str) {
        match way {
            Way::Back => self.at = self.at.saturating_sub(1),
            Way::Forward => self.at += 1,
            Way::New if self.places.get(self.at).is_some_and(|at| at == path) => {}
            Way::New => {
                self.places.truncate(self.at + 1);
                self.places.push(path.to_owned());
                self.at = self.places.len() - 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use protocol::{FileEntry, FileKind};

    use super::*;

    #[test]
    fn selecting() {
        let item = |path: &str| Item {
            path: path.into(),
            depth: 0,
            entry: FileEntry {
                name: path.into(),
                kind: FileKind::File,
                size: 0,
                modified_ms: 0,
                hidden: false,
            },
        };
        // Not in the order of their names.
        let order = ["d", "c", "b", "a"].map(item);
        let of = |s: &Selection| s.paths.iter().cloned().collect::<String>();

        let mut picked = Selection::one("c");
        assert_eq!(picked.single(), Some("c"));
        picked.extend(&order, "a");
        assert_eq!((of(&picked).as_str(), picked.single()), ("abc", None));
        // The range turns around its anchor.
        picked.extend(&order, "d");
        assert_eq!(of(&picked), "cd");
        picked.toggle("a");
        picked.toggle("c");
        assert_eq!(of(&picked), "ad");
        assert!(picked.has("a") && !picked.has("c"));
        // The anchor is gone.
        picked.extend(&order[2..], "b");
        assert_eq!(of(&picked), "b");
    }

    #[test]
    fn back_and_forward() {
        let mut history = History::default();
        for place in ["a", "b", "b", "c"] {
            history.arrive(Way::New, place);
        }
        assert_eq!(history.next(Way::Forward), None);
        assert_eq!(history.next(Way::Back).unwrap(), "b");
        history.arrive(Way::Back, "b");
        history.arrive(Way::Back, "a");
        assert_eq!(history.next(Way::Back), None);
        assert_eq!(history.next(Way::Forward).unwrap(), "b");
        history.arrive(Way::New, "x");
        assert_eq!(history.places, ["a", "x"]);
    }
}
