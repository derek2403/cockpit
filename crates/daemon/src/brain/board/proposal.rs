//! The steps in a lead's reply. They are drafts: never check commands, ids of existing
//! steps, permissions or a request to start work.
use super::*;

const MAX_STEPS: usize = 40;

fn numbered(line: &str) -> Option<(usize, &str)> {
    let (n, rest) = line.trim().split_once(['.', ')'])?;
    Some((n.trim().parse().ok()?, rest.trim()))
}

/// Lines such as `2. Backend | Title | What to do | 1`. Anything else is talk, so that a
/// list of remarks never becomes work.
pub(super) fn parse(task: &BrainTask, source: &str, text: &str) -> Result<Vec<BoardCard>, String> {
    let mut cards: Vec<BoardCard> = Vec::new();
    let mut numbers = HashMap::new();
    let mut waits = Vec::new();
    for (n, line) in text.lines().filter_map(numbered) {
        let parts: Vec<_> = line.split('|').map(str::trim).collect();
        let [name, title, details @ .., after] = parts.as_slice() else {
            continue;
        };
        let title = title.trim_matches('*').trim();
        if details.is_empty() || title.is_empty() {
            continue;
        }
        let name = name.trim_matches('*').trim();
        let mut owners = task
            .members
            .iter()
            .filter(|m| m.name.eq_ignore_ascii_case(name));
        // With two of the same name the user chooses.
        let owner = owners.next().filter(|_| owners.next().is_none());
        let card = fresh(
            CardDraft {
                title: title.chars().take(120).collect(),
                details: details.join(" | ").chars().take(8000).collect(),
                session_id: owner.map(|m| m.session_id.clone()).unwrap_or_default(),
                ..Default::default()
            },
            Some(source.to_owned()),
        );
        if numbers.insert(n, card.id.clone()).is_some() {
            return Err("Two steps have the same number.".into());
        }
        let after = after.split(|c: char| !c.is_ascii_digit());
        waits.push(after.filter_map(|n| n.parse().ok()).collect::<Vec<usize>>());
        cards.push(card);
    }
    if cards.is_empty() {
        return Err("The reply has no steps in it.".into());
    }
    if cards.len() > MAX_STEPS {
        return Err(format!("Ask for at most {MAX_STEPS} steps."));
    }
    for (card, after) in cards.iter_mut().zip(waits) {
        for n in after {
            let id = numbers
                .get(&n)
                .ok_or_else(|| format!("A step waits for step {n}, which does not exist."))?;
            if !card.draft.depends_on.contains(id) {
                card.draft.depends_on.push(id.clone());
            }
        }
    }
    validate_graph(&cards).map_err(|e| e.1)?;
    Ok(cards)
}

/// What the planning chat shows in place of those lines.
pub(super) fn list(task: &BrainTask, cards: &[BoardCard]) -> String {
    let mut lines = vec!["The steps are laid out under **Run**.\n".to_owned()];
    for (i, card) in cards.iter().enumerate() {
        let who = owner(task, card).map_or("no cluster yet", |m| m.name.as_str());
        lines.push(format!("{}. **{}** · {who}", i + 1, card.draft.title));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task() -> BrainTask {
        let member = |id: &str, name: &str| serde_json::json!({"session_id":id,"name":name,"agent":"claude","options":{}});
        serde_json::from_value(
            serde_json::json!({"id":"t","folder":"app","title":"T","goal":"",
            "done":false,"members":[member("a","Back end"),member("b","Web")]}),
        )
        .unwrap()
    }

    #[test]
    fn only_lines_with_all_fields_are_steps() {
        let text = "Here is the plan.\n\n## Risks\n- The power can fail.\n1. A remark\n\n\
            1. **back end** | **API** | Return a | b | none\n2) Web | Page | Use the API | 1\n\
            3. Nobody | Check | Try it | after 1, 2\n";
        let cards = parse(&task(), "m", text).unwrap();
        let titles: Vec<_> = cards.iter().map(|c| c.draft.title.as_str()).collect();
        assert_eq!(titles, ["API", "Page", "Check"]);
        assert_eq!(cards[0].draft.details, "Return a | b");
        let owners: Vec<_> = cards.iter().map(|c| c.draft.session_id.as_str()).collect();
        assert_eq!(owners, ["a", "b", ""]);
        assert!(cards[0].draft.depends_on.is_empty());
        assert_eq!(
            cards[2].draft.depends_on,
            [cards[0].id.clone(), cards[1].id.clone()]
        );
        assert!(cards.iter().all(|c| c.state == Draft));
        assert!(list(&task(), &cards).contains("3. **Check** · no cluster yet"));
    }

    #[test]
    fn a_plan_that_cannot_run_is_refused() {
        for text in [
            "- The Mac stays the main machine.\n- A power cut takes out both.",
            "1. Web | A | Do | 2",
            "1. Web | A | Do | 2\n2. Web | B | Do | 1",
            "1. Web | A | Do | -\n1. Web | B | Do | -",
        ] {
            assert!(parse(&task(), "m", text).is_err(), "{text}");
        }
    }
}
