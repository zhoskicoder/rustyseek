//! Calendar arithmetic for the `modified:` filter and for showing dates.
//!
//! The index stores seconds since 1970 in UTC. "Today" depends on the PC's time zone, which only
//! Windows knows, so callers supply a [`Zone`].

/// A local wall-clock time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct DateTime {
    pub year: i32,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
}

/// Converts between UTC and local time, including daylight saving.
pub trait Zone {
    fn to_local(&self, unix: i64) -> DateTime;
    fn to_utc(&self, local: DateTime) -> i64;
}

/// A zone with a constant offset from UTC, in seconds east.
pub struct FixedZone(pub i64);

impl Zone for FixedZone {
    fn to_local(&self, unix: i64) -> DateTime {
        DateTime::from_unix(unix + self.0)
    }
    fn to_utc(&self, local: DateTime) -> i64 {
        local.to_unix() - self.0
    }
}

impl DateTime {
    pub fn midnight(year: i32, month: u32, day: u32) -> Self {
        Self { year, month, day, hour: 0, minute: 0, second: 0 }
    }

    /// Reads the fields as if they were UTC.
    pub fn to_unix(self) -> i64 {
        days_from_civil(self.year, self.month, self.day) * 86_400 + (self.hour * 3600 + self.minute * 60 + self.second) as i64
    }

    pub fn from_unix(unix: i64) -> Self {
        let (year, month, day) = civil_from_days(unix.div_euclid(86_400));
        let second = unix.rem_euclid(86_400) as u32;
        Self { year, month, day, hour: second / 3600, minute: second / 60 % 60, second: second % 60 }
    }

    /// The start of the day `days` after this one.
    pub fn plus_days(self, days: i64) -> Self {
        let (y, m, d) = civil_from_days(days_from_civil(self.year, self.month, self.day) + days);
        Self::midnight(y, m, d)
    }

    /// The first day of the month `months` after this one.
    pub fn plus_months(self, months: i32) -> Self {
        let index = self.year * 12 + self.month as i32 - 1 + months;
        Self::midnight(index.div_euclid(12), index.rem_euclid(12) as u32 + 1, 1)
    }

    /// Days since Monday: 0 for Monday, 6 for Sunday.
    pub fn weekday(self) -> i64 {
        (days_from_civil(self.year, self.month, self.day) + 3).rem_euclid(7)
    }
}

pub fn is_valid_date(year: i32, month: u32, day: u32) -> bool {
    (1601..=9999).contains(&year)
        && (1..=12).contains(&month)
        && day >= 1
        && civil_from_days(days_from_civil(year, month, day)) == (year, month, day)
}

// The proleptic Gregorian conversions below count in 400-year eras that start on 1 March, which
// puts the leap day at the end of the counting year.

fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let year = year as i64 - (month <= 2) as i64;
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let month_from_march = (month as i64 + 9) % 12;
    let day_of_year = (153 * month_from_march + 2) / 5 + day as i64 - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn civil_from_days(days: i64) -> (i32, u32, u32) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days.rem_euclid(146_097);
    let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_from_march = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * month_from_march + 2) / 5 + 1) as u32;
    let month = (month_from_march + 2) % 12 + 1;
    let year = year_of_era + era * 400 + (month <= 2) as i64;
    (year as i32, month as u32, day)
}

/// 100-nanosecond intervals since 1601, the Windows file time, to seconds since 1970. Some files
/// carry nonsense instead of a date. Anything before 1970 or after 2106 becomes 0, "no date".
pub fn filetime_to_unix(filetime: u64) -> u32 {
    (filetime / 10_000_000).checked_sub(11_644_473_600).and_then(|seconds| u32::try_from(seconds).ok()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_dates() {
        assert_eq!(DateTime::midnight(1970, 1, 1).to_unix(), 0);
        assert_eq!(DateTime::midnight(2000, 3, 1).to_unix(), 951_868_800);
        assert_eq!(DateTime::from_unix(1_798_286_399), DateTime { year: 2026, month: 12, day: 26, hour: 11, minute: 59, second: 59 });
    }

    #[test]
    fn every_day_round_trips() {
        for days in (-140_000..200_000).step_by(1) {
            let (y, m, d) = civil_from_days(days);
            assert_eq!(days_from_civil(y, m, d), days);
        }
    }

    #[test]
    fn weekdays_and_steps() {
        let saturday = DateTime::midnight(2026, 12, 26);
        assert_eq!(saturday.weekday(), 5);
        assert_eq!(DateTime::midnight(2026, 12, 28).weekday(), 0);
        assert_eq!(saturday.plus_days(6), DateTime::midnight(2027, 1, 1));
        assert_eq!(saturday.plus_months(1), DateTime::midnight(2027, 1, 1));
        assert_eq!(saturday.plus_months(-12), DateTime::midnight(2025, 12, 1));
    }

    #[test]
    fn date_validation() {
        assert!(is_valid_date(2024, 2, 29));
        assert!(!is_valid_date(2023, 2, 29));
        assert!(!is_valid_date(2023, 13, 1));
        assert!(!is_valid_date(2023, 0, 1));
        assert!(!is_valid_date(2023, 4, 31));
    }

    #[test]
    fn filetimes() {
        assert_eq!(filetime_to_unix(116_444_736_000_000_000), 0);
        assert_eq!(filetime_to_unix(0), 0);
        assert_eq!(filetime_to_unix(u64::MAX), 0);
        assert_eq!(filetime_to_unix(0x6C6B_696C_6E6E_6469), 0, "seen on a real drive");
        assert_eq!(filetime_to_unix(116_444_736_000_000_000 + 1_700_000_000 * 10_000_000), 1_700_000_000);
    }
}
