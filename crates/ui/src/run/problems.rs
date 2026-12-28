//! Errors and warnings from the output of the commands, by file.

use leptos::prelude::*;
use protocol::{FixRequest, Problem, Severity};

use crate::files::use_files;
use crate::icons::{Glyph, Icon};
use crate::state::use_cockpit;

/// More would only slow the page down.
const MAX_SHOWN: usize = 200;

struct Group {
    path: String,
    problems: Vec<Problem>,
}

/// By file, in the order of the first problem of each. Errors come first.
fn grouped(problems: &[Problem]) -> Vec<Group> {
    let mut groups = Vec::<Group>::new();
    for problem in problems.iter().take(MAX_SHOWN) {
        match groups.iter_mut().find(|group| group.path == problem.path) {
            Some(group) => group.problems.push(problem.clone()),
            None => groups.push(Group {
                path: problem.path.clone(),
                problems: vec![problem.clone()],
            }),
        }
    }
    groups
}

/// The name of a file, and the folder that it is in.
fn parts(path: &str) -> (String, String) {
    match path.rsplit_once('/') {
        Some((folder, name)) => (name.to_owned(), folder.to_owned()),
        None => (path.to_owned(), String::new()),
    }
}

#[component]
pub fn Problems() -> impl IntoView {
    let cockpit = use_cockpit();
    let runs = cockpit.runs;
    let files = use_files();
    let all = Memo::new(move |_| runs.read(|page| page.problems.clone()));
    let row = move |problem: Problem| {
        let is_error = problem.severity == Severity::Error;
        let kind = if is_error { "Error" } else { "Warning" };
        let mut about = Vec::new();
        about.extend(problem.line.map(|line| format!("Line {line}")));
        about.extend(problem.code.clone());
        let about = about.join(" \u{b7} ");
        let line = problem.line.map(|line| line as usize);
        let (command, id) = (problem.command, problem.id);
        let words = view! {
            <span class="run-kind" class:is-error=is_error role="img" aria-label=kind title=kind>
                <Icon glyph=Glyph::Alert />
            </span>
            <span class="run-words">
                <span>{problem.message.clone()}</span>
                <small>{about}</small>
            </span>
        };
        view! {
            <li class="run-problem">
                {match problem.file {
                    Some(file) => view! {
                        <button type="button" class="run-place" title="Open the file here" on:click=move |_| files.open_at(file.clone(), line)>
                            {words}
                        </button>
                    }.into_any(),
                    None => view! { <div class="run-place">{words}</div> }.into_any(),
                }}
                <button type="button" class="button is-small" disabled=runs.busy
                    title="Puts a prompt about it into the prompt box"
                    aria-label=format!("Fix this: {}", problem.message)
                    on:click=move |_| runs.fix(cockpit, FixRequest::Problem { command, id })
                >"Fix this"</button>
            </li>
        }
    };
    let group = move |group: Group| {
        let (name, folder) = parts(&group.path);
        view! {
            <li>
                <p class="run-file" title=group.path.clone()>
                    <b>{name}</b>
                    <span>{folder}</span>
                    <span class="git-count">{group.problems.len()}</span>
                </p>
                <ul>{group.problems.into_iter().map(row).collect_view()}</ul>
            </li>
        }
    };
    let left_out = move || all.with(Vec::len).saturating_sub(MAX_SHOWN);
    view! {
        <ul class="run-problems">{move || all.with(|all| grouped(all)).into_iter().map(group).collect_view()}</ul>
        <Show when=move || { left_out() > 0 }>
            <p class="left-note">{move || format!("{} more are not shown.", left_out())}</p>
        </Show>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_keep_the_order() {
        let problem = |path: &str, id| Problem {
            path: path.into(),
            id,
            ..Default::default()
        };
        let all = [problem("b", 0), problem("a", 1), problem("b", 2)];
        let groups = grouped(&all);
        let shown: Vec<_> = groups
            .iter()
            .map(|g| (g.path.as_str(), g.problems.iter().map(|p| p.id).collect()))
            .collect();
        assert_eq!(shown, [("b", vec![0, 2]), ("a", vec![1])]);
        assert_eq!(parts("src/a/b.rs"), ("b.rs".into(), "src/a".into()));
    }
}
