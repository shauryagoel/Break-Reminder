use std::time::Duration;

use time::{Date, OffsetDateTime, Time};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Taken,
    Skipped,
    Postponed,
}

/// Today's break outcomes. Kept in memory only and reset at local midnight.
#[derive(Debug, Default)]
pub struct DayStats {
    date: Option<Date>,
    taken: u32,
    skipped: u32,
    postponed: u32,
    streak: u32,
    rested: Duration,
    last_taken: Option<Time>,
}

impl DayStats {
    pub fn record(&mut self, outcome: Outcome, rested: Duration, now: OffsetDateTime) {
        if self.date != Some(now.date()) {
            *self = Self {
                date: Some(now.date()),
                ..Self::default()
            };
        }
        self.rested += rested;
        match outcome {
            Outcome::Taken => {
                self.taken += 1;
                self.streak += 1;
                self.last_taken = Some(now.time());
            }
            Outcome::Skipped => {
                self.skipped += 1;
                self.streak = 0;
            }
            Outcome::Postponed => {
                self.postponed += 1;
                self.streak = 0;
            }
        }
    }

    /// Submenu title and rows. Stats from an earlier day read as empty.
    pub fn rows(&self, today: Date) -> (String, [String; 7]) {
        let empty = Self::default();
        let stats = if self.date == Some(today) {
            self
        } else {
            &empty
        };
        let shown = stats.taken + stats.skipped + stats.postponed;
        let title = if shown == 0 {
            "Today: no breaks yet".into()
        } else {
            format!("Today: {} of {shown} taken", stats.taken)
        };
        let last = stats.last_taken.map_or("none".into(), |time| {
            format!("{:02}:{:02}", time.hour(), time.minute())
        });
        (
            title,
            [
                format!("Shown: {shown}"),
                format!("Taken: {}", stats.taken),
                format!("Skipped: {}", stats.skipped),
                format!("Postponed: {}", stats.postponed),
                format!("Rested: {}", duration_text(stats.rested)),
                format!("Last taken: {last}"),
                format!("Streak: {} in a row", stats.streak),
            ],
        )
    }
}

pub fn local_now() -> OffsetDateTime {
    OffsetDateTime::now_local().unwrap_or_else(|_| OffsetDateTime::now_utc())
}

fn duration_text(duration: Duration) -> String {
    let seconds = duration.as_secs();
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{}m {}s", seconds / 60, seconds % 60),
        _ => format!("{}h {}m", seconds / 3600, seconds % 3600 / 60),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use time::{Date, Month, OffsetDateTime};

    use super::{DayStats, Outcome, duration_text};

    fn day(number: u8) -> Date {
        Date::from_calendar_date(2026, Month::December, number).unwrap()
    }

    fn at(number: u8, hour: u8, minute: u8, second: u8) -> OffsetDateTime {
        day(number)
            .with_hms(hour, minute, second)
            .unwrap()
            .assume_utc()
    }

    fn seconds(value: u64) -> Duration {
        Duration::from_secs(value)
    }

    #[test]
    fn records_outcomes_streak_rest_and_last_taken_time() {
        let mut stats = DayStats::default();
        stats.record(Outcome::Taken, seconds(30), at(6, 9, 0, 0));
        stats.record(Outcome::Taken, seconds(30), at(6, 10, 0, 0));
        stats.record(Outcome::Skipped, seconds(5), at(6, 11, 0, 0));
        stats.record(Outcome::Postponed, seconds(2), at(6, 12, 0, 0));
        stats.record(Outcome::Taken, seconds(30), at(6, 13, 5, 59));
        let (title, rows) = stats.rows(day(6));
        assert_eq!(title, "Today: 3 of 5 taken");
        assert_eq!(
            rows,
            [
                "Shown: 5",
                "Taken: 3",
                "Skipped: 1",
                "Postponed: 1",
                "Rested: 1m 37s",
                "Last taken: 13:05",
                "Streak: 1 in a row",
            ]
        );
    }

    #[test]
    fn a_new_local_day_starts_from_zero() {
        let empty = (
            "Today: no breaks yet".to_owned(),
            [
                "Shown: 0",
                "Taken: 0",
                "Skipped: 0",
                "Postponed: 0",
                "Rested: 0s",
                "Last taken: none",
                "Streak: 0 in a row",
            ]
            .map(String::from),
        );
        let mut stats = DayStats::default();
        assert_eq!(stats.rows(day(6)), empty);
        stats.record(Outcome::Taken, seconds(30), at(6, 23, 59, 30));
        assert_eq!(stats.rows(day(6)).0, "Today: 1 of 1 taken");
        // Shown before any break today, e.g. a paused timer left overnight.
        assert_eq!(stats.rows(day(7)), empty);
        stats.record(Outcome::Skipped, seconds(4), at(7, 0, 0, 10));
        let (title, rows) = stats.rows(day(7));
        assert_eq!(title, "Today: 0 of 1 taken");
        assert_eq!(
            rows,
            [
                "Shown: 1",
                "Taken: 0",
                "Skipped: 1",
                "Postponed: 0",
                "Rested: 4s",
                "Last taken: none",
                "Streak: 0 in a row",
            ]
        );
        assert_eq!(stats.rows(day(6)), empty);
    }

    #[test]
    fn rest_time_uses_the_largest_two_units() {
        for (value, text) in [
            (0, "0s"),
            (59, "59s"),
            (60, "1m 0s"),
            (3_599, "59m 59s"),
            (3_600, "1h 0m"),
            (3_725, "1h 2m"),
        ] {
            assert_eq!(duration_text(seconds(value)), text);
        }
        assert_eq!(duration_text(Duration::from_millis(30_999)), "30s");
    }
}
