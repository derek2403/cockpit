//! What *Merge branches* would do, shown before it is done: the work on every branch, what
//! keeps one out, and how git says the merges would go. Reading it changes nothing.
use super::*;
use crate::format::plural;
use protocol::{BrainAction, BranchReview, ClusterBranch, Forecast};

/// How a line about a branch is marked. The words say the same.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Tone {
    Good,
    Plain,
    Waits,
    Bad,
}

impl Tone {
    fn class(self) -> &'static str {
        match self {
            Tone::Good => "is-good",
            Tone::Plain => "",
            Tone::Waits => "is-waiting",
            Tone::Bad => "is-bad",
        }
    }

    fn glyph(self) -> Glyph {
        match self {
            Tone::Good => Glyph::Check,
            Tone::Plain => Glyph::Minus,
            Tone::Waits => Glyph::Clock,
            Tone::Bad => Glyph::Alert,
        }
    }
}

/// Such as "3 commits, 5 files, +120 −14".
fn work(cluster: &ClusterBranch) -> String {
    if cluster.ahead == 0 {
        return "No commits that the project lacks".into();
    }
    let more = if cluster.cut { " or more" } else { "" };
    format!(
        "{}, {}{more}, +{} \u{2212}{}",
        plural(cluster.ahead, "commit"),
        plural(cluster.file_count, "file"),
        cluster.added,
        cluster.removed
    )
}

fn listed(files: &[String]) -> String {
    match files {
        [] => String::new(),
        [one] => format!(" in {one}"),
        [first, rest @ ..] if rest.len() < 3 => format!(" in {first}, {}", rest.join(", ")),
        [first, second, rest @ ..] => format!(" in {first}, {second} and {} more", rest.len()),
    }
}

/// What keeps a branch out and how its merge would go, as `combine` decides it.
fn says(cluster: &ClusterBranch, into: &str) -> Vec<(Tone, String)> {
    let mut lines = Vec::new();
    if let Some(step) = &cluster.held_back {
        let line = format!("Held back: the step \u{201c}{step}\u{201d} is not finished.");
        lines.push((Tone::Waits, line));
    }
    if cluster.uncommitted > 0 {
        let files = plural(cluster.uncommitted, "file");
        let line = format!(
            "Not committed: {files} in its copy. The branch is left out until they are committed."
        );
        lines.push((Tone::Waits, line));
    }
    let forecast = match &cluster.forecast {
        Forecast::Clean => (Tone::Good, "Merges cleanly.".to_owned()),
        Forecast::Nothing if cluster.ahead == 0 => (
            Tone::Plain,
            format!("Nothing to merge: {into} has all of it."),
        ),
        Forecast::Nothing => (
            Tone::Plain,
            "Nothing left to merge: a branch before this one brings all of it.".to_owned(),
        ),
        Forecast::Conflicts { files } => (
            Tone::Bad,
            format!(
                "Does not fit{}: the same lines were changed in {into} or in a branch before this one. It is left as it is, and no file is touched. Ask its agent to merge {into} into its branch and settle the differences, then merge again.",
                listed(files)
            ),
        ),
        // Said above.
        Forecast::HeldBack => return lines,
        Forecast::NotCommitted if cluster.uncommitted > 0 => return lines,
        Forecast::NotCommitted => (
            Tone::Waits,
            "A merge or the like is not finished in its copy. The branch is left out until it is."
                .to_owned(),
        ),
        Forecast::Busy => (
            Tone::Waits,
            "A chat, a terminal or a step is at work in its copy. The branch is left out until it is done."
                .to_owned(),
        ),
        Forecast::Gone => (
            Tone::Bad,
            "Its copy or its branch is gone, so nothing of it can be merged.".to_owned(),
        ),
        Forecast::Unknown => (
            Tone::Plain,
            "Git could not try this merge. If it does not fit, it is left as it is.".to_owned(),
        ),
    };
    lines.push(forecast);
    lines
}

/// Whether pressing the button can bring anything into the project.
fn can_merge(review: &BranchReview) -> bool {
    let fits = |c: &ClusterBranch| matches!(c.forecast, Forecast::Clean | Forecast::Unknown);
    review.blocked.is_none() && review.clusters.iter().any(fits)
}

