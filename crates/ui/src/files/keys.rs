//! The keys of the Finder. They count only while the focus is in the section, and never
//! while somebody types in a field.

use leptos::prelude::*;
use protocol::FileKind;
use wasm_bindgen::JsCast;
use web_sys::{Element, HtmlElement, KeyboardEvent};

use super::items::parent;
use super::select::{Selection, Way};
use super::{Files, View};
use crate::dom::now_ms;

/// After this, typing starts a new name.
const TYPING_MS: u64 = 1_000;

/// The letters typed so far to find a name, and when the last one came.
pub type Typed = StoredValue<(String, u64)>;

pub fn on_key(files: Files, typed: Typed, event: &KeyboardEvent) {
    let target = event.target().and_then(|t| t.dyn_into::<Element>().ok());
    let is = |selector| {
        let target = target.as_ref();
        target.is_some_and(|t| t.matches(selector).unwrap_or_default())
    };
    let key = event.key();
    if event.is_composing() || is("input, textarea, select") {
        return;
    }
    // These press a button that has the focus.
    let presses = matches!(key.as_str(), " " | "Enter") && is("button, a, audio, video");
    if presses || files.asking.with_untracked(Option::is_some) {
        return;
    }
    let is_handled = if files.menu.with_untracked(Option::is_some) {
        step_menu(&key)
    } else if files.shown.with_untracked(Option::is_some) {
        let closes = key == " ";
        if closes {
            files.close_file();
        }
        closes
    } else if event.meta_key() || event.ctrl_key() {
        command(files, event, &key)
    } else {
        plain(files, typed, event, &key)
    };
    if is_handled {
        event.prevent_default();
    }
}

fn step_menu(key: &str) -> bool {
    let step = match key {
        "ArrowDown" => 1,
        "ArrowUp" => -1,
        _ => return false,
    };
    let Ok(all) = document().query_selector_all(".finder-menu button") else {
        return false;
    };
    let count = all.length() as i32;
    let focused = document().active_element();
    let at = (0..count).find(|&i| all.item(i as u32).as_ref() == focused.as_deref());
    let next = at.map_or(if step > 0 { 0 } else { count - 1 }, |at| {
        (at + step).rem_euclid(count.max(1))
    });
    let next = all.item(next as u32);
    if let Some(next) = next.and_then(|n| n.dyn_into::<HtmlElement>().ok()) {
        let _ = next.focus();
    }
    true
}

fn command(files: Files, event: &KeyboardEvent, key: &str) -> bool {
    let code = event.code();
    match (key.to_lowercase().as_str(), event.shift_key()) {
        _ if code == "Period" && event.shift_key() => {
            files.show_hidden(!files.hidden.get_untracked());
        }
        // With Option, the key is another character.
        _ if code == "KeyV" && event.alt_key() => files.paste(true),
        ("arrowdown" | "o", false) => files.open_chosen(),
        ("arrowup", false) => files.up(),
        ("[", false) => files.turn(Way::Back),
        ("]", false) => files.turn(Way::Forward),
        ("backspace" | "delete", false) => files.ask_trash(),
        ("a", false) => {
            let all = files.rows.with_untracked(|rows| {
                rows.iter()
                    .map(|item| item.path.clone())
                    .collect::<Vec<_>>()
            });
            files.picked.set(Selection::many(all));
        }
        ("c", false) => files.copy(),
        ("v", false) => files.paste(false),
        ("d", false) => files.duplicate(),
        _ => return false,
    }
    true
}

fn plain(files: Files, typed: Typed, event: &KeyboardEvent, key: &str) -> bool {
    match key {
        "ArrowDown" | "ArrowUp" | "ArrowLeft" | "ArrowRight" => step(files, key, event.shift_key()),
        "Enter" => files.start_rename(),
        " " => {
            let lead = files.picked.with_untracked(|picked| picked.lead.clone());
            let chosen = untrack(|| files.chosen());
            let looked_at = chosen
                .iter()
                .find(|item| Some(&item.path) == lead.as_ref())
                .or(chosen.first());
            if let Some(item) = looked_at.filter(|item| item.entry.kind == FileKind::File) {
                files.look(item.path.clone());
            }
        }
        _ if key.chars().count() == 1 && !event.alt_key() => find(files, typed, key),
        _ => return false,
    }
    true
}

