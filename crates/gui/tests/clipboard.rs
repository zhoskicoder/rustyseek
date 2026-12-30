//! Copies for real, but not to the clipboard of whoever runs the tests: each window station of Windows has its
//! own, and this makes a new one.

use std::process::Command;

use rustyseek_gui::{Ui, run};
use windows::Win32::Foundation::{GENERIC_ALL, HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard};
use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::{CF_HDROP, CF_UNICODETEXT, CLIPBOARD_FORMAT};
use windows::Win32::System::StationsAndDesktops::{CreateDesktopW, CreateWindowStationW, SetProcessWindowStation, SetThreadDesktop};
use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
use windows::core::{PCWSTR, w};

#[test]
fn what_is_copied_is_on_the_clipboard() {
    let mut child = Command::new(std::env::current_exe().unwrap());
    let output = child.args(["--ignored", "--exact", "in_a_station_of_its_own", "--nocapture"]).output().unwrap();
    let said = String::from_utf8_lossy(&output.stdout) + String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success() && said.contains("1 passed"), "{said}");
}

#[test]
#[ignore = "changes the window station of its process, so the other test starts it in a new one"]
fn in_a_station_of_its_own() {
    // SAFETY: the texts end with a null, and this thread has no windows yet. Both are never closed, so they stay
    // valid until the process ends.
    unsafe {
        let station = CreateWindowStationW(None, 0, GENERIC_ALL.0, None).expect("a new window station");
        SetProcessWindowStation(station).expect("the process moves there");
        let desktop = CreateDesktopW(w!("Test"), None, None, Default::default(), GENERIC_ALL.0, None).expect("a new desktop");
        SetThreadDesktop(desktop).expect("the thread moves there");
    }
    let path = r"C:\Фото 2026\Größe & Maß\a b.jpg";
    let units: Vec<u16> = path.encode_utf16().collect();
    let ended = run("RustySeek clipboard test", "test", |ui: &Ui| {
        ui.copy(&units).unwrap();
        assert_eq!(copied(CF_UNICODETEXT, text), path);
        ui.copy_file(&units).unwrap();
        assert_eq!(copied(CF_HDROP, files), [path]);
        // What was there before is gone.
        ui.copy(&[]).unwrap();
        assert_eq!(copied(CF_UNICODETEXT, text), "");
        ui.quit();
        |_: &Ui, _| {}
    });
    ended.unwrap();
}

/// Reads the clipboard as other programs do.
fn copied<T>(format: CLIPBOARD_FORMAT, read: impl FnOnce(HANDLE) -> T) -> T {
    // SAFETY: what the clipboard has stays valid until it is closed.
    unsafe {
        OpenClipboard(None).unwrap();
        let result = read(GetClipboardData(format.0.into()).expect("the clipboard has this format"));
        CloseClipboard().unwrap();
        result
    }
}

fn text(data: HANDLE) -> String {
    // SAFETY: Windows promises that this is a text with a null at its end.
    unsafe {
        let memory = HGLOBAL(data.0);
        let text = PCWSTR(GlobalLock(memory).cast()).to_string().unwrap();
        let _ = GlobalUnlock(memory);
        text
    }
}

fn files(data: HANDLE) -> Vec<String> {
    let drop = HDROP(data.0);
    // SAFETY: Windows promises that this is a list of files.
    let count = unsafe { DragQueryFileW(drop, u32::MAX, None) };
    let name = |number| {
        let mut units = [0; 300];
        // SAFETY: as above, and the array is writable.
        let length = unsafe { DragQueryFileW(drop, number, Some(&mut units)) };
        String::from_utf16_lossy(&units[..length as usize])
    };
    (0..count).map(name).collect()
}
