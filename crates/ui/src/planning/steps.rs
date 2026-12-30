//! The two halves of a task, one after the other, with how far each of them is.
use super::*;
use protocol::BrainProgress;

/// What is below the name of a step, and the class that colours it.
type Says = (String, &'static str);

fn plan_says(replying: bool, has_messages: bool, steps: u32) -> Says {
    match steps {
        _ if replying => ("Replying\u{2026}".into(), "is-working"),
        1.. => (crate::format::plural(steps, "step"), "is-done"),
        _ if has_messages => ("In progress".into(), ""),
        _ => ("Start here".into(), ""),
    }
}

fn run_says(progress: Option<&BrainProgress>) -> Says {
    let Some(p) = progress else {
        return ("No steps yet".into(), "");
    };
    if p.for_you > 0 {
        (format!("{} for you", p.for_you), "needs-you")
    } else if p.done == p.total {
        ("All done".into(), "is-done")
    } else if p.working > 0 {
        (crate::brain::steps_done(p), "is-working")
    } else if p.done == 0 {
        ("Ready to run".into(), "")
    } else {
        (crate::brain::steps_done(p), "")
    }
}

#[component]
pub(super) fn Steps(room: Room, done: Memo<bool>) -> impl IntoView {
    let tab = room.tab;
    let progress = Memo::new(move |_| room.cockpit.brain.progress(&room.id.get_value()));
    let says = move |which: Tab| match which {
        Tab::Summary => ("What was done".into(), "is-done"),
        Tab::Chat => plan_says(
            room.pending(),
            room.has_messages(),
            progress.with(|p| p.as_ref().map_or(0, |p| p.total)),
        ),
        Tab::Board => progress.with(|p| run_says(p.as_ref())),
    };
    let part = move |which: Tab| {
        let part = progress.with(|p| p.as_ref().map_or(0, |p| p.done * 100 / p.total.max(1)));
        format!("{}%", if which == Tab::Board { part } else { 100 })
    };
    let tabs = [
        (Tab::Summary, "", "Summary", NodeRef::<html::Button>::new()),
        (Tab::Chat, "1", "Plan", NodeRef::new()),
        (Tab::Board, "2", "Run", NodeRef::new()),
    ];
    let switch = move |event: leptos::ev::KeyboardEvent| {
        let shown = if done.get_untracked() {
            &tabs[..]
        } else {
            &tabs[1..]
        };
        let at = shown.iter().position(|t| t.0 == tab.get_untracked());
        let (at, last) = (at.unwrap_or_default(), shown.len() - 1);
        let next = match event.key().as_str() {
            "Home" => 0,
            "End" => last,
            "ArrowLeft" => at.checked_sub(1).unwrap_or(last),
            "ArrowRight" => (at + 1) % shown.len(),
            _ => return,
        };
        event.prevent_default();
        tab.set(shown[next].0);
        if let Some(button) = shown[next].3.get() {
            let _ = button.focus();
        }
    };
    view! {
        <div class="plan-tabs" role="tablist" on:keydown=switch aria-label="Task workspace">
            {tabs.map(|(which, number, name, node)| {
                let is_on = move || tab.get() == which;
                let is = move |class: &str| says(which).1 == class;
                view! {
                    {(which == Tab::Board).then(|| view! {
                        <i aria-hidden="true" class:is-done=move || says(Tab::Chat).1 == "is-done"></i>
                    })}
                    <button node_ref=node type="button" role="tab" hidden=move || which == Tab::Summary && !done.get()
                        tabindex=move || if is_on() {0} else {-1} aria-selected=move || is_on().to_string()
                        class:active=is_on class:is-done=move || is("is-done")
                        class:is-working=move || is("is-working") class:needs-you=move || is("needs-you")
                        on:click=move |_| tab.set(which)>
                        <span class="step-mark" style:--part=move || part(which)>
                            {move || if is("is-done") {
                                view! { <Icon glyph=Glyph::Check /> }.into_any()
                            } else {
                                view! { <span>{number}</span> }.into_any()
                            }}
                        </span>
                        <span class="step-words"><b>{name}</b><small>{move || says(which).0}</small></span>
                    </button>
                }
            }).collect_view()}
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_needs_the_user_comes_first() {
        let says = |done, working, for_you| {
            let id = String::new();
            let progress = BrainProgress {
                id,
                total: 4,
                done,
                working,
                for_you,
            };
            run_says(Some(&progress))
        };
        assert_eq!(says(0, 0, 0).0, "Ready to run");
        assert_eq!(says(1, 2, 0), ("1 of 4 done".into(), "is-working"));
        assert_eq!(says(1, 2, 1), ("1 for you".into(), "needs-you"));
        assert_eq!(says(4, 0, 0), ("All done".into(), "is-done"));
        assert_eq!(run_says(None).0, "No steps yet");
        assert_eq!(plan_says(false, true, 4), ("4 steps".into(), "is-done"));
        assert_eq!(plan_says(true, true, 4).1, "is-working");
    }
}
