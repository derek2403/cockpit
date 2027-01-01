//! When the user was away from this device. Told from the last time that the page was
//! visible, so that it does not matter how it went out of sight: hidden, closed, or with the
//! whole machine asleep.

const MINUTE: u64 = 60_000;
/// A shorter time away is not worth a word.
const AWAY: u64 = 10 * MINUTE;
/// How often a visible page writes down that it is.
const NOTE_EVERY: u64 = 15_000;
/// How long a summary that was not dismissed comes back after a reload.
const KEEP: u64 = 10 * MINUTE;
/// How long after the last key somebody is taken to be typing.
const TYPING: u64 = 3_000;

/// From when until when the user was away.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Period {
    pub since: u64,
    pub back: u64,
}

impl Period {
    /// Now that the page is visible, when it was so the last time before.
    pub fn ended(last: Option<u64>, now: u64) -> Option<Self> {
        let since = last?;
        (now.saturating_sub(since) >= AWAY).then_some(Self { since, back: now })
    }

    /// Together with an earlier one that the user was not told about.
    pub fn with(self, untold: Option<Self>) -> Self {
        let since = untold.map_or(self.since, |untold| untold.since.min(self.since));
        Self { since, ..self }
    }

    /// One that was found before the page was loaded again, and not dismissed.
    pub fn read(text: &str, now: u64) -> Option<Self> {
        let (since, back) = text.split_once('-')?;
        let (since, back) = (since.parse().ok()?, back.parse().ok()?);
        let is_recent = since < back && back <= now && now - back <= KEEP;
        is_recent.then_some(Self { since, back })
    }

    pub fn write(self) -> String {
        format!("{}-{}", self.since, self.back)
    }

    /// Such as `Away for 2 h 10 min`.
    pub fn words(self) -> String {
        let minutes = (self.back - self.since) / MINUTE;
        format!("Away for {}", protocol::span_words(minutes * MINUTE))
    }
}

/// Whether a visible page is to write down the time, which costs a little. Also if the clock
/// was set back.
pub fn is_due(last: Option<u64>, now: u64) -> bool {
    last.is_none_or(|last| last > now || now - last >= NOTE_EVERY)
}

pub fn is_typing(last_key: u64, now: u64) -> bool {
    now.saturating_sub(last_key) < TYPING
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_000 * MINUTE;

    #[test]
    fn only_a_long_time_counts_as_away() {
        let after = |ms| Period::ended(Some(NOW - ms), NOW);
        assert_eq!(after(0), None);
        assert_eq!(after(AWAY - 1), None);
        let since = NOW - AWAY;
        assert_eq!(after(AWAY), Some(Period { since, back: NOW }));
        // The first visit, and a clock that was set back.
        assert_eq!(Period::ended(None, NOW), None);
        assert_eq!(Period::ended(Some(NOW + 60 * MINUTE), NOW), None);
    }

    #[test]
    fn what_was_not_told_is_told_the_next_time() {
        let period = |since, back| Period { since, back };
        let second = period(200, 300);
        assert_eq!(second.with(Some(period(50, 190))), period(50, 300));
        assert_eq!(second.with(None), second);
    }

    #[test]
    fn a_reload_soon_after_finds_it_again() {
        let back = NOW - MINUTE;
        let since = back - 130 * MINUTE;
        let period = Period { since, back };
        assert_eq!(Period::read(&period.write(), NOW), Some(period));
        assert_eq!(Period::read(&period.write(), NOW + KEEP), None);
        // Before the clock was set back.
        assert_eq!(Period::read(&period.write(), back - 1), None);
        for broken in ["", "-", "5", "5-", "9-5", "a-b"] {
            assert_eq!(Period::read(broken, NOW), None, "{broken}");
        }
    }

    #[test]
    fn in_words() {
        let words = |ms| {
            let period = Period {
                since: NOW - ms,
                back: NOW,
            };
            period.words()
        };
        assert_eq!(words(130 * MINUTE + 20_000), "Away for 2 h 10 min");
        assert_eq!(words(10 * MINUTE + 59_000), "Away for 10 min");
    }

    #[test]
    fn a_visible_page_writes_now_and_then() {
        assert!(is_due(None, NOW));
        assert!(!is_due(Some(NOW - 1_000), NOW));
        assert!(is_due(Some(NOW - NOTE_EVERY), NOW));
        assert!(is_due(Some(NOW + 1), NOW));
        // Far more often than it takes to count as away.
        const { assert!(NOTE_EVERY * 4 < AWAY) };
    }

    #[test]
    fn typing_ends_a_moment_after_the_last_key() {
        assert!(is_typing(NOW, NOW));
        assert!(is_typing(NOW - TYPING + 1, NOW));
        assert!(!is_typing(NOW - TYPING, NOW));
        assert!(!is_typing(0, NOW));
    }
}
