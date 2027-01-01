//! A merge or the like that stopped at conflicts: what is left to do at the top of the page, and
//! one file over the chat with both sides of each conflict.

use leptos::prelude::*;
use protocol::{
    BranchRequest, Changes, Conflict, ConflictRequest, Conflicted, Discarding, FinishRequest,
    MergeKind, Merging, Piece, Side, Solution, SolveRequest,
};
use wasm_bindgen_futures::spawn_local;

use super::discard::{Outcome, ask};
use super::{Doing, Opened, Review, folder_on_screen, path_in_words, url};
use crate::api::{self, Failure, REQUEST_TIMEOUT_MS};
use crate::composer::drafts;
use crate::format::plural;
use crate::highlight;
use crate::icons::{Glyph, Icon};
use crate::panel::{Side as Panel, use_side};
use crate::state::{Cockpit, use_cockpit};
use crate::tools::spelled_out;

/// What it is called, and how it goes on.
fn name_of(kind: MergeKind) -> (&'static str, &'static str) {
    match kind {
        MergeKind::Merge => ("merge", "Finish the merge"),
        MergeKind::Rebase => ("rebase", "Continue the rebase"),
        MergeKind::CherryPick => ("cherry-pick", "Finish the cherry-pick"),
        MergeKind::Revert => ("revert", "Finish the revert"),
        MergeKind::Patches => ("patches", "Go on with the patches"),
        MergeKind::Loose => ("conflicts", ""),
    }
}

fn title(kind: MergeKind) -> &'static str {
    match kind {
        MergeKind::Merge => "A merge is in progress",
        MergeKind::Rebase => "A rebase is in progress",
        MergeKind::CherryPick => "A cherry-pick is in progress",
        MergeKind::Revert => "A revert is in progress",
        MergeKind::Patches => "Patches are being applied",
        MergeKind::Loose => "Some files are in conflict",
    }
}

fn story(merging: &Merging) -> String {
    let (this, incoming) = (spelled_out(&merging.this), spelled_out(&merging.incoming));
    match merging.kind {
        MergeKind::Merge => format!("{incoming} comes into {this}."),
        MergeKind::Rebase => format!("Your commits are put on top of {incoming}. Now: {this}"),
        MergeKind::CherryPick => format!("A commit is copied to {this}: {incoming}"),
        MergeKind::Revert => format!("A commit on {this} is undone. {incoming}"),
        MergeKind::Patches => format!("They go on top of {this}."),
        MergeKind::Loose => "Changes that were put aside did not fit in everywhere.".into(),
    }
}

fn progress(merging: &Merging) -> String {
    let left = merging.files.len() as u32 + merging.elsewhere;
    match (left, merging.solved) {
        (0, 0) => "No file is in conflict.".into(),
        (0, _) => "All conflicts are solved.".into(),
        (left, 0) => format!("{} in conflict.", plural(left, "file")),
        (left, solved) => format!("{} in conflict, {solved} solved.", plural(left, "file")),
    }
}

fn prompt(merging: &Merging, only: Option<&str>) -> String {
    let files = merging.files.iter().map(|file| file.path.as_str());
    let files: Vec<_> = files
        .filter(|path| only.is_none_or(|only| only == *path))
        .collect();
    let what = match merging.kind {
        MergeKind::Merge => format!("A merge of {} into {}", merging.incoming, merging.this),
        MergeKind::Rebase => format!("A rebase onto {} ({})", merging.incoming, merging.this),
        MergeKind::CherryPick => format!("A cherry-pick of \"{}\"", merging.incoming),
        MergeKind::Revert => "A git revert".into(),
        MergeKind::Patches => "git am".into(),
        MergeKind::Loose => "Applying a stash".into(),
    };
    format!(
        "{what} stopped at conflicts in these files:\n\n- {}\n\nPlease solve them so that what \
         both sides wanted is kept, check that the result works, and tell me what you chose. Do \
         not commit or continue yet: I will look at it first.",
        files.join("\n- ")
    )
}

