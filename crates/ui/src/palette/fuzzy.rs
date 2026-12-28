//! How well a name fits what was typed.

/// The score, and the characters that matched. Every word has to match; more is better.
pub fn score(text: &str, words: &str) -> Option<(i32, Vec<u32>)> {
    let text: Vec<char> = text.chars().collect();
    let mut total = 0;
    let mut marks = Vec::new();
    for word in words.split_whitespace() {
        let word: Vec<char> = word.chars().map(lower).collect();
        let (score, places) = one_word(&text, &word)?;
        total += score;
        marks.extend(places.into_iter().map(|at| at as u32));
    }
    marks.sort_unstable();
    marks.dedup();
    // Of two that fit alike, the shorter one is meant.
    Some((total - text.len().min(60) as i32 / 4, marks))
}

/// Whether each of `words` begins a word of the text.
pub fn has_words(text: &str, words: &str) -> bool {
    let text = text.to_lowercase();
    let mut words = words.split_whitespace();
    words.all(|word| {
        let word = word.to_lowercase();
        text.split_whitespace().any(|part| part.starts_with(&word))
    })
}

fn lower(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

/// Also at the hump of a `camelCase` name.
fn begins_word(text: &[char], at: usize) -> bool {
    let Some(before) = at.checked_sub(1).map(|before| text[before]) else {
        return true;
    };
    !before.is_alphanumeric() || before.is_lowercase() && text[at].is_uppercase()
}

fn one_word(text: &[char], word: &[char]) -> Option<(i32, Vec<usize>)> {
    let small: Vec<char> = text.iter().copied().map(lower).collect();
    let places = (0..small.len()).filter(|at| small[*at..].starts_with(word));
    let in_one = places.map(|at| {
        let score = match at {
            0 if small.len() == word.len() => 120,
            0 => 100,
            _ if begins_word(text, at) => 80,
            _ => 60,
        };
        (score, at)
    });
    // The first of the best ones.
    if let Some((score, at)) = in_one.rev().max_by_key(|(score, _)| *score) {
        return Some((score, (at..at + word.len()).collect()));
    }
    let places = scattered(text, &small, word)?;
    let spread = places.last()? - places.first()? + 1 - word.len();
    let starts = places.iter().filter(|at| begins_word(text, **at)).count();
    // Letters from all over a long text are chance.
    if spread > 3 * word.len() && starts < word.len() {
        return None;
    }
    let score = 20 + 25 * starts as i32 / word.len() as i32 - spread.min(20) as i32;
    Some((score, places))
}

/// The letters in this order: at the beginnings of words if that works out, else close together.
fn scattered(text: &[char], small: &[char], word: &[char]) -> Option<Vec<usize>> {
    let starts = (0..text.len()).filter(|at| begins_word(text, *at));
    let mut wanted = word.iter().peekable();
    let places: Vec<usize> = starts
        .filter(|at| wanted.next_if(|c| **c == small[*at]).is_some())
        .collect();
    if places.len() == word.len() {
        return Some(places);
    }
    let mut from = 0;
    for c in word {
        from += small[from..].iter().position(|t| t == c)? + 1;
    }
    let mut places = Vec::with_capacity(word.len());
    for c in word.iter().rev() {
        from = small[..from].iter().rposition(|t| t == c)?;
        places.push(from);
    }
    places.reverse();
    Some(places)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn best<'a>(names: &[&'a str], words: &str) -> Vec<&'a str> {
        let mut found: Vec<_> = names
            .iter()
            .filter_map(|name| Some((score(name, words)?.0, *name)))
            .collect();
        found.sort_by_key(|(score, _)| -score);
        found.into_iter().map(|(_, name)| name).collect()
    }

    #[test]
    fn the_best_comes_first() {
        let names = [
            "domain.rs",
            "my_main.rs",
            "main_loop.rs",
            "main",
            "m_a_i_n.rs",
            "nothing",
        ];
        assert_eq!(
            best(&names, "Main"),
            [
                "main",
                "main_loop.rs",
                "my_main.rs",
                "domain.rs",
                "m_a_i_n.rs"
            ]
        );
        assert_eq!(
            best(&["fileViewer.ts", "favour.ts"], "fv"),
            ["fileViewer.ts", "favour.ts"]
        );
    }

    #[test]
    fn words_and_marks() {
        let marks = |text, words| score(text, words).map(|(_, marks)| marks);
        assert_eq!(
            marks("Fix the cart", "cart fix"),
            Some(vec![0, 1, 2, 8, 9, 10, 11])
        );
        assert_eq!(marks("Fix the cart", "cart xyz"), None);
        assert_eq!(marks("source control", "sc"), Some(vec![0, 7]));
        assert_eq!(marks("\u{c4}rger", "\u{e4}r"), Some(vec![0, 1]));
        assert_eq!(marks("", "a"), None);
        assert_eq!(marks("a", ""), Some(vec![]));
        assert_eq!(marks("clean up all of the old receipts", "cart"), None);
    }
}
