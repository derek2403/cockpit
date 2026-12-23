//! Quick prompts: the few the user has saved, and the last ones sent. They are kept here
//! and not in the browser, so that all devices show the same ones. Their text is private:
//! never log it, nor a parse error, which can quote it.

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use protocol::{
    DashboardEvent, MAX_PROMPT_LABEL, MAX_SAVED_PROMPT_BYTES, MAX_SAVED_PROMPTS, Prompts,
    RecentPrompt, SavePrompts, SavedPrompt,
};

use crate::state::{Shared, lock, now_ms, write_private};

const MAX_RECENT: usize = 20;
const MAX_RECENT_BYTES: usize = 4 << 10;

pub struct PromptStore {
    path: PathBuf,
    /// Held while the file is written, so memory and file change together.
    current: Mutex<Prompts>,
}

#[derive(Debug)]
pub enum Refusal {
    Invalid(String),
    /// The saved prompts have changed since the client read them.
    Conflict,
    Io(io::Error),
}

impl PromptStore {
    /// A file that cannot be read is set aside rather than overwritten later.
    pub fn load(state_dir: &Path) -> Self {
        let path = state_dir.join("prompts.json");
        let loaded = match fs::read(&path) {
            Ok(raw) => serde_json::from_slice(&raw).ok(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Some(Prompts::default()),
            Err(_) => None,
        };
        let current = loaded.unwrap_or_else(|| {
            let aside = path.with_extension("unreadable.json");
            tracing::warn!("cannot read {}; starting afresh", path.display());
            if let Err(e) = fs::rename(&path, &aside) {
                tracing::warn!("cannot set it aside as {}: {e}", aside.display());
            }
            Prompts::default()
        });
        Self {
            path,
            current: Mutex::new(current),
        }
    }

    /// Blocking, as a write may be under way.
    pub fn snapshot(&self) -> Prompts {
        lock(&self.current).clone()
    }

    /// Replaces the saved prompts if the client knew the latest ones. Also returns whether
    /// anything changed. Blocking.
    pub fn save(&self, wanted: SavePrompts) -> Result<(Prompts, bool), Refusal> {
        let mut current = lock(&self.current);
        if wanted.revision != current.revision {
            return Err(Refusal::Conflict);
        }
        let saved = checked(wanted.saved, &current.saved).map_err(Refusal::Invalid)?;
        if saved == current.saved {
            return Ok((current.clone(), false));
        }
        let next = Prompts {
            // From the clock, so that a lost file does not bring old numbers back.
            revision: now_ms().max(current.revision + 1),
            saved,
            recent: current.recent.clone(),
        };
        self.write(&next).map_err(Refusal::Io)?;
        *current = next.clone();
        Ok((next, true))
    }

    /// Puts a prompt at the front of the recent ones. Returns whether they changed.
    /// Blocking.
    fn add_recent(&self, prompt: RecentPrompt) -> bool {
        let mut current = lock(&self.current);
        if current.recent.first() == Some(&prompt) {
            return false;
        }
        current.recent.retain(|other| *other != prompt);
        current.recent.insert(0, prompt);
        current.recent.truncate(MAX_RECENT);
        if let Err(e) = self.write(&current) {
            tracing::warn!("cannot save {}: {e}", self.path.display());
        }
        true
    }

    fn write(&self, prompts: &Prompts) -> io::Result<()> {
        write_private(&self.path, &serde_json::to_vec(prompts)?)
    }
}

/// Remembers a prompt that was accepted for a run, without holding the run up.
pub fn record(state: &Shared, text: &str) {
    let Some(prompt) = recent(text) else { return };
    let shared = Arc::clone(state);
    state.tasks.spawn_blocking(move || {
        if shared.prompts.add_recent(prompt) {
            shared.notify(DashboardEvent::PromptsChanged);
        }
    });
}

/// What to keep of a sent prompt; nothing of a slash command.
fn recent(text: &str) -> Option<RecentPrompt> {
    let text = text.trim();
    if text.is_empty() || is_command(text) {
        return None;
    }
    let mut end = text.len().min(MAX_RECENT_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    Some(RecentPrompt {
        text: text[..end].to_owned(),
        truncated: end < text.len(),
    })
}

/// `/compact` or `/plugin:name args`, but not a path such as `/usr/bin/env`.
fn is_command(text: &str) -> bool {
    let word = text.split_whitespace().next().unwrap_or_default();
    word.strip_prefix('/').is_some_and(|name| {
        !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | ':' | '.'))
    })
}