#[component]
fn Branch(br: BoardRoom, cluster: ClusterBranch, into: String) -> impl IntoView {
    let cockpit = br.room.cockpit;
    let lines = says(&cluster, &into);
    let place = (cluster.folder.clone(), cluster.session_id.clone());
    let show = move |_| {
        let (folder, session) = place.clone();
        br.reviewing.set(false);
        cockpit.brain.planning.set(false);
        cockpit.navigate(folder, Some(session), false);
        crate::left::show(cockpit, crate::left::Page::Git);
    };
    let has_work = cluster.ahead > 0;
    let beyond = cluster.file_count as usize - cluster.files.len().min(cluster.file_count as usize);
    let earlier = cluster.ahead as usize - cluster.commits.len().min(cluster.ahead as usize);
    let is_gone = cluster.forecast == Forecast::Gone;
    view! {
        <li>
            <div class="flow-review-name">
                <AgentMark agent=cluster.agent /><b>{cluster.name.clone()}</b>
                {(!cluster.branch.is_empty()).then(|| view! {
                    <span><Icon glyph=Glyph::Branch />{cluster.branch.clone()}</span>
                })}
            </div>
            {(!is_gone).then(|| view! {
                <div class="flow-review-work">
                    <span>{work(&cluster)}</span>
                    <button type="button" class="button is-small" on:click=show>"See changes"</button>
                </div>
            })}
            {lines.into_iter().map(|(tone, line)| view! {
                <p class=format!("flow-review-line {}", tone.class())><Icon glyph=tone.glyph() /><span>{line}</span></p>
            }).collect_view()}
            {has_work.then(|| view! {
                <details class="flow-review-more">
                    <summary><Icon glyph=Glyph::Chevron />"Commits and files"</summary>
                    <ul class="flow-review-commits">
                        {cluster.commits.iter().map(|commit| view! {
                            <li><code>{commit.id.clone()}</code><span>{commit.subject.clone()}</span></li>
                        }).collect_view()}
                        {(earlier > 0).then(|| view! { <li class="muted">{format!("and {earlier} before these")}</li> })}
                    </ul>
                    <ul class="flow-review-files">
                        {cluster.files.iter().map(|file| {
                            let lines = match (file.added, file.removed) {
                                (Some(added), Some(removed)) => view! {
                                    <span><ins>{format!("+{added}")}</ins>" "<del>{format!("\u{2212}{removed}")}</del></span>
                                }.into_any(),
                                _ => view! { <span>"not text"</span> }.into_any(),
                            };
                            view! { <li><code>{file.path.clone()}</code>{lines}</li> }
                        }).collect_view()}
                        {(beyond > 0).then(|| view! { <li class="muted">{format!("and {}", plural(beyond as u32, "more file"))}</li> })}
                    </ul>
                </details>
            })}
        </li>
    }
}

