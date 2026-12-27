//! What a folder or a chat is up to: a small creature runs while its agent works, and a flag
//! stands there from the end of the run until somebody has seen it.

use leptos::prelude::*;
use protocol::{Agent, RunFlag};

use crate::agent::agent_name;

/// On a grid of 16 by 16 pixels, with holes for the eyes.
const BODY: &str = "M4 5V3h2v2h4V3h2v2h1v7H3V5zM5 7v2h2V7zM9 7v2h2V7z";
/// Codex has a robot, with an antenna and eyes behind a visor.
const ROBOT: &str = "M7 2h2v1h4v9H3V3h4zM5 5v4h6V5zM6 6h1v2H6zM9 6h1v2H9z";
/// How far it is off the ground, and its feet. The first one is the pose at rest.
const POSES: [(u32, &str); 4] = [
    (0, "M4 12h2v2H4zM10 12h2v2h-2z"),
    (1, "M2 12h3v1H2zM10 12h2v3h-2z"),
    (3, "M4 12h2v1H4zM10 12h2v1h-2z"),
    (1, "M4 12h2v3H4zM11 12h3v1h-3z"),
];

/// All poses side by side. The stylesheet moves them past a window of one pose, which the
/// browser can do without painting anything again.
#[component]
pub fn Mascot(#[prop(into)] agent: Signal<Agent>) -> impl IntoView {
    let body = move || match agent.get() {
        Agent::Claude => BODY,
        Agent::Codex => ROBOT,
    };
    let poses = POSES.iter().zip(0..).map(|((height, feet), nth)| {
        let place = format!("translate({} {})", nth * 16, 1 - *height as i32);
        view! { <path transform=place d=move || format!("{}{feet}", body()) /> }
    });
    view! {
        <span class="mascot" class:is-codex=move || agent.get() == Agent::Codex aria-hidden="true">
            <svg viewBox="0 0 64 16" width="64" height="16" focusable="false">{poses.collect_view()}</svg>
        </span>
    }
}

/// Notched after a failure, so that it does not depend on the colour alone.
#[component]
pub fn Flag(flag: RunFlag) -> impl IntoView {
    let (class, cloth) = match flag {
        RunFlag::Finished => ("run-flag", "M5 2h8v6H5z"),
        RunFlag::Failed => ("run-flag is-failed", "M5 2h8l-3 3 3 3H5z"),
    };
    view! {
        <svg class=class viewBox="0 0 16 16" width="16" height="16" aria-hidden="true" focusable="false">
            <path class="run-flag-pole" d="M3 2h2v12H3z" />
            <path d=cloth />
        </svg>
    }
}

pub fn flag_word(flag: RunFlag) -> &'static str {
    match flag {
        RunFlag::Finished => "finished",
        RunFlag::Failed => "failed",
    }
}

#[component]
pub fn RunMark(
    /// One creature for each agent at work.
    #[prop(into)]
    working: Signal<Vec<Agent>>,
    #[prop(into)] flag: Signal<Option<RunFlag>>,
) -> impl IntoView {
    let is_at_work = move |agent| working.with(|working| working.contains(&agent));
    // While Claude works again, an earlier end is no news.
    let flag = Memo::new(move |_| flag.get().filter(|_| working.with(Vec::is_empty)));
    view! {
        <span class="marks">
            {[Agent::Claude, Agent::Codex].map(|agent| view! {
                <Show when=move || is_at_work(agent)>
                    <span class="mark" title=format!("{} is working here", agent_name(agent))>
                        <Mascot agent=agent /><span class="visually-hidden">{agent_name(agent)}" is working"</span>
                    </span>
                </Show>
            })}
        </span>
        {move || flag.get().map(|flag| {
            let title = match flag {
                RunFlag::Finished => "A run has finished here",
                RunFlag::Failed => "A run ended here with an error",
            };
            view! {
                <span class="mark" title=title>
                    <Flag flag=flag /><span class="visually-hidden">{flag_word(flag)}</span>
                </span>
            }
        })}
    }
}
