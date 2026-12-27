//! Planning text can only produce drafts. Never interpret it as check commands,
//! existing card ids, permission changes or a request to start work.
use super::*;
use protocol::PlanMessage;

fn numbered(line: &str) -> Option<(usize, &str)> {
    let (n, rest) = line.split_once(['.', ')'])?;
    Some((n.trim().parse().ok()?, rest.trim()))
}

pub(super) fn parse(task: &BrainTask, reply: &PlanMessage) -> Result<Vec<BoardCard>, ApiFailure> {
    let mut cards = Vec::new();
    let mut numbers = HashMap::new();
    let lines: Vec<_> = reply
        .text
        .lines()
        .map(str::trim)
        .filter(|l| numbered(l).is_some() || ["- ", "* ", "• "].iter().any(|p| l.starts_with(*p)))
        .collect();
    let make = |title: &str, details: &str| {
        fresh(
            CardDraft {
                title: title.trim().chars().take(120).collect(),
                details: details.trim().chars().take(8000).collect(),
                ..Default::default()
            },
            Some(reply.id.clone()),
        )
    };
    for line in lines {
        let (n, text) = numbered(line).map_or(
            (None, line.trim_start_matches(['-', '*', '•', ' '])),
            |(n, t)| (Some(n), t),
        );
        if text.is_empty() {
            continue;
        }
        let parts = text.split('|').map(str::trim).collect::<Vec<_>>();
        let card = if let [name, title, details, deps] = parts.as_slice() {
            let mut card = make(title, details);
            let mut owners = task
                .members
                .iter()
                .filter(|m| m.name.eq_ignore_ascii_case(name.trim_matches('*')));
            if let Some(owner) = owners.next()
                && owners.next().is_none()
            {
                card.draft.session_id.clone_from(&owner.session_id);
            }
            if !matches!(*deps, "" | "-" | "—" | "none") {
                for dep in deps.split(',') {
                    let id = dep
                        .trim()
                        .parse::<usize>()
                        .ok()
                        .and_then(|num| numbers.get(&num))
                        .ok_or_else(|| {
                            bad_request(
                                "Use earlier card numbers for prerequisites in the proposal",
                            )
                        })?;
                    if !card.draft.depends_on.contains(id) {
                        card.draft.depends_on.push(id.clone())
                    }
                }
            }
            card
        } else {
            make(text, if text.chars().count() > 120 { text } else { "" })
        };
        if card.draft.title.is_empty() {
            return Err(bad_request("A proposed card is missing a title"));
        }
        if let Some(n) = n
            && numbers.insert(n, card.id.clone()).is_some()
        {
            return Err(bad_request("Ask for unique card numbers in this proposal"));
        }
        cards.push(card);
    }
    if cards.is_empty() {
        cards.push(make(
            reply
                .text
                .lines()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("Planning reply"),
            &reply.text,
        ));
    }
    Ok(cards)
}
