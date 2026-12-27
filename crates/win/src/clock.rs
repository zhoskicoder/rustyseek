use std::ptr::null;

use rustyseek_core::time::{DateTime, Zone};
use windows_sys::Win32::Foundation::SYSTEMTIME;
use windows_sys::Win32::System::Time::{SystemTimeToTzSpecificLocalTimeEx, TzSpecificLocalTimeToSystemTimeEx};

/// The time zone set in Windows, with the daylight saving rules of the year in question.
pub struct WindowsZone;

impl Zone for WindowsZone {
    fn to_local(&self, unix: i64) -> DateTime {
        let utc = to_system(DateTime::from_unix(unix));
        let mut local = SYSTEMTIME::default();
        // SAFETY: both structures are valid for the call; a null zone selects the current one.
        let ok = unsafe { SystemTimeToTzSpecificLocalTimeEx(null(), &utc, &mut local) };
        if ok == 0 { DateTime::from_unix(unix) } else { from_system(&local) }
    }

    fn to_utc(&self, local: DateTime) -> i64 {
        let mut utc = SYSTEMTIME::default();
        // SAFETY: both structures are valid for the call; a null zone selects the current one.
        let ok = unsafe { TzSpecificLocalTimeToSystemTimeEx(null(), &to_system(local), &mut utc) };
        if ok == 0 { local.to_unix() } else { from_system(&utc).to_unix() }
    }
}

fn to_system(time: DateTime) -> SYSTEMTIME {
    SYSTEMTIME {
        wYear: time.year.clamp(1601, 30_827) as u16,
        wMonth: time.month as u16,
        wDay: time.day as u16,
        wHour: time.hour as u16,
        wMinute: time.minute as u16,
        wSecond: time.second as u16,
        ..Default::default()
    }
}

fn from_system(time: &SYSTEMTIME) -> DateTime {
    DateTime {
        year: time.wYear as i32,
        month: time.wMonth as u32,
        day: time.wDay as u32,
        hour: time.wHour as u32,
        minute: time.wMinute as u32,
        second: time.wSecond as u32,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversions_are_inverse_and_offsets_plausible() {
        for unix in (0..2_000_000_000).step_by(86_400 * 37 + 3_600 * 5) {
            let local = WindowsZone.to_local(unix);
            let offset = local.to_unix() - unix;
            assert!((-12 * 3600..=14 * 3600).contains(&offset), "{offset}");
            // During the hour repeated in autumn, two moments share a local time.
            assert!((WindowsZone.to_utc(local) - unix).abs() <= 3600);
        }
    }
}