/// Validates a new list and gives new prompts, which come with id 0, their id.
fn checked(
    mut wanted: Vec<SavedPrompt>,
    current: &[SavedPrompt],
) -> Result<Vec<SavedPrompt>, String> {
    if wanted.len() > MAX_SAVED_PROMPTS {
        return Err(format!("At most {MAX_SAVED_PROMPTS} prompts can be saved"));
    }
    let mut next_id = current
        .iter()
        .map(|prompt| prompt.id + 1)
        .fold(now_ms(), u64::max);
    let mut seen = Vec::new();
    for prompt in &mut wanted {
        prompt.label = prompt.label.trim().to_owned();
        if prompt.text.trim().is_empty() {
            return Err("A saved prompt needs some text".into());
        }
        if prompt.text.len() > MAX_SAVED_PROMPT_BYTES {
            return Err(format!(
                "A saved prompt can have at most {} KB",
                MAX_SAVED_PROMPT_BYTES >> 10
            ));
        }
        if prompt.label.chars().count() > MAX_PROMPT_LABEL {
            return Err(format!(
                "A label can have at most {MAX_PROMPT_LABEL} characters"
            ));
        }
        if prompt.label.chars().any(char::is_control) {
            return Err("A label must be a single line".into());
        }
        if prompt.id == 0 {
            prompt.id = next_id;
            next_id += 1;
        } else if seen.contains(&prompt.id) || current.iter().all(|known| known.id != prompt.id) {
            return Err("The list holds a prompt that is unknown or there twice".into());
        }
        seen.push(prompt.id);
    }
    Ok(wanted)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new(label: &str, text: &str) -> SavedPrompt {
        SavedPrompt {
            id: 0,
            label: label.into(),
            text: text.into(),
        }
    }

    #[test]
    fn slash_commands_are_not_kept() {
        for command in ["/compact", " /model opus\n", "/plugin:do-it now", "/clear"] {
            assert_eq!(recent(command), None, "{command}");
        }
        for prompt in ["/usr/bin/env is missing", "/ is full", "fix a/b", "-x"] {
            assert_eq!(recent(prompt).unwrap().text, prompt);
        }
        assert_eq!(recent(" \n"), None);
    }

    #[test]
    fn long_prompts_are_cut_between_characters() {
        let fits = "x".repeat(MAX_RECENT_BYTES);
        assert!(!recent(&fits).unwrap().truncated);
        let cut = recent(&format!("x{}", "\u{e9}".repeat(MAX_RECENT_BYTES))).unwrap();
        assert!(cut.truncated && cut.text.len() == MAX_RECENT_BYTES - 1);
    }

    #[test]
    fn recent_prompts_are_distinct_and_limited() {
        let dir = tempfile::tempdir().unwrap();
        let store = PromptStore::load(dir.path());
        for i in 0..25 {
            assert!(store.add_recent(recent(&format!("p{i}")).unwrap()));
        }
        assert!(!store.add_recent(recent("p24").unwrap()));
        assert!(store.add_recent(recent("p10").unwrap()));
        let kept = PromptStore::load(dir.path()).snapshot().recent;
        assert_eq!(kept, store.snapshot().recent);
        let texts: Vec<_> = kept.iter().map(|p| p.text.as_str()).collect();
        assert_eq!(texts[..3], ["p10", "p24", "p23"]);
        assert_eq!(texts.len(), MAX_RECENT);
        assert_eq!(texts.iter().filter(|t| **t == "p10").count(), 1);
    }

    #[test]
    fn lists_are_validated() {
        let old = [SavedPrompt {
            id: 7,
            ..new("", "a")
        }];
        let ok = checked(vec![new(" L ", "b"), old[0].clone(), new("", "c")], &old).unwrap();
        assert_eq!((ok[0].label.as_str(), ok[1].id), ("L", 7));
        assert!(ok[0].id > 7 && ok[2].id > ok[0].id);
        for bad in [
            vec![new("", " \n")],
            vec![new("", &"x".repeat(MAX_SAVED_PROMPT_BYTES + 1))],
            vec![new(&"x".repeat(MAX_PROMPT_LABEL + 1), "a")],
            vec![new("a\nb", "a")],
            vec![new("", "a"); MAX_SAVED_PROMPTS + 1],
            vec![old[0].clone(), old[0].clone()],
            vec![SavedPrompt {
                id: 8,
                ..new("", "a")
            }],
        ] {
            assert!(checked(bad, &old).is_err());
        }
    }

    #[test]
    fn an_unreadable_file_is_set_aside() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("prompts.json"), "{\"saved\": [").unwrap();
        let store = PromptStore::load(dir.path());
        assert_eq!(store.snapshot(), Prompts::default());
        store.add_recent(recent("a").unwrap());
        let aside = fs::read_to_string(dir.path().join("prompts.unreadable.json")).unwrap();
        assert_eq!(aside, "{\"saved\": [");
    }
}