/// Shown over the steps before the branches are merged.
#[component]
pub(super) fn Review(br: BoardRoom) -> impl IntoView {
    let dialog = modal();
    let review = RwSignal::new(None::<Result<BranchReview, String>>);
    let stamp = StoredValue::new(0u32);
    let load = move || {
        stamp.update_value(|n| *n += 1);
        let asked = stamp.get_value();
        review.set(None);
        let settings = br.room.cockpit.settings.get_value();
        let path = format!("/api/brain/branches?id={}", encode(&br.room.id.get_value()));
        spawn_local(async move {
            // Git reads every branch, which takes a while in a large project.
            let result = api::exchange::<BranchReview>(&settings, "GET", &path, None, 120_000);
            let result = result.await;
            if stamp.try_get_value() != Some(asked) {
                return;
            }
            if let Err(e) = &result {
                br.room.cockpit.check(e);
            }
            review.set(Some(result.map_err(|e| e.message())));
        });
    };
    load();
    let merge = move |_| {
        if br.busy.get_untracked() {
            return;
        }
        br.busy.set(true);
        br.error.set(None);
        br.merged.set(None);
        let id = br.room.id.get_value();
        spawn_local(async move {
            let result = br.ask(BrainAction::Combine { id }).await;
            if br.busy.try_set(false).is_some() {
                return;
            }
            br.reviewing.set(false);
            match result {
                Ok(()) => br.merged.set(Some(
                    "Everything is merged. Look at it under Source control. Nothing is pushed."
                        .into(),
                )),
                Err(e) => br.error.set(Some(e.message())),
            }
        });
    };
    let ready = move || review.with(|r| matches!(r, Some(Ok(review)) if can_merge(review)));
    view! {
        <dialog class="dialog brain-dialog flow-review" node_ref=dialog aria-label="Merge branches"
            on:close=move |_| br.reviewing.set(false)
            on:cancel=move |e: web_sys::Event| if br.busy.get_untracked() { e.prevent_default() }>
            <div class="dialog-head"><h2>"Merge branches"</h2>
                <button type="button" class="icon-button" aria-label="Close" disabled=br.busy on:click=move |_| br.reviewing.set(false)><Icon glyph=Glyph::Close/></button>
            </div>
            <div class="brain-fields">
                {move || match review.get() {
                    None => view! { <p class="muted" role="status">"Reading the branches\u{2026}"</p> }.into_any(),
                    Some(Err(e)) => view! { <p class="error-box" role="alert">{e}</p> }.into_any(),
                    Some(Ok(review)) if review.clusters.is_empty() => view! {
                        <p>"No cluster has a branch of its own."</p>
                    }.into_any(),
                    Some(Ok(review)) => {
                        let into = review.into.clone();
                        let beyond = review.shared_count as usize - review.shared.len().min(review.shared_count as usize);
                        let none = !can_merge(&review) && review.blocked.is_none();
                        view! {
                            <p>{format!("The branches go into {into} one after the other, in this order. Nothing is changed before you press Merge branches.")}</p>
                            {review.blocked.clone().map(|why| view! { <p class="error-box" role="alert">{why}</p> })}
                            <ul class="flow-review-list">
                                {review.clusters.into_iter().map(|cluster| view! {
                                    <Branch br=br cluster=cluster into=into.clone() />
                                }).collect_view()}
                            </ul>
                            {(!review.shared.is_empty()).then(|| view! {
                                <section class="flow-review-shared">
                                    <h3>"Changed by more than one cluster"</h3>
                                    <ul>
                                        {review.shared.iter().map(|file| view! {
                                            <li><code>{file.path.clone()}</code><span>{file.clusters.join(", ")}</span></li>
                                        }).collect_view()}
                                        {(beyond > 0).then(|| view! { <li class="muted">{format!("and {}", plural(beyond as u32, "more file"))}</li> })}
                                    </ul>
                                    <p class="muted">"Git merges such a file by itself if the changes are in different places."</p>
                                </section>
                            })}
                            {review.no_forecast.clone().map(|why| view! { <p class="flow-review-line"><Icon glyph=Glyph::Alert /><span>{why}</span></p> })}
                            {none.then(|| view! { <p class="flow-review-line"><Icon glyph=Glyph::Minus /><span>"There is nothing that can be merged now."</span></p> })}
                            <p class="muted">"A branch that is left out or does not fit stays as it is. The others are merged, and each of them is then moved up to the result. Nothing is pushed, and the copies stay."</p>
                        }.into_any()
                    }
                }}
            </div>
            <div class="brain-buttons">
                <button type="button" class="button is-quiet flow-review-again" disabled=move || br.busy.get() || review.with(Option::is_none) on:click=move |_| load()>
                    <Icon glyph=Glyph::Restart />"Check again"
                </button>
                <button type="button" class="button" disabled=br.busy on:click=move |_| br.reviewing.set(false)>"Cancel"</button>
                <button type="button" class="button is-primary" disabled=move || br.busy.get() || !ready() on:click=merge>
                    {move || if br.busy.get() { "Merging\u{2026}" } else { "Merge branches" }}
                </button>
            </div>
        </dialog>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cluster(forecast: Forecast) -> ClusterBranch {
        ClusterBranch {
            name: "Web".into(),
            branch: "brain/web".into(),
            ahead: 3,
            file_count: 5,
            added: 120,
            removed: 14,
            forecast,
            ..Default::default()
        }
    }

    fn words(cluster: &ClusterBranch) -> Vec<String> {
        let lines = says(cluster, "main").into_iter();
        lines.map(|(_, line)| line).collect()
    }

    #[test]
    fn the_work_of_a_branch_in_one_line() {
        let mut web = cluster(Forecast::Clean);
        assert_eq!(work(&web), "3 commits, 5 files, +120 \u{2212}14");
        web.cut = true;
        web.ahead = 1;
        assert_eq!(work(&web), "1 commit, 5 files or more, +120 \u{2212}14");
        web.ahead = 0;
        assert_eq!(work(&web), "No commits that the project lacks");
    }

    #[test]
    fn every_branch_says_what_becomes_of_it() {
        assert_eq!(words(&cluster(Forecast::Clean)), ["Merges cleanly."]);
        let conflict = |files: &[&str]| Forecast::Conflicts {
            files: files.iter().map(|file| (*file).to_owned()).collect(),
        };
        let line = &says(&cluster(conflict(&["README.md"])), "main")[0];
        assert_eq!(line.0, Tone::Bad);
        let start = "Does not fit in README.md: the same lines were changed in main or in a branch";
        assert!(line.1.starts_with(start), "{}", line.1);
        assert!(line.1.contains("left as it is") && line.1.contains("no file is touched"));
        let many = words(&cluster(conflict(&["a", "b", "c", "d", "e"])));
        assert!(
            many[0].starts_with("Does not fit in a, b and 3 more: "),
            "{many:?}"
        );
        let few = words(&cluster(conflict(&["a", "b", "c"])));
        assert!(few[0].starts_with("Does not fit in a, b, c: "), "{few:?}");
        assert!(words(&cluster(conflict(&[])))[0].starts_with("Does not fit: the same"));

        // Each reason is said once, and all of them.
        let mut held = cluster(Forecast::HeldBack);
        held.held_back = Some("Write the API".into());
        held.uncommitted = 2;
        assert_eq!(
            words(&held),
            [
                "Held back: the step \u{201c}Write the API\u{201d} is not finished.",
                "Not committed: 2 files in its copy. The branch is left out until they are committed."
            ]
        );
        let mut open = cluster(Forecast::NotCommitted);
        open.uncommitted = 1;
        assert_eq!(words(&open).len(), 1);
        assert!(words(&open)[0].starts_with("Not committed: 1 file in its copy."));
        let unfinished = words(&cluster(Forecast::NotCommitted));
        assert!(unfinished[0].starts_with("A merge or the like"));
        for forecast in [Forecast::Busy, Forecast::Gone, Forecast::Unknown] {
            assert_eq!(words(&cluster(forecast)).len(), 1);
        }
        assert!(words(&cluster(Forecast::Nothing))[0].contains("a branch before this one"));
        let mut same = cluster(Forecast::Nothing);
        same.ahead = 0;
        assert_eq!(words(&same), ["Nothing to merge: main has all of it."]);
    }

    #[test]
    fn the_button_needs_something_to_merge() {
        let review = |forecasts: &[Forecast], blocked: Option<&str>| BranchReview {
            into: "main".into(),
            blocked: blocked.map(Into::into),
            clusters: forecasts.iter().cloned().map(cluster).collect(),
            ..Default::default()
        };
        assert!(can_merge(&review(
            &[Forecast::HeldBack, Forecast::Clean],
            None
        )));
        // Git may still be able to do what it could not try.
        assert!(can_merge(&review(&[Forecast::Unknown], None)));
        assert!(!can_merge(&review(&[Forecast::Clean], Some("Wait."))));
        let none = [
            Forecast::Nothing,
            Forecast::Busy,
            Forecast::Gone,
            Forecast::NotCommitted,
        ];
        assert!(!can_merge(&review(&none, None)));
        assert!(!can_merge(&review(&[], None)));
    }
}
