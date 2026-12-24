//! Text formatting that depends on nothing but its arguments.

use protocol::UsageWindow;

const SECOND: u64 = 1_000;
const MINUTE: u64 = 60 * SECOND;
const HOUR: u64 = 60 * MINUTE;
const DAY: u64 = 24 * HOUR;

/// Compact age such as `now`, `5m`, `3h`, `2d`, `6w` or `1y`.
pub fn age(now_ms: u64, then_ms: u64) -> String {
    let elapsed = now_ms.saturating_sub(then_ms);
    match elapsed {
        e if e < MINUTE => "now".into(),
        e if e < HOUR => format!("{}m", e / MINUTE),
        e if e < DAY => format!("{}h", e / HOUR),
        e if e < 14 * DAY => format!("{}d", e / DAY),
        e if e < 365 * DAY => format!("{}w", e / (7 * DAY)),
        e => format!("{}y", e / (365 * DAY)),
    }
}

/// [`age`] in words, for tooltips and screen readers.
pub fn age_words(now_ms: u64, then_ms: u64) -> String {
    match age(now_ms, then_ms).as_str() {
        "now" => "just now".into(),
        short => format!("{short} ago"),
    }
}

/// Time left, with the two most significant units.
pub fn countdown(left_ms: u64) -> String {
    let (d, h, m, s) = (
        left_ms / DAY,
        left_ms % DAY / HOUR,
        left_ms % HOUR / MINUTE,
        left_ms % MINUTE / SECOND,
    );
    match (d, h, m) {
        (0, 0, 0) => format!("{s}s"),
        (0, 0, _) if m < 10 => format!("{m}m {s:02}s"),
        (0, 0, _) => format!("{m}m"),
        (0, _, _) => format!("{h}h {m:02}m"),
        _ => format!("{d}d {h}h"),
    }
}

pub fn duration(ms: u64) -> String {
    match ms {
        ms if ms < 10 * SECOND => format!("{:.1}s", ms as f64 / SECOND as f64),
        ms if ms < MINUTE => format!("{}s", ms / SECOND),
        ms if ms < HOUR => format!("{}m {:02}s", ms / MINUTE, ms % MINUTE / SECOND),
        ms => format!("{}h {:02}m", ms / HOUR, ms % HOUR / MINUTE),
    }
}

/// How long something has been running, in whole seconds so that it can tick.
pub fn elapsed(ms: u64) -> String {
    match ms {
        ms if ms < MINUTE => format!("{}s", ms / SECOND),
        ms if ms < HOUR => format!("{}m {:02}s", ms / MINUTE, ms % MINUTE / SECOND),
        ms => format!("{}h {:02}m", ms / HOUR, ms % HOUR / MINUTE),
    }
}

/// `claude-opus-5-6` as `Opus 5.6`, and an alias such as `opus` as `Opus`. Names that
/// are not Claude's stay as they are.
pub fn model_label(id: &str) -> String {
    let (name, large) = match id.strip_suffix("[1m]") {
        Some(name) => (name, " (1M)"),
        None => (id, ""),
    };
    // Cloud providers put a region and vendor in front, and a revision behind.
    let model = match name.find("claude-") {
        Some(at) => &name[at + "claude-".len()..],
        None if name.chars().all(|c| c.is_ascii_alphabetic()) => name,
        None => return id.to_owned(),
    };
    let model = model.split(['@', ':']).next().unwrap_or("");
    let (mut words, mut version) = (Vec::new(), Vec::new());
    for part in model.split('-').filter(|part| !part.is_empty()) {
        if part.bytes().all(|b| b.is_ascii_digit()) {
            // Longer numbers are release dates.
            if part.len() < 4 {
                version.push(part);
            }
        } else if part != "latest" && part != "v1" && part != "v2" {
            words.push(part);
        }
    }
    let Some((family, rest)) = words.split_first() else {
        return id.to_owned();
    };
    let mut label: String = family
        .chars()
        .take(1)
        .flat_map(char::to_uppercase)
        .collect();
    label.extend(family.chars().skip(1));
    if !version.is_empty() {
        label += " ";
        label += &version.join(".");
    }
    for word in rest {
        label += " ";
        label += word;
    }
    label + large
}

