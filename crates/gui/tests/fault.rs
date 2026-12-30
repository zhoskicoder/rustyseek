//! Reads from an address where nothing is, as a broken extension of the Windows shell might do.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use rustyseek_gui::restart_after_fault;

/// Tells the copies of this program where to write.
const FOLDER: &str = "RUSTYSEEK_FAULT_FOLDER";
const NOT_BEFORE: &str = "RUSTYSEEK_FAULT_NOT_BEFORE";

/// Nothing unless this was started by the first test.
fn folder() -> Option<PathBuf> {
    std::env::var_os(FOLDER).map(PathBuf::from)
}

/// Lets a copy of this program fail, and returns what it has written and whether another copy was started.
fn fail(folder: &Path, not_before: u32, patience: Duration) -> (String, bool) {
    let _ = std::fs::remove_dir_all(folder);
    std::fs::create_dir_all(folder).unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap());
    child.args(["--ignored", "--exact", "a_fault", "--nocapture"]).env(FOLDER, folder).env(NOT_BEFORE, not_before.to_string());
    let output = child.output().unwrap();
    assert_eq!(output.status.code(), Some(0xC000_0005_u32 as i32), "{}", String::from_utf8_lossy(&output.stderr));
    let since = Instant::now();
    let again = folder.join("again.txt");
    while !again.exists() && since.elapsed() < patience {
        std::thread::sleep(Duration::from_millis(20));
    }
    (std::fs::read_to_string(folder.join("deep").join("crash.txt")).unwrap(), again.exists())
}

#[test]
fn the_program_starts_again_after_a_fault() {
    let folder = std::env::temp_dir().join(format!("rustyseek fault {}", std::process::id()));
    let (text, is_again) = fail(&folder, 0, Duration::from_secs(20));
    let own = std::env::current_exe().unwrap().file_name().unwrap().to_string_lossy().into_owned();
    assert!(is_again, "{text}");
    assert!(text.starts_with(&format!("Test 1\nfault 0xC0000005 in {own} at 0x")), "{text}");
    // Whatever fails right after its start would fail again and again.
    let (text, is_again) = fail(&folder, 3_600, Duration::from_millis(1_500));
    assert!(text.contains("0xC0000005") && !is_again);
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
#[ignore = "ends the whole program, so the other test starts it"]
fn a_fault() {
    let Some(folder) = folder() else { return };
    let not_before = Duration::from_secs(std::env::var(NOT_BEFORE).unwrap().parse().unwrap());
    let file = folder.join("deep").join("crash.txt");
    restart_after_fault("--ignored --exact started_again", not_before, Some(file), "Test 1").unwrap();
    let nowhere = std::hint::black_box(8usize) as *const u8;
    // SAFETY: none. This is the mistake that the test is about.
    unsafe { std::ptr::read_volatile(nowhere) };
}

#[test]
#[ignore = "is what the program does after the fault"]
fn started_again() {
    if let Some(folder) = folder() {
        std::fs::write(folder.join("again.txt"), "").unwrap();
    }
}