/// Selects the first name that begins with what was typed, or else the next one after it.
fn find(files: Files, typed: Typed, key: &str) {
    let now = now_ms();
    typed.update_value(|(text, at)| {
        if now.saturating_sub(*at) > TYPING_MS {
            text.clear();
        }
        text.push_str(&key.to_lowercase());
        *at = now;
    });
    let text = typed.with_value(|(text, _)| text.clone());
    let found = files.rows.with_untracked(|rows| {
        let names = || {
            rows.iter()
                .map(|item| (item.entry.name.to_lowercase(), &item.path))
        };
        let begins = names().find(|(name, _)| name.starts_with(&text));
        let after = || names().filter(|(name, _)| *name > text).min();
        begins.or_else(after).map(|(_, path)| path.clone())
    });
    if let Some(path) = found {
        files.pick(&path);
    }
}

fn step(files: Files, key: &str, extends: bool) {
    let view = files.view.get_untracked();
    let rows = files.rows.get_untracked();
    let lead = files.picked.with_untracked(|picked| picked.lead.clone());
    let at = lead.and_then(|lead| rows.iter().position(|item| item.path == lead));
    let by = match (view, key) {
        (View::Icons, "ArrowRight") => 1,
        (View::Icons, "ArrowLeft") => -1,
        (View::Icons, "ArrowDown") => tiles_in_a_line(),
        (View::Icons, _) => -tiles_in_a_line(),
        (_, "ArrowDown") => 1,
        (_, "ArrowUp") => -1,
        (View::List, _) => return fold(files, at, key == "ArrowRight"),
        (View::Columns, _) => return change_column(files, key == "ArrowRight"),
    };
    let Some(last) = rows.len().checked_sub(1) else {
        return;
    };
    let next = match at {
        None if by > 0 => 0,
        None => last,
        Some(at) => match at as i64 + by {
            // No tile above or below.
            next if by.abs() > 1 && (next < 0 || next > last as i64) => at,
            next => next.clamp(0, last as i64) as usize,
        },
    };
    let path = rows[next].path.clone();
    if extends {
        files.picked.update(|picked| picked.extend(&rows, &path));
        files.reveal(&path);
    } else {
        files.pick(&path);
    }
}

fn tiles_in_a_line() -> i64 {
    let Ok(all) = document().query_selector_all(".finder-view .file") else {
        return 1;
    };
    let top = |i| {
        let tile = all.item(i)?.dyn_into::<HtmlElement>().ok()?;
        Some(tile.offset_top())
    };
    let first = top(0);
    let same = (0..all.length()).take_while(|&i| top(i) == first);
    same.count().max(1) as i64
}

fn fold(files: Files, at: Option<usize>, opens: bool) {
    let Some(item) = at.and_then(|at| files.rows.with_untracked(|rows| rows.get(at).cloned()))
    else {
        return;
    };
    let is_open = files
        .unfolded
        .with_untracked(|all| all.contains(&item.path));
    if item.entry.kind == FileKind::Folder && is_open != opens {
        files.fold(&item.path, opens);
    } else if !opens && item.depth > 0 {
        files.pick(parent(&item.path));
    }
}

fn change_column(files: Files, deeper: bool) {
    if deeper {
        let Some(folder) = untrack(|| files.picked_folder()) else {
            return;
        };
        if files
            .listings
            .with_untracked(|all| all.contains_key(&folder))
        {
            files.settle(&folder, Way::New);
            let first = files
                .rows
                .with_untracked(|rows| rows.first().map(|item| item.path.clone()));
            match first {
                Some(first) => files.pick(&first),
                None => files.picked.set(Selection::default()),
            }
        }
        return;
    }
    let here = files.here.get_untracked();
    if let Some(here) = here.filter(|here| files.root.get_untracked().as_ref() != Some(here)) {
        files.settle(parent(&here), Way::New);
        files.pick(&here);
    }
}