/// Token counts such as `950`, `84k` or `1.2M`.
pub fn tokens(count: u64) -> String {
    // Rounded first, so that 999,600 is `1M` and not `1000k`.
    let thousands = (count + 500) / 1_000;
    match count {
        0..1_000 => count.to_string(),
        _ if thousands < 1_000 => format!("{thousands}k"),
        _ => {
            let tenths = (count + 50_000) / 100_000;
            match tenths % 10 {
                0 => format!("{}M", tenths / 10),
                tenth => format!("{}.{tenth}M", tenths / 10),
            }
        }
    }
}

/// A file size such as `950 B`, `12 KB` or `3.4 GB`, counted like the Finder does.
pub fn size(bytes: u64) -> String {
    if bytes < 1_000 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1e3;
    let mut units = ["KB", "MB", "GB", "TB"].into_iter();
    let mut unit = units.next().unwrap_or_default();
    for next in units {
        if value < 999.5 {
            break;
        }
        (value, unit) = (value / 1e3, next);
    }
    if value < 9.95 {
        format!("{value:.1} {unit}")
    } else {
        format!("{value:.0} {unit}")
    }
}

pub fn plural(count: u32, noun: &str) -> String {
    if count == 1 {
        format!("1 {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Unknown,
    Normal,
    /// At 75% and above.
    High,
    /// At 90% and above.
    Critical,
    /// The window has rolled over since the last report.
    Reset,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Meter {
    pub level: Level,
    /// 0 to 100.
    pub fill: u32,
    pub value: String,
    pub reset: String,
    pub title: String,
}

pub fn meter(name: &str, window: Option<&UsageWindow>, now_ms: u64) -> Meter {
    let Some(window) = window else {
        return Meter {
            level: Level::Unknown,
            fill: 0,
            value: "\u{2013}".into(),
            reset: String::new(),
            title: format!("{name}: unknown until Claude next replies and reports it"),
        };
    };
    let left = window.resets_at_ms.map(|at| at.saturating_sub(now_ms));
    if left == Some(0) {
        return Meter {
            level: Level::Reset,
            fill: 0,
            value: "Reset".into(),
            reset: String::new(),
            title: format!("{name}: the window has reset; usage updates with the next reply"),
        };
    }
    let percent = window.used_percent.clamp(0.0, 999.0).round() as u32;
    let level = match percent {
        0..75 => Level::Normal,
        75..90 => Level::High,
        _ => Level::Critical,
    };
    let reset = left.map(countdown).unwrap_or_default();
    let title = if reset.is_empty() {
        format!("{name}: {percent}% used")
    } else {
        format!("{name}: {percent}% used, resets in {reset}")
    };
    Meter {
        level,
        fill: percent.min(100),
        value: format!("{percent}%"),
        reset,
        title,
    }
}

/// Removes terminal escape sequences and other control characters from tool output.
pub fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.next() {
                Some('[') => {
                    for c in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    while let Some(c) = chars.next() {
                        if c == '\u{7}' || (c == '\u{1b}' && chars.next_if_eq(&'\\').is_some()) {
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\r' if chars.peek() == Some(&'\n') => {}
            '\r' => out.push('\n'),
            '\n' | '\t' => out.push(c),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ages() {
        assert_eq!(age(10_000, 0), "now");
        assert_eq!(age(0, 10_000), "now");
        assert_eq!(age(5 * MINUTE, 0), "5m");
        assert_eq!(age(25 * HOUR, 0), "1d");
        assert_eq!(age(30 * DAY, 0), "4w");
        assert_eq!(age(800 * DAY, 0), "2y");
        assert_eq!(age_words(5 * MINUTE, 0), "5m ago");
    }

    #[test]
    fn countdowns() {
        assert_eq!(countdown(2 * HOUR + 14 * MINUTE + 59 * SECOND), "2h 14m");
        assert_eq!(countdown(3 * DAY + 4 * HOUR), "3d 4h");
        assert_eq!(countdown(9 * MINUTE + 5 * SECOND), "9m 05s");
        assert_eq!(countdown(45 * MINUTE), "45m");
        assert_eq!(countdown(7 * SECOND), "7s");
    }

    #[test]
    fn durations() {
        assert_eq!(duration(1_250), "1.2s");
        assert_eq!(duration(42_000), "42s");
        assert_eq!(duration(125_000), "2m 05s");
        assert_eq!(duration(HOUR + MINUTE), "1h 01m");
    }

    #[test]
    fn elapsed_times() {
        assert_eq!(elapsed(0), "0s");
        assert_eq!(elapsed(8_999), "8s");
        assert_eq!(elapsed(125_000), "2m 05s");
        assert_eq!(elapsed(HOUR + 12 * MINUTE), "1h 12m");
        assert_eq!(elapsed(26 * HOUR), "26h 00m");
    }

    #[test]
    fn token_counts() {
        for (count, text) in [
            (0, "0"),
            (950, "950"),
            (999, "999"),
            (1_000, "1k"),
            (84_321, "84k"),
            (200_000, "200k"),
            (999_499, "999k"),
            (999_600, "1M"),
            (1_000_000, "1M"),
            (1_234_567, "1.2M"),
        ] {
            assert_eq!(tokens(count), text);
        }
    }

    #[test]
    fn model_labels() {
        for (id, label) in [
            ("claude-opus-5-6", "Opus 5.6"),
            ("claude-haiku-5-5-20260101", "Haiku 5.5"),
            ("claude-fable-5", "Fable 5"),
            ("claude-3-5-sonnet-20241022", "Sonnet 3.5"),
            ("claude-3-5-sonnet-latest", "Sonnet 3.5"),
            ("claude-opus-5-6[1m]", "Opus 5.6 (1M)"),
            ("us.anthropic.claude-opus-5-6-20260101-v1:0", "Opus 5.6"),
            ("claude-opus-5@20260101", "Opus 5"),
            ("claude-opus-5-6-preview", "Opus 5.6 preview"),
            ("opus", "Opus"),
            ("sonnet[1m]", "Sonnet (1M)"),
            ("default", "Default"),
            ("<synthetic>", "<synthetic>"),
            ("glm-4.6", "glm-4.6"),
            ("claude-", "claude-"),
            ("", ""),
        ] {
            assert_eq!(model_label(id), label, "{id}");
        }
    }

    #[test]
    fn meter_levels() {
        let at = |p| {
            let w = UsageWindow {
                used_percent: p,
                resets_at_ms: Some(HOUR),
            };
            meter("5h", Some(&w), 0)
        };
        assert_eq!(at(74.4).level, Level::Normal);
        assert_eq!(at(74.6).level, Level::High);
        assert_eq!(at(89.4).level, Level::High);
        assert_eq!(at(90.0).level, Level::Critical);
        assert_eq!(at(130.0).fill, 100);
        assert_eq!(at(38.0).value, "38%");
        assert_eq!(at(38.0).reset, "1h 00m");
    }

    #[test]
    fn meter_unknown_and_reset() {
        let m = meter("5h", None, 0);
        assert_eq!((m.level, m.value.as_str()), (Level::Unknown, "\u{2013}"));
        let w = UsageWindow {
            used_percent: 95.0,
            resets_at_ms: Some(HOUR),
        };
        let m = meter("5h", Some(&w), HOUR);
        assert_eq!((m.level, m.fill), (Level::Reset, 0));
        assert!(!m.value.contains("95"));
        let w = UsageWindow {
            used_percent: 95.0,
            resets_at_ms: None,
        };
        assert_eq!(meter("5h", Some(&w), HOUR).title, "5h: 95% used");
    }

    #[test]
    fn ansi_is_removed() {
        assert_eq!(strip_ansi("\u{1b}[1;32mok\u{1b}[0m\r\ndone"), "ok\ndone");
        assert_eq!(strip_ansi("\u{1b}]0;title\u{7}x\u{1b}]8;;u\u{1b}\\y"), "xy");
        assert_eq!(strip_ansi("10%\r20%"), "10%\n20%");
        assert_eq!(
            strip_ansi("caf\u{e9}\t\u{1f600}\u{8}"),
            "caf\u{e9}\t\u{1f600}"
        );
    }

    #[test]
    fn sizes() {
        for (bytes, text) in [
            (0, "0 B"),
            (999, "999 B"),
            (1_000, "1.0 KB"),
            (12_345, "12 KB"),
            (999_900, "1.0 MB"),
            (3_400_000_000, "3.4 GB"),
        ] {
            assert_eq!(size(bytes), text);
        }
    }
}
