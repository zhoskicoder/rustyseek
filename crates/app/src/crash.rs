//! What happens after a bug: the last one is written into a file on this PC, the window closes, and the
//! program starts again, so that the shortcut goes on working.

use std::backtrace::Backtrace;
use std::fmt::Write;
use std::panic::PanicHookInfo;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use rustyseek_gui::{Waker, restart_after_fault};

pub const FILE: &str = "crash.txt";
/// Whoever crashes sooner would only crash again and again.
const LONG_ENOUGH: Duration = Duration::from_secs(30);

/// Mistakes that are not in the Rust code cannot be handled by [`watch`]: Windows ends the program at once. This makes
/// it start again too.
pub fn prepare(folder: Option<PathBuf>) {
    let heading = format!("RustySeek {}", env!("CARGO_PKG_VERSION"));
    // Without this everything else still works.
    let _ = restart_after_fault("--again", LONG_ENOUGH, folder.map(|folder| folder.join(FILE)), &heading);
}

/// Writes down every panic. One in another thread also ends the window, which would wait for it forever.
pub fn watch(folder: Option<PathBuf>, waker: Waker) {
    let window = std::thread::current().id();
    std::panic::set_hook(Box::new(move |info| {
        if let Some(folder) = &folder {
            let _ = std::fs::create_dir_all(folder);
            let _ = std::fs::write(folder.join(FILE), describe(info));
        }
        if std::thread::current().id() != window {
            waker.crash();
        }
    }));
}

/// Messages of panics are written by programmers. But some of them quote the text that was handled, so part of
/// a name or of a search can be in it.
fn describe(info: &PanicHookInfo) -> String {
    let message = info.payload_as_str().unwrap_or("without a message");
    let place = info.location().map_or_else(String::new, ToString::to_string);
    let thread = std::thread::current().name().unwrap_or("window").to_owned();
    let mut text = format!("RustySeek {}\n{message}\nat {place} in the thread {thread}\n\n", env!("CARGO_PKG_VERSION"));
    let _ = writeln!(text, "{}", Backtrace::force_capture());
    text
}

/// Whether the program should start itself again.
pub fn may_restart(since: Instant) -> bool {
    since.elapsed() >= LONG_ENOUGH
}
