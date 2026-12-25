//! When a line of a crontab is due next, in the time zone of this Mac.

use std::mem::MaybeUninit;

/// Years to look ahead: `0 0 29 2 *` can be eight years away.
const YEARS: i32 = 9;

/// The five fields, each as a set of bits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cron {
    minutes: u64,
    hours: u64,
    days: u64,
    months: u64,
    /// 0 is Sunday.
    weekdays: u64,
    /// With both days restricted, either is enough, as cron has it.
    either_day: bool,
}

impl Cron {
    pub fn parse(line: &str) -> Result<Self, String> {
        let line = match line.trim() {
            "@hourly" => "0 * * * *",
            "@daily" | "@midnight" => "0 0 * * *",
            "@weekly" => "0 0 * * 0",
            "@monthly" => "0 0 1 * *",
            other => other,
        };
        let fields: Vec<&str> = line.split_whitespace().collect();
        let [minutes, hours, days, months, weekdays] = fields[..] else {
            return Err(
                "A cron line has five fields: minute, hour, day of the month, month and weekday"
                    .into(),
            );
        };
        let mut week = field(weekdays, 0, 7, &WEEKDAYS)?;
        // Sunday is both 0 and 7.
        week = (week | week >> 7) & 0x7f;
        Ok(Self {
            minutes: field(minutes, 0, 59, &[])?,
            hours: field(hours, 0, 23, &[])?,
            days: field(days, 1, 31, &[])?,
            months: field(months, 1, 12, &MONTHS)?,
            weekdays: week,
            either_day: !days.starts_with('*') && !weekdays.starts_with('*'),
        })
    }

    /// The first time after this one, or `None` if the date does not exist.
    pub fn next(&self, after_ms: u64) -> Option<u64> {
        let now = local((after_ms / 1000) as i64)?;
        let has = |set: u64, n: i32| set >> n & 1 == 1;
        for offset in 0..366 * YEARS {
            // Noon exists on every day, whatever the clocks do.
            let noon = local(moment(&now, offset, 12, 0)?)?;
            let (day, week) = (
                has(self.days, noon.tm_mday),
                has(self.weekdays, noon.tm_wday),
            );
            let fits = if self.either_day {
                day || week
            } else {
                day && week
            };
            if !fits || !has(self.months, noon.tm_mon + 1) {
                continue;
            }
            for hour in (0..24).filter(|&hour| has(self.hours, hour)) {
                for minute in (0..60).filter(|&minute| has(self.minutes, minute)) {
                    // A time that the clocks skip becomes the one an hour later.
                    let at = moment(&noon, 0, hour, minute)? as u64 * 1000;
                    if at > after_ms {
                        return Some(at);
                    }
                }
            }
        }
        None
    }
}

const MONTHS: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];
const WEEKDAYS: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];

/// `*`, `5`, `1-5`, `*/15`, `9-17/2` and lists of these. `names` stand for the numbers from
/// `min` on.
fn field(text: &str, min: u32, max: u32, names: &[&str]) -> Result<u64, String> {
    let wrong = || format!("\u{201c}{text}\u{201d} is not a valid part of a cron line");
    let number = |text: &str| {
        let named = names.iter().position(|n| text.eq_ignore_ascii_case(n));
        let n = match named {
            Some(at) => min + at as u32,
            None if text.bytes().all(|b| b.is_ascii_digit()) => {
                text.parse().map_err(|_| wrong())?
            }
            None => return Err(wrong()),
        };
        (min..=max).contains(&n).then_some(n).ok_or_else(wrong)
    };
    let mut set = 0;
    for part in text.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((range, step)) => (range, Some(step.parse::<u32>().map_err(|_| wrong())?)),
            None => (part, None),
        };
        let (from, to) = match range.split_once('-') {
            _ if range == "*" => (min, max),
            Some((from, to)) => (number(from)?, number(to)?),
            // `5/10` goes on to the end.
            None if step.is_some() => (number(range)?, max),
            None => (number(range)?, number(range)?),
        };
        let step = step.unwrap_or(1);
        if from > to || step == 0 {
            return Err(wrong());
        }
        for n in (from..=to).step_by(step as usize) {
            set |= 1 << n;
        }
    }
    Ok(set)
}

pub(crate) fn local(seconds: i64) -> Option<libc::tm> {
    let mut tm = MaybeUninit::<libc::tm>::uninit();
    // SAFETY: both pointers are valid for the call, and `tm` is read only if it was filled.
    unsafe {
        let filled = libc::localtime_r(&seconds, tm.as_mut_ptr());
        (!filled.is_null()).then(|| tm.assume_init())
    }
}

/// Some days after that of `day`, at this time of the clock, in seconds.
fn moment(day: &libc::tm, days: i32, hour: i32, minute: i32) -> Option<i64> {
    let mut tm = *day;
    tm.tm_mday += days;
    tm.tm_hour = hour;
    tm.tm_min = minute;
    tm.tm_sec = 0;
    tm.tm_isdst = -1;
    // SAFETY: `tm` is valid and mktime puts its fields in order.
    let seconds = unsafe { libc::mktime(&mut tm) };
    (seconds >= 0).then_some(seconds)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(year: i32, month: i32, day: i32, hour: i32, minute: i32) -> u64 {
        let mut tm = local(0).unwrap();
        tm.tm_year = year - 1900;
        tm.tm_mon = month - 1;
        tm.tm_mday = day;
        moment(&tm, 0, hour, minute).unwrap() as u64 * 1000
    }

    #[test]
    fn next_times() {
        // A Friday.
        let now = at(2026, 12, 25, 22, 10) + 30_000;
        for (line, next) in [
            ("* * * * *", at(2026, 12, 25, 22, 11)),
            ("*/15 * * * *", at(2026, 12, 25, 22, 15)),
            ("10 22 * * *", at(2026, 12, 26, 22, 10)),
            ("0 9 * * *", at(2026, 12, 26, 9, 0)),
            ("0 9 * * 1-5", at(2026, 12, 28, 9, 0)),
            ("0 9 * * mon-fri", at(2026, 12, 28, 9, 0)),
            ("30 8,18 * * 7", at(2026, 12, 27, 8, 30)),
            ("0 0 1 * *", at(2027, 1, 1, 0, 0)),
            ("0 0 29 2 *", at(2028, 2, 29, 0, 0)),
            // Either the 31st or a Sunday.
            ("0 0 31 * sun", at(2026, 12, 27, 0, 0)),
            ("5/20 23 * dec *", at(2026, 12, 25, 23, 5)),
            ("@daily", at(2026, 12, 26, 0, 0)),
        ] {
            assert_eq!(Cron::parse(line).unwrap().next(now), Some(next), "{line}");
        }
        assert_eq!(Cron::parse("0 0 31 2 *").unwrap().next(now), None);
    }

    #[test]
    fn wrong_lines() {
        for line in [
            "",
            "* * * *",
            "* * * * * *",
            "60 * * * *",
            "* 24 * * *",
            "* * 0 * *",
            "* * * 13 *",
            "* * * * 8",
            "*/0 * * * *",
            "5-1 * * * *",
            "a * * * *",
            "+5 * * * *",
            "1,, * * * *",
        ] {
            assert!(Cron::parse(line).is_err(), "{line}");
        }
    }
}