/// Puts a prompt into the box of the chat on screen, or of a new one. It is not sent.
fn hand_over(cockpit: Cockpit, side: Panel, text: String) {
    cockpit.sidebar_open.set(false);
    if let Some(chat) = side.chat.get_untracked() {
        chat.insert.set(Some(text));
        return;
    }
    let Some(folder) = untrack(|| folder_on_screen(cockpit)) else {
        return;
    };
    let before = cockpit.route.get_untracked();
    spawn_local(async move {
        let settings = cockpit.settings.try_get_value().unwrap_or_default();
        match api::new_session(&settings, &folder, cockpit.last_agent()).await {
            Ok(new) => {
                drafts::set(&folder, &new.session_id, &text);
                if cockpit.route.try_get_untracked() == Some(before) {
                    cockpit.navigate(folder, Some(new.session_id), false);
                }
            }
            Err(failure) => cockpit.check(&failure),
        }
    });
}

impl Review {
    pub(super) fn is_in_conflict(self, opened: &Opened) -> bool {
        opened.commit.is_none() && self.conflicted(&opened.path).is_some()
    }

    fn conflicted(self, path: &str) -> Option<Conflicted> {
        self.read(|changes| {
            let mut files = changes.merging.iter().flat_map(|merging| &merging.files);
            files.find(|file| file.path == path).cloned()
        })
    }

    /// Something else has to be finished before the next commit.
    pub(super) fn is_merging(self) -> bool {
        self.read(|changes| {
            let merging = changes.merging.as_ref();
            merging.is_some_and(|merging| merging.kind != MergeKind::Loose)
        })
    }

    fn solve(self, cockpit: Cockpit, file: &Conflicted, how: Solution) {
        if !untrack(|| self.is_ready(cockpit)) {
            return;
        }
        let path = file.path.clone();
        let wanted = SolveRequest {
            path: path.clone(),
            fingerprint: file.fingerprint.clone(),
            how,
        };
        self.act(
            cockpit,
            Doing::Solve,
            wanted,
            move |folder, done: Discarding| {
                self.done(cockpit, folder, &done, &[]);
                let is_shown = |open: &Option<Opened>| {
                    open.as_ref()
                        .is_some_and(|open| open.commit.is_none() && open.path == path)
                };
                let mut left = done.changes.merging.iter().flat_map(|m| &m.files);
                let next = left.next().map(|file| Opened {
                    commit: None,
                    path: file.path.clone(),
                });
                if self.open.with_untracked(is_shown) {
                    match next {
                        Some(next) => self.open.set(Some(next)),
                        None => self.back_to_page(cockpit),
                    }
                }
                let name = path_in_words(&path, "").1;
                (format!("Solved {name}."), done.changes)
            },
        );
    }

    pub(super) fn end(
        self,
        cockpit: Cockpit,
        merging: &Merging,
        stop: bool,
        anyway: Option<String>,
    ) {
        if !untrack(|| self.is_ready(cockpit)) {
            return;
        }
        let name = name_of(merging.kind).0;
        if stop
            && !ask(&format!(
                "Stop the {name}?\nThe files go back to how they were before it. Your own work \
                 on the conflicts is kept under Discarded changes."
            ))
        {
            return;
        }
        let wanted = FinishRequest {
            kind: merging.kind,
            head: untrack(|| self.read(|changes| changes.head.clone())),
            stop,
            anyway,
        };
        let doing = if stop { Doing::Stop } else { Doing::Finish };
        self.act(cockpit, doing, wanted, move |folder, done: Discarding| {
            self.done(cockpit, folder, &done, &[]);
            let words = match (&done.changes.merging, stop) {
                (_, true) => format!("Stopped the {name}."),
                (None, _) => format!("Finished the {name}."),
                (Some(_), _) => "The next commit has conflicts as well.".into(),
            };
            cockpit.refresh_folders();
            (words, done.changes)
        });
    }

    fn merge(self, cockpit: Cockpit) {
        if !untrack(|| self.is_ready(cockpit)) {
            return;
        }
        let shown = self.shown.with_untracked(|shown| shown.value.clone());
        let Some(shown) = shown else { return };
        let there = shown.push.upstream.unwrap_or_default();
        let here = shown.branch.clone().unwrap_or_default();
        if !ask(&format!(
            "Merge {there} into {here}?\nThis makes a commit that brings both together. If both \
             have changed the same lines, you choose here what stays."
        )) {
            return;
        }
        let wanted = BranchRequest {
            branch: shown.branch,
            name: String::new(),
            remote: None,
        };
        self.act(cockpit, Doing::Merge, wanted, move |_, changes: Changes| {
            let words = match changes.merging {
                Some(_) => "Some lines were changed on both sides. Choose what stays.".into(),
                None => format!("Merged {there}."),
            };
            (words, changes)
        });
    }
}

