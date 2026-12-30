//! Numbers, dates and names as people like to read them.

use std::borrow::Cow;

use rustyseek_core::time::{DateTime, Zone};

/// `1,234,567`
pub fn count(n: u64) -> String {
    let digits = n.to_string();
    let mut text = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

/// `1.5 MB`
pub fn size(bytes: u64) -> String {
    const UNITS: [&str; 7] = ["bytes", "KB", "MB", "GB", "TB", "PB", "EB"];
    let mut power = (bytes.max(1).ilog2() / 10) as usize;
    if power == 0 {
        return if bytes == 1 { "1 byte".into() } else { format!("{bytes} bytes") };
    }
    let mut number = bytes as f64 / (1u64 << (10 * power)) as f64;
    // 1,023.99 KB should not become `1024 KB`.
    if number >= 999.5 && power < 6 {
        number /= 1024.0;
        power += 1;
    }
    let digits = if number < 9.95 { 1 } else { 0 };
    format!("{number:.digits$} {}", UNITS[power])
}

const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/// `14:05` or `2:05 PM`
fn time(at: DateTime, uses_24_hours: bool) -> String {
    let DateTime { hour, minute, .. } = at;
    if uses_24_hours {
        format!("{hour}:{minute:02}")
    } else {
        format!("{}:{minute:02} {}", (hour + 11) % 12 + 1, if hour < 12 { "AM" } else { "PM" })
    }
}

/// The time for today, the day for this year, and otherwise the day and the year.
pub fn date(unix: u32, now: i64, zone: &dyn Zone, uses_24_hours: bool) -> String {
    if unix == 0 {
        return String::new();
    }
    let (then, now) = (zone.to_local(unix.into()), zone.to_local(now));
    let month = MONTHS[(then.month as usize).clamp(1, 12) - 1];
    if (then.year, then.month, then.day) == (now.year, now.month, now.day) {
        time(then, uses_24_hours)
    } else if then.year == now.year {
        format!("{} {month}", then.day)
    } else {
        format!("{} {month} {}", then.day, then.year)
    }
}

/// `26 Dec 2026  14:30`
pub fn full_date(unix: u32, zone: &dyn Zone, uses_24_hours: bool) -> String {
    if unix == 0 {
        return String::new();
    }
    let then = zone.to_local(unix.into());
    let month = MONTHS[(then.month as usize).clamp(1, 12) - 1];
    format!("{} {month} {}  {}", then.day, then.year, time(then, uses_24_hours))
}

/// A name without anything that could make it look like another one. Some characters reverse the direction of
/// the text, so that `fdp.exe` could look like `exe.pdf`, and some begin a new line that nobody sees.
///
/// The marks U+200E and U+200F stay. They cannot do that, and Windows itself uses them: in Hebrew and Arabic, the
/// name of every copied file begins with two of them.
pub fn harmless(name: &str) -> Cow<'_, str> {
    let is_harmful = |c: char| c.is_control() || matches!(c, '\u{2028}'..='\u{202E}' | '\u{2066}'..='\u{2069}');
    if name.contains(is_harmful) { name.replace(is_harmful, "\u{FFFD}").into() } else { name.into() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustyseek_core::time::FixedZone;

    #[test]
    fn numbers_are_readable() {
        assert_eq!([0, 999, 1_000, 1_234_567].map(count), ["0", "999", "1,000", "1,234,567"]);
        let sizes = [0, 1, 1_023, 1_024, 1_536, 10 << 20, (1 << 20) - 1, 5 << 30, u64::MAX];
        assert_eq!(sizes.map(size), ["0 bytes", "1 byte", "1023 bytes", "1.0 KB", "1.5 KB", "10 MB", "1.0 MB", "5.0 GB", "16 EB"]);
    }

    #[test]
    fn dates_are_as_short_as_possible() {
        let at = |year, month, day| (DateTime::midnight(year, month, day).to_unix() + 14 * 3600 + 5 * 60) as u32;
        let now = i64::from(at(2026, 12, 29));
        let date = |unix| date(unix, now, &FixedZone(0), true);
        assert_eq!([date(at(2026, 12, 29)), date(at(2026, 2, 1)), date(at(2025, 12, 31)), date(0)], ["14:05", "1 Feb", "31 Dec 2025", ""]);
        assert_eq!(full_date(at(2026, 2, 1), &FixedZone(3600), true), "1 Feb 2026  15:05");
        assert_eq!(full_date(at(2026, 2, 1), &FixedZone(0), false), "1 Feb 2026  2:05 PM");
        let time = |hour| time(DateTime { hour, minute: 5, ..DateTime::midnight(2026, 1, 1) }, false);
        assert_eq!([0, 1, 11, 12, 13, 23].map(time), ["12:05 AM", "1:05 AM", "11:05 AM", "12:05 PM", "1:05 PM", "11:05 PM"]);
    }

    #[test]
    fn names_cannot_pretend() {
        assert_eq!(harmless("a\u{202E}fdp.exe\n"), "a\u{FFFD}fdp.exe\u{FFFD}");
        assert_eq!(harmless("invoice.pdf\u{2028}.exe"), "invoice.pdf\u{FFFD}.exe");
        for name in ["отчёт.pdf", "\u{200F}\u{200F}דוח - עותק.pdf"] {
            assert!(matches!(harmless(name), Cow::Borrowed(_)));
        }
    }
}
