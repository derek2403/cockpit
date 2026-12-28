//! What is between this branch and the remote: pull, push and fetch.

use leptos::prelude::*;
use protocol::Changes;

use super::branches::{fetch, pull};
use super::menu::Choice;
use super::{Doing, Review};
use crate::format::plural;
use crate::state::{Cockpit, use_cockpit};

/// What is left to do once everything is committed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Pull(u32),
    Push(u32),
    /// A push of a branch that the remote does not have yet, which it follows from then on.
    Publish,
}

impl Step {
    /// The remote rejects a push for as long as it has something that is not here.
    fn next(changes: &Changes) -> Option<Self> {
        // These come first, and have their own buttons.
        if changes.merging.is_some() || super::conflicts::is_apart(changes) {
            return None;
        }
        let push = &changes.push;
        if push.upstream.is_some() && push.behind > 0 {
            return Some(Self::Pull(push.behind));
        }
        Self::push_of(changes).filter(|step| *step != Self::Push(0))
    }

    fn push_of(changes: &Changes) -> Option<Self> {
        let push = &changes.push;
        push.remote.as_ref()?;
        changes.branch.as_ref()?;
        Some(match push.upstream {
            Some(_) => Self::Push(push.ahead),
            None => Self::Publish,
        })
    }

    /// How this branch would be pushed, if it can be.
    pub fn push(review: Review) -> Option<Self> {
        review.read(Self::push_of)
    }

    fn words(self) -> String {
        match self {
            Self::Pull(count) => format!("Pull {}", plural(count, "commit")),
            Self::Push(count) => format!("Push {}", plural(count, "commit")),
            Self::Publish => "Publish branch".into(),
        }
    }

    fn take(self, review: Review, cockpit: Cockpit) {
        match self {
            Self::Pull(_) => pull(review, cockpit),
            Self::Push(_) | Self::Publish => review.push(cockpit),
        }
    }
}

/// Where a push would go to.
fn target(changes: &Changes) -> String {
    let branch = changes.branch.clone().unwrap_or_default();
    let push = &changes.push;
    let there = match (&push.upstream, &push.remote) {
        (Some(there), _) => there.clone(),
        (None, Some(remote)) => format!("{remote}, as a new branch"),
        (None, None) => return "This repository has no remote named origin".into(),
    };
    let url = push.url.clone().unwrap_or_default();
    format!("{branch} \u{2192} {there}\n{url}")
        .trim_end()
        .to_owned()
}

/// The one button of the page while there is nothing to commit.
#[component]
pub fn NextStep(review: Review) -> impl IntoView {
    let cockpit = use_cockpit();
    let step = Memo::new(move |_| review.read(Step::next));
    let label = move |step: Step| match review.doing.get() {
        Some(doing @ (Doing::Pull | Doing::Push | Doing::Fetch)) => doing.words().to_owned(),
        _ => step.words(),
    };
    move || {
        step.get().map(|step| {
            view! {
                <div class="changes-foot">
                    <button
                        type="button"
                        class="button is-primary"
                        title=move || review.read(target)
                        disabled=move || !review.is_ready(cockpit)
                        on:click=move |_| step.take(review, cockpit)
                    >
                        {move || label(step)}
                    </button>
                </div>
            }
        })
    }
}

/// The same for the menu, where they can be had at any time.
pub fn choices(review: Review, cockpit: Cockpit) -> Vec<Choice> {
    let is_ready = review.is_ready(cockpit);
    let (has_remote, has_upstream, has_head) = review.read(|changes| {
        let push = &changes.push;
        let has_head = changes.head.is_some();
        (push.remote.is_some(), push.upstream.is_some(), has_head)
    });
    let push = Step::push(review).filter(|_| has_head);
    let choice = |name: &str, is_possible: bool, act: fn(Review, Cockpit)| Choice {
        name: name.to_owned(),
        is_possible: is_possible && is_ready,
        act: Callback::new(move |()| act(review, cockpit)),
    };
    let publish = push == Some(Step::Publish);
    vec![
        choice("Pull", has_upstream, pull),
        choice(
            if publish { "Publish branch" } else { "Push" },
            !matches!(push, None | Some(Step::Push(0))),
            |review, cockpit| review.push(cockpit),
        ),
        choice("Fetch", has_remote, fetch),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::PushState;

    #[test]
    fn what_comes_next() {
        let of = |remote: bool, upstream: bool, ahead, behind| {
            Step::next(&Changes {
                branch: Some("main".into()),
                push: PushState {
                    remote: remote.then(|| "origin".into()),
                    upstream: upstream.then(|| "origin/main".into()),
                    ahead,
                    behind,
                    ..PushState::default()
                },
                ..Changes::default()
            })
        };
        assert_eq!(of(true, true, 2, 0), Some(Step::Push(2)));
        assert_eq!(of(true, true, 2, 1), Some(Step::Pull(1)));
        assert_eq!(of(true, true, 0, 1), Some(Step::Pull(1)));
        assert_eq!(of(true, false, 0, 0), Some(Step::Publish));
        assert_eq!(of(true, true, 0, 0), None);
        assert_eq!(of(false, false, 0, 0), None);
    }
}