/// Both this branch and the one it follows have gone on, which a pull does not bring together.
#[component]
pub fn Apart(review: Review) -> impl IntoView {
    let cockpit = use_cockpit();
    let words = Memo::new(move |_| {
        review.read(|changes| {
            let there = changes
                .push
                .upstream
                .as_ref()
                .filter(|_| is_apart(changes))?;
            Some(format!(
                "New commits on both sides: {} here, {} in {there}.",
                changes.push.ahead, changes.push.behind
            ))
        })
    });
    let label = move || match review.doing.get() {
        Some(Doing::Merge) => Doing::Merge.words(),
        _ => "Merge\u{2026}",
    };
    move || {
        words.get().map(|words| {
            view! {
                <div class="merge-apart">
                    <p class="changes-note">{words}</p>
                    <button type="button" class="button" disabled=move || !review.is_ready(cockpit) on:click=move |_| review.merge(cockpit)>
                        {label}
                    </button>
                </div>
            }
        })
    }
}

pub fn is_apart(changes: &Changes) -> bool {
    let push = &changes.push;
    changes.can_discard && changes.merging.is_none() && push.ahead > 0 && push.behind > 0
}

/// What git waits for, at the top of the page.
#[component]
pub fn Unfinished(review: Review) -> impl IntoView {
    let cockpit = use_cockpit();
    let side = use_side();
    let merging = Memo::new(move |_| review.read(|changes| changes.merging.clone()));
    let is_ready = move || review.is_ready(cockpit);
    let row = move |path: String| {
        let (parents, name) = path_in_words(&path, &review.read(|c| c.within.clone()));
        let opened = Opened { commit: None, path };
        let shown = opened.clone();
        let is_shown = move || review.open.with(|open| open.as_ref() == Some(&shown));
        view! {
            <li>
                <div class="git-file" class:is-shown=is_shown>
                    <button type="button" class="git-open" on:click=move |_| review.open(cockpit, opened.clone())>
                        <b>{name}</b>
                        <span>{parents.trim_end_matches('/').to_owned()}</span>
                    </button>
                    <span class="git-mark is-D" role="img" aria-label="In conflict">"!"</span>
                </div>
            </li>
        }
    };
    let block = move |merging: Merging| {
        let (name, go_on) = name_of(merging.kind);
        let is_loose = merging.kind == MergeKind::Loose;
        let is_solved = merging.files.is_empty() && merging.elsewhere == 0;
        let has_files = !merging.files.is_empty();
        let elsewhere = (merging.elsewhere > 0).then(|| {
            format!(
                "{} in another part of the repository. Open its top folder to solve them all.",
                plural(merging.elsewhere, "file")
            )
        });
        let paths: Vec<String> = merging.files.iter().map(|file| file.path.clone()).collect();
        let shown = StoredValue::new(merging.clone());
        let finish = move |_| shown.with_value(|m| review.end(cockpit, m, false, None));
        let stop = move |_| shown.with_value(|m| review.end(cockpit, m, true, None));
        let hand = move |_| hand_over(cockpit, side, shown.with_value(|m| prompt(m, None)));
        let label = move || match review.doing.get() {
            Some(doing @ (Doing::Finish | Doing::Stop)) => doing.words(),
            _ => go_on,
        };
        view! {
            <section class="merge-box" class:is-waiting=!is_loose aria-label=title(merging.kind)>
                <h3><Icon glyph=Glyph::Alert />{title(merging.kind)}</h3>
                <p class="changes-note">{story(&merging)}</p>
                <p class="changes-note">{progress(&merging)}</p>
                {has_files.then(|| view! { <ul class="git-files">{paths.into_iter().map(row).collect_view()}</ul> })}
                {elsewhere.map(|words| view! { <p class="changes-note">{words}</p> })}
                <div class="merge-acts">
                    {(!is_loose).then(|| view! {
                        <button type="button" class="button is-primary" disabled=move || !is_solved || !is_ready() on:click=finish>{label}</button>
                    })}
                    {has_files.then(|| view! {
                        <button type="button" class="button" on:click=hand>"Ask the agent"</button>
                    })}
                    {(!is_loose).then(|| view! {
                        <button type="button" class="button is-quiet" disabled=move || !is_ready() on:click=stop>{format!("Stop the {name}\u{2026}")}</button>
                    })}
                </div>
            </section>
        }
    };
    move || merging.get().map(block)
}

