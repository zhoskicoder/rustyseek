//! Output and number formatting.

use std::io::{BufWriter, Stdout, Write};
use std::time::Duration;

use rustyseek_core::time::Zone;
use rustyseek_core::{EntryId, VolumeIndex, name};
use rustyseek_win::WindowsZone;

/// Buffered standard output. Errors are ignored: they mean that whoever was reading has stopped,
/// as in `rsk list | more`.
pub struct Out(BufWriter<Stdout>);

impl Out {
    pub fn new() -> Self {
        Self(BufWriter::new(std::io::stdout()))
    }

    pub fn line(&mut self, text: &str) {
        let _ = writeln!(self.0, "{}", text.trim_end());
    }

    pub fn flush(&mut self) {
        let _ = self.0.flush();
    }
}

/// `1,234,567`
pub fn count(n: u64) -> String {
    let digits = n.to_string();
    let mut text = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

/// `12.3 MB`, with 1 MB = 1024 KB as in Windows Explorer.
pub fn bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["bytes", "KB", "MB", "GB", "TB"];
    let power = (n.max(1).ilog2() / 10).min(4);
    if power == 0 { format!("{n} bytes") } else { format!("{:.1} {}", n as f64 / (1u64 << (10 * power)) as f64, UNITS[power as usize]) }
}

pub fn millis(time: Duration) -> String {
    let ms = time.as_secs_f64() * 1000.0;
    if ms < 100.0 { format!("{ms:.2}") } else { count(ms.round() as u64) }
}

pub fn date(unix: i64, zone: &dyn Zone) -> String {
    let t = zone.to_local(unix);
    format!("{:04}-{:02}-{:02} {:02}:{:02}", t.year, t.month, t.day, t.hour, t.minute)
}

pub fn hit(volume: &VolumeIndex, entry: EntryId) -> String {
    let size = if volume.is_dir(entry) { "folder".into() } else { bytes(volume.size(entry)) };
    let date = match volume.modified(entry) {
        0 => "no date".into(),
        modified => date(modified as i64, &WindowsZone),
    };
    format!("{date:<16}  {size:>11}  {}", name::display(&volume.path(entry)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers() {
        assert_eq!([0, 999, 1000, 1_234_567].map(count), ["0", "999", "1,000", "1,234,567"]);
        assert_eq!(
            [0, 1023, 1024, 1_572_864, 5 << 30, 3 << 50].map(bytes),
            ["0 bytes", "1023 bytes", "1.0 KB", "1.5 MB", "5.0 GB", "3072.0 TB"]
        );
        assert_eq!([1_234, 123_456].map(|us| millis(Duration::from_micros(us))), ["1.23", "123"]);
    }
}
