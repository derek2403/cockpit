//! The blocks of a diff, which are runs of changed lines. Each can be staged or discarded by
//! itself. As with whole files, what is staged is only a choice of this page.

use std::collections::{HashMap, HashSet};

use leptos::ev;
use leptos::prelude::*;
use protocol::{ChangedFile, FileDiff};
use wasm_bindgen::JsCast;
use web_sys::{Element, HtmlElement};

use super::{Review, folder_on_screen};
use crate::state::Cockpit;

/// By folder and path, for files of which only some blocks are staged.
pub type Parts = HashMap<String, HashMap<String, HashSet<String>>>;

/// What is staged after a tap on one: nothing, everything (`None`) or some. If the end of the diff
/// was cut off, there is more than `all`, and it is not to go along unseen.
fn toggled(
    now: Option<HashSet<String>>,
    id: &str,
    all: &[String],
    is_cut: bool,
) -> Option<HashSet<String>> {
    let mut now = now.unwrap_or_else(|| all.iter().cloned().collect());
    if !now.remove(id) {
        now.insert(id.to_owned());
    }
    // Some may be gone since.
    now.retain(|id| all.contains(id));
    (is_cut || now.len() < all.len()).then_some(now)
}

impl Review {
    /// The staged blocks of a file; `None` if it is staged as a whole or not at all.
    pub(super) fn part(self, cockpit: Cockpit, path: &str) -> Option<HashSet<String>> {
        let folder = folder_on_screen(cockpit)?;
        self.parts
            .with(|parts| parts.get(&folder)?.get(path).cloned())
    }

    /// Empty for a file that is not staged.
    fn staged_blocks(self, cockpit: Cockpit, path: &str) -> Option<HashSet<String>> {
        let folder = folder_on_screen(cockpit).unwrap_or_default();
        let is_staged = self
            .staged
            .with(|staged| staged.get(&folder).is_some_and(|all| all.contains(path)));
        if !is_staged {
            return Some(HashSet::new());
        }
        self.part(cockpit, path)
    }

    fn toggle_block(self, cockpit: Cockpit, path: &str, id: &str, diff: &FileDiff) {
        let Some(folder) = untrack(|| folder_on_screen(cockpit)) else {
            return;
        };
        let now = untrack(|| self.staged_blocks(cockpit, path));
        let wanted = toggled(now, id, &diff.blocks, diff.cut);
        let has_any = wanted.as_ref().is_none_or(|some| !some.is_empty());
        self.stage(cockpit, path.to_owned(), has_any);
        if let Some(some) = wanted.filter(|_| has_any) {
            self.parts.update(|parts| {
                let files = parts.entry(folder).or_default();
                files.insert(path.to_owned(), some);
            });
        }
    }

    /// Forgets staged blocks that are not there any more, as the commit would be refused for them.
    pub(super) fn tidy_blocks(self, cockpit: Cockpit, path: &str, diff: &FileDiff) {
        let Some(part) = untrack(|| self.part(cockpit, path)).filter(|_| !diff.cut) else {
            return;
        };
        let is_there = |id: &String| diff.blocks.contains(id);
        if part.iter().all(is_there) {
            return;
        }
        let left: HashSet<String> = part.into_iter().filter(is_there).collect();
        let has_any = !left.is_empty();
        self.stage(cockpit, path.to_owned(), has_any);
        let folder = untrack(|| folder_on_screen(cockpit));
        if let Some(folder) = folder.filter(|_| has_any) {
            self.parts.update(|parts| {
                let files = parts.entry(folder).or_default();
                files.insert(path.to_owned(), left);
            });
        }
    }

    /// A tap in the diff. Returns whether it was on a button of a block.
    pub(super) fn tap_block(
        self,
        cockpit: Cockpit,
        event: &ev::MouseEvent,
        file: Option<ChangedFile>,
        diff: &FileDiff,
    ) -> bool {
        let target = event.target().and_then(|t| t.dyn_into::<Element>().ok());
        let button = target.and_then(|t| t.closest("[data-block]").ok().flatten());
        let (Some(button), Some(file)) = (button, file) else {
            return false;
        };
        let id = button.get_attribute("data-block").unwrap_or_default();
        if button.get_attribute("data-act").as_deref() == Some("discard") {
            self.discard_block(cockpit, &file, id);
            return true;
        }
        self.toggle_block(cockpit, &file.path, &id, diff);
        // The diff is written anew.
        request_animation_frame(move || {
            let same = format!("[data-block=\"{id}\"][data-act=stage]");
            let button = document().query_selector(&same).ok().flatten();
            if let Some(button) = button.and_then(|b| b.dyn_into::<HtmlElement>().ok()) {
                let options = web_sys::FocusOptions::new();
                options.set_prevent_scroll(true);
                let _ = button.focus_with_options(&options);
            }
        });
        true
    }

    /// The buttons before each block, in the order of the diff.
    pub(super) fn block_buttons(
        self,
        cockpit: Cockpit,
        path: &str,
        diff: &FileDiff,
    ) -> Vec<String> {
        if !self.discards() {
            return Vec::new();
        }
        let staged = self.staged_blocks(cockpit, path);
        let is_staged = |id: &String| staged.as_ref().is_none_or(|some| some.contains(id));
        let ids = diff.blocks.iter();
        ids.map(|id| buttons(id, is_staged(id))).collect()
    }
}

/// The ids come from the daemon, but nothing else is to get into the page with them.
fn buttons(id: &str, is_staged: bool) -> String {
    if !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return String::new();
    }
    let word = if is_staged { "Staged" } else { "Stage" };
    format!(
        "<span class=\"block-acts\"><span>\
         <button type=\"button\" class=\"button is-small\" data-block=\"{id}\" data-act=\"stage\" \
         aria-pressed=\"{is_staged}\" title=\"Choose this change for the commit\">{word}</button>\
         <button type=\"button\" class=\"button is-small\" data-block=\"{id}\" data-act=\"discard\" \
         title=\"Undo this change in the file\">Discard</button></span></span>"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staging_blocks() {
        let all = ["a", "b", "c"].map(str::to_owned);
        let some = |ids: &[&str]| Some(ids.iter().map(|&id| id.to_owned()).collect());
        assert_eq!(toggled(some(&[]), "a", &all, false), some(&["a"]));
        assert_eq!(toggled(some(&["a"]), "a", &all, false), some(&[]));
        assert_eq!(toggled(some(&["a", "b"]), "c", &all, false), None);
        assert_eq!(toggled(None, "b", &all, false), some(&["a", "c"]));
        assert_eq!(toggled(some(&["gone"]), "b", &all, false), some(&["b"]));
        assert_eq!(toggled(some(&[]), "a", &all[..1], false), None);
        assert_eq!(toggled(some(&[]), "a", &all[..1], true), some(&["a"]));
    }

    #[test]
    fn only_plain_ids() {
        assert!(buttons("0af3", false).contains("data-block=\"0af3\""));
        assert_eq!(buttons("\"><script>", false), "");
    }
}