/// Lines as text for the browser to parse, like in a diff.
fn lines_html(path: &str, lines: &[String], class: &str) -> String {
    let lang = highlight::file_language(path);
    let line = |line: &String| {
        let text = highlight::to_html(&lang, &spelled_out(line));
        format!("<span class=\"line {class}\">{text}\n</span>")
    };
    lines.iter().map(line).collect()
}

#[component]
fn OneSide(
    path: StoredValue<String>,
    name: &'static str,
    lines: Vec<String>,
    /// Both are taken with it as well.
    is_taken: Signal<bool>,
    is_left: Signal<bool>,
    take: Callback<()>,
) -> impl IntoView {
    let html = path.with_value(|path| lines_html(path, &lines, ""));
    let is_empty = lines.is_empty();
    let label = if name == "Incoming" {
        "Take incoming"
    } else {
        "Take this"
    };
    view! {
        <div class="conflict-side" class:is-taken=is_taken class:is-left=is_left>
            <div class="conflict-head">
                <strong>{name}</strong>
                <button type="button" class="button is-small" aria-pressed=move || is_taken.get().to_string() on:click=move |_| take.run(())>
                    {label}
                </button>
            </div>
            {if is_empty {
                view! { <p class="changes-note">"Nothing here: these lines are removed."</p> }.into_any()
            } else {
                view! { <pre class="diff" tabindex="0" role="region" aria-label=name><code inner_html=html></code></pre> }.into_any()
            }}
        </div>
    }
}

#[component]
fn OneConflict(
    path: StoredValue<String>,
    at: usize,
    total: usize,
    piece: Piece,
    choices: RwSignal<Vec<Option<Side>>>,
) -> impl IntoView {
    let choice = Memo::new(move |_| choices.with(|all| all.get(at).copied().flatten()));
    let take = move |side: Side| {
        Callback::new(move |()| {
            choices.update(|all| {
                if let Some(choice) = all.get_mut(at) {
                    *choice = Some(side);
                }
            })
        })
    };
    let taken = move |side: Side| {
        Signal::derive(move || choice.get().is_some_and(|c| c == side || c == Side::Both))
    };
    let left = move |other: Side| Signal::derive(move || choice.get() == Some(other));
    let around = |lines: &[String]| {
        let html = path.with_value(|path| lines_html(path, lines, "muted"));
        (!lines.is_empty()).then(|| view! { <pre class="diff"><code inner_html=html></code></pre> })
    };
    view! {
        <section class="conflict" aria-label=format!("Conflict {} of {total}", at + 1)>
            <div class="conflict-title">
                <h3>{format!("Conflict {} of {total}", at + 1)}<span class="muted">{format!(" \u{b7} line {}", piece.line)}</span></h3>
                <button type="button" class="button is-small" aria-pressed=move || (choice.get() == Some(Side::Both)).to_string() on:click=move |_| take(Side::Both).run(())>
                    "Take both"
                </button>
            </div>
            {around(&piece.before)}
            <div class="conflict-sides">
                <OneSide path=path name="This branch" lines=piece.this is_taken=taken(Side::This) is_left=left(Side::Incoming) take=take(Side::This) />
                <OneSide path=path name="Incoming" lines=piece.incoming is_taken=taken(Side::Incoming) is_left=left(Side::This) take=take(Side::Incoming) />
            </div>
            {around(&piece.after)}
        </section>
    }
}

/// For a file of which one side has to be taken as it is, or none.
#[component]
fn WholeFile(
    review: Review,
    file: Conflicted,
    note: &'static str,
    /// Somebody has already put it right by hand.
    is_edited: bool,
) -> impl IntoView {
    let cockpit = use_cockpit();
    let words = match (file.this, file.incoming) {
        (true, true) => note,
        (true, false) => "This branch has changed the file, and incoming has deleted it.",
        (false, true) => "This branch has deleted the file, and incoming has changed it.",
        (false, false) => "Both sides have deleted this file or given it another name.",
    };
    let label = |is_there: bool, name: &str| match is_there {
        true => format!("Take the file of {name}"),
        false => format!("Delete the file, as {name} does"),
    };
    let choices = match (file.this, file.incoming) {
        (false, false) => vec![(Side::This, "Delete the file".to_owned())],
        (this, incoming) => vec![
            (Side::This, label(this, "this branch")),
            (Side::Incoming, label(incoming, "incoming")),
        ],
    };
    let file = StoredValue::new(file);
    let edited = "Keep the file as it is now".to_owned();
    let edited = is_edited.then_some((Solution::AsItIs, edited));
    let choices = choices
        .into_iter()
        .map(|(side, label)| (Solution::File(side), label));
    let button = |(how, label): (Solution, String)| {
        view! {
            <button type="button" class="button" disabled=move || !review.is_ready(cockpit)
                on:click=move |_| file.with_value(|file| review.solve(cockpit, file, how.clone()))>{label}</button>
        }
    };
    view! {
        <div class="conflict-whole">
            <p>{words}</p>
            <div class="merge-acts">{edited.into_iter().chain(choices).map(button).collect_view()}</div>
        </div>
    }
}

