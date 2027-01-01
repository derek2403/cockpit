//! Tells when a command in a terminal has come to an end, from the looks at what its shell
//! waits for. How it ended is not known: the shell does not say.

use tokio::time::{Duration, Instant};

/// Programs that do not come to an end by themselves, so that their end is no news: shells,
/// editors, the agents, what leads to another machine, pagers, and what watches or asks
/// until somebody leaves it. Those that also run scripts, such as `python`, are not here.
const NEVER: &[&str] = &[
    "zsh",
    "bash",
    "sh",
    "fish",
    "dash",
    "ksh",
    "tcsh",
    "csh",
    "nu",
    "login",
    "vim",
    "nvim",
    "vi",
    "view",
    "nano",
    "pico",
    "emacs",
    "hx",
    "micro",
    "claude",
    "codex",
    "ssh",
    "mosh",
    "mosh-client",
    "telnet",
    "sftp",
    "tmux",
    "screen",
    "zellij",
    "less",
    "more",
    "most",
    "man",
    "top",
    "htop",
    "btop",
    "watch",
    "tail",
    "lazygit",
    "tig",
    "fzf",
    "irb",
    "ghci",
    "ipython",
    "psql",
    "mysql",
    "sqlite3",
    "redis-cli",
];

/// Whether a program with this name is one of [`NEVER`].
pub(super) fn is_no_command(program: &str) -> bool {
    // A login shell has a dash before its name.
    let name = program.strip_prefix('-').unwrap_or(program);
    // Claude calls itself that on any system.
    let name = name.strip_suffix(".exe").unwrap_or(name);
    NEVER.contains(&name)
}

/// What a shell has waited for, and for how long in all.
#[derive(Debug, PartialEq)]
pub(super) struct Ended {
    /// Of several in a row, the one that took the longest.
    pub(super) program: String,
    pub(super) lasted: Duration,
}

/// The programs that the shell has waited for since it last had the terminal to itself. Only
/// what is needed at the end, as a loop can go on for days.
#[derive(Default)]
pub(super) struct Busy(Option<Span>);

struct Span {
    /// When the first was seen.
    since: Instant,
    /// The process group of the last one, its name, and when it was first seen.
    last: (i32, String, Instant),
    /// The one that took the longest of those before.
    longest: Option<(String, Duration)>,
}

impl Span {
    /// The name of the longest and how long it took, if the last one ended `at` this time.
    fn longest(self, at: Instant) -> (String, Duration) {
        let (_, name, began) = self.last;
        let lasted = at.saturating_duration_since(began);
        match self.longest {
            Some(before) if before.1 > lasted => before,
            _ => (name, lasted),
        }
    }
}

impl Busy {
    /// Takes note of what the shell waits for `at` this time: the group in the foreground
    /// and its name, or nothing. `is_there` tells whether a group still has processes.
    pub(super) fn look(
        &mut self,
        foreground: Option<(i32, Option<String>)>,
        at: Instant,
        is_there: impl Fn(i32) -> bool,
    ) -> Option<Ended> {
        let span = self.0.take();
        if let Some((group, name)) = foreground {
            let name = name.unwrap_or_default();
            self.0 = Some(match span {
                // It may have become another program, as a script does that ends with `exec`.
                Some(mut span) if span.last.0 == group => {
                    span.last.1 = name;
                    span
                }
                span => Span {
                    since: span.as_ref().map_or(at, |span| span.since),
                    longest: span.map(|span| span.longest(at)),
                    last: (group, name, at),
                },
            });
            return None;
        }
        // Put aside with Ctrl-Z, it has not ended.
        let span = span.filter(|span| !is_there(span.last.0))?;
        let lasted = at.saturating_duration_since(span.since);
        let (program, _) = span.longest(at);
        (!program.is_empty()).then_some(Ended { program, lasted })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(group: i32, name: &str) -> Option<(i32, Option<String>)> {
        Some((group, Some(name.to_owned())))
    }

    #[test]
    fn a_command_ends_when_the_shell_is_back() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let gone = |_| false;
        let mut busy = Busy::default();
        assert_eq!(busy.look(None, at(0), gone), None);
        assert_eq!(busy.look(named(7, "make"), at(1), gone), None);
        // Seen again and again while it prints.
        assert_eq!(busy.look(named(7, "make"), at(20), gone), None);
        let ended = busy.look(None, at(41), gone).unwrap();
        assert_eq!(
            (ended.program.as_str(), ended.lasted.as_secs()),
            ("make", 40)
        );
        // Only once.
        assert_eq!(busy.look(None, at(50), gone), None);
    }

    #[test]
    fn several_in_a_row_are_one_and_named_by_the_longest() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut busy = Busy::default();
        busy.look(named(7, "git"), at(0), |_| false);
        busy.look(named(8, "cargo"), at(2), |_| false);
        busy.look(named(9, "sh"), at(50), |_| false);
        // The script has become the program that it starts.
        busy.look(named(9, "rsync"), at(51), |_| false);
        let ended = busy.look(None, at(60), |_| false).unwrap();
        assert_eq!(
            (ended.program.as_str(), ended.lasted.as_secs()),
            ("cargo", 60)
        );
    }

    #[test]
    fn what_is_put_aside_has_not_ended() {
        let start = Instant::now();
        let mut busy = Busy::default();
        busy.look(named(7, "make"), start, |_| true);
        let later = start + Duration::from_secs(90);
        assert_eq!(busy.look(None, later, |group| group == 7), None);
        // Brought back, it counts from then.
        busy.look(named(7, "make"), later, |_| true);
        let end = later + Duration::from_secs(5);
        let ended = busy.look(None, end, |_| false).unwrap();
        assert_eq!(ended.lasted.as_secs(), 5);
        // One whose name cannot be told is not announced.
        busy.look(Some((9, None)), end, |_| false);
        assert_eq!(
            busy.look(None, end + Duration::from_secs(99), |_| false),
            None
        );
    }

    #[test]
    fn what_somebody_leaves_is_no_command() {
        for program in [
            "zsh",
            "-zsh",
            "vim",
            "claude",
            "claude.exe",
            "codex",
            "ssh",
            "less",
            "top",
        ] {
            assert!(is_no_command(program), "{program}");
        }
        for program in ["sleep", "cargo", "make", "python3", "node", "sudo", ""] {
            assert!(!is_no_command(program), "{program}");
        }
    }
}
