//! How the user wants programs to look.

use windows::Win32::Globalization::{GetLocaleInfoEx, LOCALE_ITIME, LOCALE_RETURN_NUMBER};
use windows::Win32::Graphics::Gdi::{
    COLOR_GRAYTEXT, COLOR_HIGHLIGHT, COLOR_HIGHLIGHTTEXT, COLOR_HOTLIGHT, COLOR_WINDOW, COLOR_WINDOWTEXT, GetSysColor, SYS_COLOR_INDEX,
};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows::Win32::System::Registry::{HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegGetValueW};
use windows::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
use windows::Win32::UI::WindowsAndMessaging::{SPI_GETHIGHCONTRAST, SystemParametersInfoW};
use windows::core::{PCSTR, PCWSTR, PWSTR, w};

fn number(root: HKEY, key: PCWSTR, name: PCWSTR) -> Option<u32> {
    let (mut value, mut size) = (0u32, 4u32);
    // SAFETY: the names end with a null, and the value has the stated size.
    let result = unsafe { RegGetValueW(root, key, name, RRF_RT_REG_DWORD, None, Some((&raw mut value).cast()), Some(&mut size)) };
    result.is_ok().then_some(value)
}

/// Whether the user prefers dark apps.
pub fn is_dark() -> bool {
    let key = w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
    number(HKEY_CURRENT_USER, key, w!("AppsUseLightTheme")) == Some(0)
}

/// How much larger than usual text should be, from 1 to 2.25.
pub fn text_scale() -> f32 {
    let percent = number(HKEY_CURRENT_USER, w!(r"Software\Microsoft\Accessibility"), w!("TextScaleFactor"));
    percent.map_or(1.0, |percent| percent.clamp(100, 225) as f32 / 100.0)
}

/// Colours chosen by users who need a strong contrast, as `0xRRGGBB`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Contrast {
    pub background: u32,
    pub text: u32,
    pub muted: u32,
    pub accent: u32,
    pub selected: u32,
    pub on_selected: u32,
}

#[cfg(feature = "testing")]
thread_local! {
    static FORCED: std::cell::Cell<Option<Contrast>> = const { std::cell::Cell::new(None) };
}

/// Colours for the windows of this thread, whatever the user has chosen, for tests.
#[cfg(feature = "testing")]
pub fn force_contrast(colors: Option<Contrast>) {
    FORCED.set(colors);
}

/// `None` unless the user has turned this on.
pub fn contrast() -> Option<Contrast> {
    #[cfg(feature = "testing")]
    if let Some(colors) = FORCED.get() {
        return Some(colors);
    }
    let mut state =
        HIGHCONTRASTW { cbSize: size_of::<HIGHCONTRASTW>() as u32, dwFlags: Default::default(), lpszDefaultScheme: PWSTR::null() };
    // SAFETY: the structure is writable and has the stated size.
    unsafe { SystemParametersInfoW(SPI_GETHIGHCONTRAST, state.cbSize, Some((&raw mut state).cast()), Default::default()) }.ok()?;
    if !state.dwFlags.contains(HCF_HIGHCONTRASTON) {
        return None;
    }
    let color = |index: SYS_COLOR_INDEX| {
        // SAFETY: takes a number.
        let color = unsafe { GetSysColor(index) };
        (color & 0xFF) << 16 | color & 0xFF00 | color >> 16 & 0xFF
    };
    Some(Contrast {
        background: color(COLOR_WINDOW),
        text: color(COLOR_WINDOWTEXT),
        muted: color(COLOR_GRAYTEXT),
        accent: color(COLOR_HOTLIGHT),
        selected: color(COLOR_HIGHLIGHT),
        on_selected: color(COLOR_HIGHLIGHTTEXT),
    })
}

/// Whether the clock of the user goes to 24 and not twice to 12.
pub fn uses_24_hours() -> bool {
    let mut value = 1u32;
    // SAFETY: with this flag the function writes a number of 4 bytes, which is the length of 2 units.
    let written = unsafe {
        let buffer = std::slice::from_raw_parts_mut((&raw mut value).cast::<u16>(), 2);
        GetLocaleInfoEx(PCWSTR::null(), LOCALE_ITIME | LOCALE_RETURN_NUMBER, Some(buffer))
    };
    written == 0 || value == 1
}

/// Lets menus follow the dark theme. Windows has this only since version 1903 and without a name; without
/// it, menus are light.
pub fn use_dark_menus() {
    /// `SetPreferredAppMode`, and the value for following the system.
    const ORDINAL: usize = 135;
    const ALLOW_DARK: i32 = 1;
    if !is_at_least(18_362) {
        return;
    }
    // SAFETY: loads a part of Windows from its own folder. The function with this number takes and returns
    // an int in all versions since the one checked above.
    unsafe {
        let Ok(library) = LoadLibraryExW(w!("uxtheme.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) else { return };
        if let Some(function) = GetProcAddress(library, PCSTR(ORDINAL as *const u8)) {
            let set: unsafe extern "system" fn(i32) -> i32 = std::mem::transmute(function);
            set(ALLOW_DARK);
        }
    }
}

/// Whether Windows has at least this build number.
pub fn is_at_least(build: u32) -> bool {
    let (mut text, mut size) = ([0u16; 16], 32u32);
    let key = w!(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion");
    // SAFETY: the names end with a null, and the buffer has the stated size in bytes.
    let result = unsafe {
        let buffer = text.as_mut_ptr().cast();
        RegGetValueW(HKEY_LOCAL_MACHINE, key, w!("CurrentBuildNumber"), RRF_RT_REG_SZ, None, Some(buffer), Some(&mut size))
    };
    let text = String::from_utf16_lossy(&text);
    result.is_ok() && text.trim_end_matches('\0').parse::<u32>().is_ok_and(|current| current >= build)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_answers() {
        assert!(is_at_least(10_000) && !is_at_least(1_000_000));
        assert!((1.0..=2.25).contains(&text_scale()));
        // These depend on the user, but they must not fail.
        let _ = (is_dark(), uses_24_hours());
        assert!(contrast().is_none_or(|colors| colors.background != colors.text));
    }
}
