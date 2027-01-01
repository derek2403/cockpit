//! What stopped a commit because it looks like a secret: the places, and the two ways on.

use leptos::prelude::*;
use protocol::{SecretFinding, SecretsFound};

use super::{Doing, Opened, Review, path_in_words};
use crate::format::plural;
use crate::icons::{Glyph, Icon};
use crate::state::{Cockpit, use_cockpit};

#[derive(Debug, Clone, PartialEq)]
pub struct Stopped {
    pub found: SecretsFound,
    /// A commit, or the end of a merge.
    pub doing: Doing,
}

impl Review {
    /// Once more, now that the user has read what was found.
    fn go_on_anyway(self, cockpit: Cockpit, stopped: &Stopped) {
        let anyway = Some(stopped.found.seen.clone());
        if stopped.doing != Doing::Finish {
            return self.commit(cockpit, self.then_push.get_value(), anyway);
        }
        let merging = untrack(|| self.read(|changes| changes.merging.clone()));
        if let Some(merging) = merging {
            self.end(cockpit, &merging, false, anyway);
        }
    }
}

/// After a commit: the files that the check did not look into.
pub fn unchecked(paths: &[String]) -> Option<String> {
    let first: Vec<String> = paths
        .iter()
        .take(3)
        .map(|path| path_in_words(path, "").1)
        .collect();
    let rest = paths.len().saturating_sub(first.len());
    let rest = match rest {
        0 => String::new(),
        n => format!(" and {n} more"),
    };
    let first = first.join(", ");
    (!paths.is_empty())
        .then(|| format!("Not checked for secrets, as binary or very large: {first}{rest}"))
}

#[component]
pub fn Found(review: Review, stopped: Stopped) -> impl IntoView {
    let cockpit = use_cockpit();
    let (title, hint, go_on) = if stopped.doing == Doing::Finish {
        (
            "Not finished: this seems to hold secrets",
            "Take them out of the files and stage them again, then finish.",
            "Finish anyway",
        )
    } else {
        (
            "Not committed: this seems to hold secrets",
            "Take them out of the files, or unstage the files, then commit again.",
            "Commit anyway",
        )
    };
    let more = stopped.found.more;
    let findings = stopped.found.findings.clone();
    let row = move |finding: SecretFinding| {
        let (parents, name) = path_in_words(&finding.path, "");
        let line = finding.line.map(|line| format!(":{line}"));
        let what = finding.what();
        let path = finding.path;
        // One in a conflict that is solved has no diff to show.
        let can_show =
            untrack(|| review.read(|changes| changes.files.iter().any(|file| file.path == path)));
        let show = move |_| {
            review.open.set(Some(Opened {
                commit: None,
                path: path.clone(),
            }));
        };
        let words = view! {
            <span class="secrets-place"><span class="secrets-path">{parents}</span>{name}{line}</span>
            <span>{what}</span>
        };
        view! {
            <li>
                {if can_show {
                    view! { <button type="button" title="Show the changes of this file" on:click=show>{words}</button> }.into_any()
                } else {
                    words.into_any()
                }}
            </li>
        }
    };
    let is_possible = move || match stopped.doing {
        Doing::Finish => review.is_ready(cockpit),
        _ => review.can_commit(cockpit) && review.has_message(cockpit),
    };
    let stopped = StoredValue::new(stopped);
    let anyway = move |_| stopped.with_value(|stopped| review.go_on_anyway(cockpit, stopped));
    view! {
        <div class="secrets-found" role="alert">
            <p class="secrets-title"><Icon glyph=Glyph::Alert /><b>{title}</b></p>
            <ul tabindex="0" aria-label="What was found">
                {findings.into_iter().map(row).collect_view()}
                {(more > 0).then(|| view! { <li>{format!("and {} more", plural(more, "place"))}</li> })}
            </ul>
            <p>{hint}</p>
            <div class="secrets-ways">
                <button type="button" class="button is-small" disabled=move || !is_possible() on:click=anyway>{go_on}</button>
                <button type="button" class="button is-small is-quiet" on:click=move |_| review.stopped.set(None)>"Close"</button>
            </div>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_was_not_checked() {
        let paths =
            |count: usize| -> Vec<String> { (0..count).map(|n| format!("img/{n}.png")).collect() };
        assert_eq!(unchecked(&[]), None);
        assert!(unchecked(&paths(2)).unwrap().ends_with(": 0.png, 1.png"));
        assert!(unchecked(&paths(5)).unwrap().ends_with("2.png and 2 more"));
    }
}