/// One file in conflict, over the chat.
#[component]
pub fn ConflictView(review: Review, path: String) -> impl IntoView {
    let cockpit = use_cockpit();
    let side = use_side();
    let path = StoredValue::new(path);
    let file = Memo::new(move |_| path.with_value(|path| review.conflicted(path)));
    let merging = Memo::new(move |_| review.read(|changes| changes.merging.clone()));
    let conflict = RwSignal::new(None::<Result<Conflict, String>>);
    let choices = RwSignal::new(Vec::<Option<Side>>::new());
    let wanted = StoredValue::new(String::new());
    Effect::new(move || {
        let Some(file) = file.get() else { return };
        if wanted.get_value() == file.fingerprint {
            return;
        }
        wanted.set_value(file.fingerprint.clone());
        let Some(folder) = untrack(|| folder_on_screen(cockpit)) else {
            return;
        };
        let request = ConflictRequest { path: file.path };
        let json = serde_json::to_string(&request).ok();
        spawn_local(async move {
            let settings = cockpit.settings.try_get_value().unwrap_or_default();
            let url = url(&folder, "conflict");
            let result: Result<Conflict, _> =
                api::exchange(&settings, "POST", &url, json, REQUEST_TIMEOUT_MS).await;
            if wanted.try_get_value().as_ref() != Some(&file.fingerprint) {
                return;
            }
            let count = result.as_ref().map_or(0, |conflict| conflict.pieces.len());
            choices.try_set(vec![None; count]);
            if result.is_err() {
                wanted.set_value(String::new());
            }
            conflict.try_set(Some(result.map_err(|failure| match failure {
                Failure::Conflict => {
                    "It has just changed. Refresh to see what is there now.".into()
                }
                failure => failure.message(),
            })));
        });
    });
    let total = move || choices.with(Vec::len);
    let chosen = move || choices.with(|all| all.iter().flatten().count());
    let has_many = move || total() > 1;
    let take_all = move |side: Side| {
        move |_| choices.update(|all| all.iter_mut().for_each(|choice| *choice = Some(side)))
    };
    let solve = move |_| {
        let sides = choices.with_untracked(|all| all.iter().copied().collect::<Option<Vec<_>>>());
        let file = conflict.with_untracked(|shown| {
            let shown = shown.as_ref()?.as_ref().ok()?;
            Some((shown.file.clone(), shown.pieces.is_empty()))
        });
        let (Some(sides), Some((file, is_edited))) = (sides, file) else {
            return;
        };
        let how = match is_edited {
            true => Solution::AsItIs,
            false => Solution::Pieces(sides),
        };
        review.solve(cockpit, &file, how);
    };
    let hand = move |_| {
        let text = merging.with_untracked(|merging| {
            let merging = merging.as_ref()?;
            Some(path.with_value(|path| prompt(merging, Some(path))))
        });
        review.close();
        hand_over(cockpit, side, text.unwrap_or_default());
    };
    let body = move || {
        let shown = match conflict.get() {
            None => return view! { <p class="changes-note">"Loading\u{2026}"</p> }.into_any(),
            Some(Err(reason)) => {
                return view! { <p class="changes-note" role="alert">{reason}</p> }.into_any();
            }
            Some(Ok(shown)) => shown,
        };
        let is_one_sided = !(shown.file.this && shown.file.incoming);
        if is_one_sided || shown.whole_only {
            let note = "This file cannot be shown line by line, so take it from one side.";
            let is_edited = shown.edited;
            return view! { <WholeFile review=review file=shown.file note=note is_edited=is_edited /> }.into_any();
        }
        if shown.broken {
            let note = "The marks of the conflict in this file cannot be read. Take the whole file \
                        from one side, edit it, or ask the agent.";
            return view! { <WholeFile review=review file=shown.file note=note is_edited=false /> }
                .into_any();
        }
        if shown.pieces.is_empty() {
            return view! {
                <p class="changes-note">"No conflict is left in the text of this file. If it is as it should be, mark it as solved."</p>
            }
            .into_any();
        }
        let total = shown.pieces.len();
        let pieces = shown.pieces.into_iter().enumerate();
        view! {
            {shown.cut.then(|| view! { <p class="changes-note">"Too long to show all of it. What is left out is taken as well."</p> })}
            {pieces.map(|(at, piece)| view! { <OneConflict path=path at=at total=total piece=piece choices=choices /> }).collect_view()}
        }
        .into_any()
    };
    // With marks to choose from, or without any that are left.
    let can_mark = Memo::new(move |_| {
        conflict.with(|shown| {
            let shown = shown.as_ref().and_then(|shown| shown.as_ref().ok());
            shown.is_some_and(|shown| {
                shown.file.this && shown.file.incoming && !shown.whole_only && !shown.broken
            })
        })
    });
    let left = move || match (total(), chosen()) {
        (0, _) => String::new(),
        (total, chosen) => format!("{chosen} of {total} chosen"),
    };
    let label = move || match review.doing.get() {
        Some(Doing::Solve) => Doing::Solve.words(),
        _ => "Mark as solved",
    };
    let words = path.with_value(|path| path_in_words(path, ""));
    let names = move || {
        merging.get().map(|merging| {
            view! {
                <p class="conflict-names">
                    <span><b>"This branch: "</b>{spelled_out(&merging.this)}</span>
                    <span><b>"Incoming: "</b>{spelled_out(&merging.incoming)}</span>
                </p>
            }
        })
    };
    view! {
        <div class="file-view is-alone">
            <div class="file-head">
                <div class="file-title">
                    <h2>{words.1}</h2>
                    <p>{words.0.trim_end_matches('/').to_owned()}</p>
                </div>
                <crate::theme::WrapCode />
                <button type="button" class="icon-button" aria-label="Close the conflict" title="Close (Esc)" on:click=move |_| review.close()>
                    <Icon glyph=Glyph::Close />
                </button>
            </div>
            <div class="changes-outcome diff-outcome"><Outcome review=review /></div>
            <div class="file-body is-diff is-conflict">
                {names}
                <Show when=has_many>
                    <div class="conflict-all" role="group" aria-label="For all conflicts in this file">
                        <span class="muted">"The whole file:"</span>
                        <button type="button" class="button is-small" on:click=take_all(Side::This)>"Take this"</button>
                        <button type="button" class="button is-small" on:click=take_all(Side::Incoming)>"Take incoming"</button>
                        <button type="button" class="button is-small" on:click=take_all(Side::Both)>"Both"</button>
                    </div>
                </Show>
                {body}
            </div>
            <div class="conflict-foot">
                <span class="muted" role="status">{left}</span>
                <button type="button" class="button" on:click=hand>"Ask the agent"</button>
                <Show when=move || can_mark.get()>
                    <button type="button" class="button is-primary" disabled=move || chosen() < total() || !review.is_ready(cockpit) on:click=solve>{label}</button>
                </Show>
            </div>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn merging(left: usize, solved: u32) -> Merging {
        let file = Conflicted {
            path: "src/a.rs".into(),
            this: true,
            incoming: true,
            fingerprint: String::new(),
        };
        Merging {
            kind: MergeKind::Merge,
            this: "main".into(),
            incoming: "side".into(),
            files: vec![file; left],
            solved,
            elsewhere: 0,
        }
    }

    #[test]
    fn words() {
        assert_eq!(story(&merging(1, 0)), "side comes into main.");
        assert_eq!(progress(&merging(1, 0)), "1 file in conflict.");
        assert_eq!(progress(&merging(2, 1)), "2 files in conflict, 1 solved.");
        assert_eq!(progress(&merging(0, 1)), "All conflicts are solved.");
        let text = prompt(&merging(1, 0), None);
        assert!(text.starts_with("A merge of side into main stopped"));
        assert!(text.contains("- src/a.rs\n"));
    }
}
