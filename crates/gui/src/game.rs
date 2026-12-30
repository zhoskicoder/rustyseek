//! Whether somebody is playing.

use std::path::PathBuf;

use windows::Win32::Foundation::{CloseHandle, HWND, RECT};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_ENUMERATE_SUB_KEYS, RRF_RT_REG_SZ, RegCloseKey, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW,
};
use windows::Win32::System::Threading::{OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW};
use windows::Win32::UI::Shell::{QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState};
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetShellWindow, GetWindowRect, GetWindowThreadProcessId};
use windows::core::{HSTRING, PCWSTR, PWSTR, w};

/// Where Windows keeps the games that it has recognized for this user.
const KNOWN: &str = r"System\GameConfigStore\Children";

/// Whether a game fills the screen. There, the keys of the shortcut are often pressed together by accident, for
/// example to walk and to jump, and a window would be in the way.
///
/// Films, presentations, browsers and terminals do not count, because somebody may well want to look for something
/// while they fill the screen.
pub(crate) fn is_playing() -> bool {
    // SAFETY: takes no arguments.
    let window = unsafe { GetForegroundWindow() };
    if !fills_screen(window) || belongs_to_desktop(window) {
        return false;
    }
    // SAFETY: takes no arguments.
    let state = unsafe { SHQueryUserNotificationState() };
    state.is_ok_and(|state| state == QUNS_RUNNING_D3D_FULL_SCREEN) || program_of(window).is_some_and(|program| is_listed(KNOWN, &program))
}

fn fills_screen(window: HWND) -> bool {
    let mut place = RECT::default();
    // SAFETY: the place is writable. The window may be null or gone, and then there is none.
    if unsafe { GetWindowRect(window, &mut place) }.is_err() {
        return false;
    }
    let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    // SAFETY: there always is a nearest monitor, and the structure is writable and as large as stated.
    unsafe {
        let _ = GetMonitorInfoW(MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST), &mut info);
    }
    let screen = info.rcMonitor;
    let is_large = screen.right > screen.left && screen.bottom > screen.top;
    is_large && place.left <= screen.left && place.top <= screen.top && place.right >= screen.right && place.bottom >= screen.bottom
}

/// The desktop fills the screen too, and nobody has to look for it in the list.
fn belongs_to_desktop(window: HWND) -> bool {
    let (mut own, mut desktop) = (0, 0);
    // SAFETY: both numbers are writable. A window that is null or gone belongs to nobody.
    unsafe {
        GetWindowThreadProcessId(window, Some(&mut own));
        GetWindowThreadProcessId(GetShellWindow(), Some(&mut desktop));
    }
    own == desktop
}

/// The program that a window belongs to.
fn program_of(window: HWND) -> Option<PathBuf> {
    /// The longest path that Windows allows.
    const ROOM: usize = 32_768;
    let (mut id, mut units, mut length) = (0, vec![0; ROOM], ROOM as u32);
    // SAFETY: the number is writable. The process is open with the right to ask and closed at the end, and the
    // buffer has the length that is passed.
    unsafe {
        GetWindowThreadProcessId(window, Some(&mut id));
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, id).ok()?;
        let result = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(units.as_mut_ptr()), &mut length);
        let _ = CloseHandle(process);
        result.ok()?;
    }
    Some(String::from_utf16_lossy(&units[..length as usize]).into())
}

/// Whether a program is in a list like that of [`KNOWN`].
fn is_listed(list: &str, program: &std::path::Path) -> bool {
    let wanted = program.to_string_lossy().to_lowercase();
    let mut key = HKEY::default();
    // SAFETY: the name ends with a null, and the key is writable.
    if unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, &HSTRING::from(list), None, KEY_ENUMERATE_SUB_KEYS, &mut key) }.is_err() {
        return false;
    }
    let found = (0..).map_while(|at| entry(key, at)).any(|path| !path.is_empty() && path.to_lowercase() == wanted);
    // SAFETY: the key is open and not used any more.
    let _ = unsafe { RegCloseKey(key) };
    found
}

/// The path of a game, which is empty if there is none. `None` after the last one.
fn entry(list: HKEY, at: u32) -> Option<String> {
    // Names of keys have at most 255 characters.
    let (mut name, mut length) = ([0u16; 256], 256);
    // SAFETY: the key is open, and the buffer has the length that is passed.
    unsafe { RegEnumKeyExW(list, at, Some(PWSTR(name.as_mut_ptr())), &mut length, None, None, None, None) }.ok().ok()?;
    let (mut path, mut size) = ([0u16; 1024], 2048);
    // SAFETY: both names end with a null, and the buffer has the size that is passed in bytes.
    let result = unsafe {
        let buffer = path.as_mut_ptr().cast();
        RegGetValueW(list, PCWSTR(name.as_ptr()), w!("MatchedExeFullPath"), RRF_RT_REG_SZ, None, Some(buffer), Some(&mut size))
    };
    let units = path.split(|unit| *unit == 0).next().unwrap_or_default();
    Some(if result.is_ok() { String::from_utf16_lossy(units) } else { String::new() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use windows::Win32::System::Registry::{REG_SZ, RegDeleteTreeW, RegSetKeyValueW};
    use windows::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, GetDesktopWindow, WINDOW_EX_STYLE, WS_POPUP};

    #[test]
    fn games_are_found_in_the_list() {
        let list = format!(r"Software\RustySeek test {}\Children", std::process::id());
        assert!(!is_listed(&list, Path::new(r"D:\Games\Race\race.exe")));
        for (name, value, path) in [
            ("1", w!("Type"), "2"),
            ("2", w!("MatchedExeFullPath"), r"D:\Games\Chess\chess.exe"),
            ("3", w!("MatchedExeFullPath"), r"D:\Игры\Гонки\Race.exe"),
        ] {
            let bytes = crate::wide(path);
            let size = size_of_val(&bytes[..]) as u32;
            let key = HSTRING::from(format!(r"{list}\{name}"));
            // SAFETY: all names end with a null, and the value has the size that is passed.
            unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, &key, value, REG_SZ.0, Some(bytes.as_ptr().cast()), size) }.ok().unwrap();
        }
        let found = [r"d:\игры\гонки\race.EXE", r"D:\Games\Chess\chess.exe", r"D:\Games\Chess", "2", ""]
            .map(|path| is_listed(&list, Path::new(path)));
        let test = HSTRING::from(list.trim_end_matches(r"\Children"));
        // SAFETY: the name ends with a null.
        unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, &test) }.ok().unwrap();
        assert_eq!(found, [true, true, false, false, false]);
    }

    #[test]
    fn only_large_windows_fill_the_screen() {
        // SAFETY: takes no arguments.
        assert!(fills_screen(unsafe { GetDesktopWindow() }));
        assert!(!fills_screen(HWND::default()) && program_of(HWND::default()).is_none());
        // SAFETY: a window that nobody sees, of a class that Windows has, and it is destroyed by the thread that made it.
        let small =
            unsafe { CreateWindowExW(WINDOW_EX_STYLE(0), w!("STATIC"), w!(""), WS_POPUP, 0, 0, 200, 100, None, None, None, None).unwrap() };
        let (is_large, program) = (fills_screen(small), program_of(small));
        // SAFETY: takes no arguments.
        assert!(!belongs_to_desktop(small) && belongs_to_desktop(unsafe { GetShellWindow() }));
        // SAFETY: as above.
        unsafe { DestroyWindow(small) }.unwrap();
        assert!(!is_large && program.unwrap().file_name() == std::env::current_exe().unwrap().file_name());
        // Whatever is in front now, this must not fail.
        let _ = is_playing();
    }
}
