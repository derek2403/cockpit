//! How the two agents are told apart: a mark in a colour of its own, always beside the name
//! or with one for screen readers.

use leptos::prelude::*;
use protocol::Agent;

pub fn agent_name(agent: Agent) -> &'static str {
    match agent {
        Agent::Claude => "Claude",
        Agent::Codex => "Codex",
    }
}

#[component]
pub fn AgentMark(agent: Agent) -> impl IntoView {
    let (class, path) = match agent {
        Agent::Claude => (
            "agent-mark is-claude",
            "M8 2v12M2 8h12M3.8 3.8l8.400 8.400M12.200 3.800l-8.400 8.400",
        ),
        Agent::Codex => (
            "agent-mark is-codex",
            "M8 1.700l5.500 3.150v6.300L8 14.300l-5.500-3.150v-6.300zM5.800 6.200L7.600 8l-1.800 1.800M8.800 10h1.700",
        ),
    };
    view! {
        <svg class=class viewBox="0 0 16 16" width="16" height="16" aria-hidden="true" focusable="false">
            <path d=path />
        </svg>
    }
}
