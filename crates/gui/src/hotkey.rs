//! Combinations of keys that open the window from everywhere, and what keys mean in other layouts.

use std::ops::Range;

use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyboardLayout, GetKeyboardLayoutList, HKL, HOT_KEY_MODIFIERS, MAPVK_VK_TO_CHAR, MAPVK_VK_TO_VSC, MAPVK_VSC_TO_VK, MOD_ALT,
    MOD_CONTROL, MOD_SHIFT, MOD_WIN, MapVirtualKeyExW, MapVirtualKeyW, ToUnicodeEx, VK_CONTROL, VK_MENU, VK_SHIFT, VkKeyScanExW,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Hotkey {
    pub control: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
    /// The number that Windows gives the other key.
    pub code: u8,
}

const SPACE: u8 = 0x20;

/// Keys that have a name on every keyboard, besides letters, digits and F1 to F24.
const NAMES: [(u8, &str); 32] = [
    (0x08, "Backspace"),
    (0x09, "Tab"),
    (0x0D, "Enter"),
    (0x13, "Pause"),
    (0x1B, "Esc"),
    (SPACE, "Space"),
    (0x21, "Page Up"),
    (0x22, "Page Down"),
    (0x23, "End"),
    (0x24, "Home"),
    (0x25, "Left"),
    (0x26, "Up"),
    (0x27, "Right"),
    (0x28, "Down"),
    (0x2D, "Insert"),
    (0x2E, "Delete"),
    (0x60, "Num 0"),
    (0x61, "Num 1"),
    (0x62, "Num 2"),
    (0x63, "Num 3"),
    (0x64, "Num 4"),
    (0x65, "Num 5"),
    (0x66, "Num 6"),
    (0x67, "Num 7"),
    (0x68, "Num 8"),
    (0x69, "Num 9"),
    (0x6A, "Num *"),
    (0x6B, "Num Plus"),
    (0x6D, "Num -"),
    (0x6E, "Num ."),
    (0x6F, "Num /"),
    (0x91, "Scroll Lock"),
];

impl Hotkey {
    pub const ALT_SPACE: Self = Self { control: false, alt: true, shift: false, win: false, code: SPACE };
    /// What to try, in this order, if the wanted one belongs to another program.
    pub const COMMON: [Self; 4] = [
        Self::ALT_SPACE,
        Self { control: true, ..Self::ALT_SPACE },
        Self { shift: true, ..Self::ALT_SPACE },
        Self { control: true, alt: false, ..Self::ALT_SPACE },
    ];

    /// For the user, with the characters of their keyboard.
    pub fn name(&self) -> String {
        self.with_key(|code| {
            // SAFETY: only passes numbers.
            let unit = unsafe { MapVirtualKeyW(code.into(), MAPVK_VK_TO_CHAR) };
            // The highest bit marks keys that wait for another letter.
            char::from_u32(unit & 0xFFFF).filter(|c| !c.is_control() && !c.is_whitespace()).map(|c| c.to_uppercase().to_string())
        })
    }

    /// The same everywhere, for a file.
    pub fn to_text(&self) -> String {
        self.with_key(|_| None)
    }

    fn with_key(&self, other: impl Fn(u8) -> Option<String>) -> String {
        let mut name = String::new();
        for (is_held, text) in [(self.win, "Win+"), (self.control, "Ctrl+"), (self.alt, "Alt+"), (self.shift, "Shift+")] {
            if is_held {
                name += text;
            }
        }
        name + &match self.code {
            code @ (b'0'..=b'9' | b'A'..=b'Z') => char::from(code).to_string(),
            code @ 0x70..=0x87 => format!("F{}", code - 0x6F),
            code => match NAMES.iter().find(|(known, _)| *known == code) {
                Some((_, name)) => (*name).into(),
                None => other(code).unwrap_or_else(|| format!("Key {code}")),
            },
        }
    }

    /// Reads what [`to_text`](Self::to_text) has written.
    pub fn from_text(text: &str) -> Option<Self> {
        let mut hotkey = Self { control: false, alt: false, shift: false, win: false, code: 0 };
        let mut parts = text.split('+').map(str::trim).peekable();
        while let Some(part) = parts.next() {
            if parts.peek().is_some() {
                match part {
                    "Win" => hotkey.win = true,
                    "Ctrl" => hotkey.control = true,
                    "Alt" => hotkey.alt = true,
                    "Shift" => hotkey.shift = true,
                    _ => return None,
                }
                continue;
            }
            let number = |prefix: &str| part.strip_prefix(prefix)?.parse::<u8>().ok();
            hotkey.code = match part.as_bytes() {
                [code @ (b'0'..=b'9' | b'A'..=b'Z')] => *code,
                _ => match NAMES.iter().find(|(_, name)| *name == part) {
                    Some((code, _)) => *code,
                    None => match number("F") {
                        Some(number @ 1..=24) => number + 0x6F,
                        _ => number("Key ").filter(|code| *code > 7)?,
                    },
                },
            };
        }
        hotkey.problem().is_none().then_some(hotkey)
    }

    /// Why this would not be a good choice.
    pub fn problem(&self) -> Option<&'static str> {
        let function = (0x70..=0x87).contains(&self.code);
        // Keyboards with these have them for such things.
        let is_spare = (0x7C..=0x87).contains(&self.code);
        if !(self.control || self.alt || self.win || is_spare) {
            return Some("Hold Ctrl, Alt or the Windows key together with another key");
        }
        let is_alone = !self.shift && !self.win && !(self.control && self.alt);
        let is_common = match self.code {
            // Copy, paste, save, and switching between windows.
            b'0'..=b'9' | b'A'..=b'Z' => self.control,
            0x09 | 0x1B => true,
            0x08 | 0x0D | 0x21..=0x2E => self.control,
            0x73 => self.alt || self.control,
            _ => false,
        };
        (is_alone && is_common && (!function || self.code == 0x73)).then_some("Other programs need this combination")
    }

    /// What this types in one of the keyboard layouts of the user. The right Alt key counts as Ctrl and Alt
    /// together, and in many languages it is needed for letters or for `@`.
    pub fn typed(&self) -> Option<char> {
        if !(self.control && self.alt) || self.win {
            return None;
        }
        let mut layouts = [HKL::default(); 16];
        // SAFETY: Windows is told how long the list is.
        let count = unsafe { GetKeyboardLayoutList(Some(&mut layouts)) };
        layouts.into_iter().take(count as usize).find_map(|layout| {
            // SAFETY: only passes numbers.
            let place = unsafe { MapVirtualKeyExW(self.code.into(), MAPVK_VK_TO_VSC, Some(layout)) };
            letter_of(self.code.into(), place, [self.shift, true, true], layout)
        })
    }

    pub(crate) fn modifiers(&self) -> HOT_KEY_MODIFIERS {
        let mut all = HOT_KEY_MODIFIERS(0);
        for (is_held, modifier) in [(self.control, MOD_CONTROL), (self.alt, MOD_ALT), (self.shift, MOD_SHIFT), (self.win, MOD_WIN)] {
            if is_held {
                all |= modifier;
            }
        }
        all
    }
}

/// What the same keys would have typed in the other keyboard layouts of the user, in case they have forgotten to
/// switch. Everything in `kept` and what is on none of the keys stays as it is.
pub fn in_other_layouts(text: &str, kept: &[Range<usize>]) -> Vec<String> {
    let mut layouts = [HKL::default(); 16];
    // SAFETY: Windows is told how long the list is.
    let (count, active) = unsafe { (GetKeyboardLayoutList(Some(&mut layouts)), GetKeyboardLayout(0)) };
    let mut texts = Vec::new();
    for layout in layouts.into_iter().take(count as usize).filter(|layout| *layout != active) {
        let translate = |(at, letter)| {
            let is_kept = kept.iter().any(|place| place.contains(&at));
            (!is_kept).then(|| on_same_key(letter, active, layout)).flatten().unwrap_or(letter)
        };
        let other: String = text.char_indices().map(translate).collect();
        if other != text && !texts.contains(&other) {
            texts.push(other);
        }
    }
    texts
}

fn on_same_key(letter: char, from: HKL, to: HKL) -> Option<char> {
    let unit = u16::try_from(u32::from(letter)).ok()?;
    // SAFETY: only passes numbers.
    unsafe {
        let [code, held] = VkKeyScanExW(unit, from).to_le_bytes();
        // Shift, Ctrl and Alt are the lowest three bits. If the letter is on no key, all are set.
        if held > 7 {
            return None;
        }
        // The same place on the keyboard can have another number, as Y and Z in German.
        let place = MapVirtualKeyExW(code.into(), MAPVK_VK_TO_VSC, Some(from));
        let code = MapVirtualKeyExW(place, MAPVK_VSC_TO_VK, Some(to));
        letter_of(code, place, [0, 1, 2].map(|bit| held & 1 << bit != 0), to)
    }
}

/// What a key types while Shift, Ctrl and Alt are held or not.
fn letter_of(code: u32, place: u32, held: [bool; 3], layout: HKL) -> Option<char> {
    let mut state = [0; 256];
    for (key, is_held) in [VK_SHIFT, VK_CONTROL, VK_MENU].into_iter().zip(held) {
        state[usize::from(key.0)] = if is_held { 0x80 } else { 0 };
    }
    let mut units = [0; 8];
    // The third bit keeps Windows from remembering an accent for the next letter that is typed.
    // SAFETY: passes numbers, a complete state of the keyboard, and a buffer with its length.
    let count = unsafe { ToUnicodeEx(code, place, &state, &mut units, 1 << 2, Some(layout)) };
    // An accent that waits for its letter counts as well.
    (count.abs() == 1).then(|| char::from_u32(units[0].into())).flatten().filter(|letter| !letter.is_control())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_combination_survives_a_file() {
        for code in 8..=255 {
            for held in 0..16u8 {
                let key = Hotkey { control: held & 1 != 0, alt: held & 2 != 0, shift: held & 4 != 0, win: held & 8 != 0, code };
                let read = Hotkey::from_text(&key.to_text());
                assert_eq!(read, key.problem().is_none().then_some(key), "{}", key.to_text());
                assert!(!key.name().is_empty());
            }
        }
        assert_eq!(Hotkey::from_text("Alt+Space"), Some(Hotkey::ALT_SPACE));
        assert_eq!(Hotkey::from_text("Ctrl + Alt + Space"), Some(Hotkey::COMMON[1]));
        for nonsense in ["", "+", "Alt", "Alt+", "Space", "Q+Space", "Alt+F25", "Alt+Key 300", "alt+space", "Shift+A"] {
            assert_eq!(Hotkey::from_text(nonsense), None, "{nonsense}");
        }
    }

    #[test]
    fn letters_with_the_right_alt_key_are_known() {
        /// Ukrainian has a letter there, but English and Russian have none.
        const UKRAINIAN: usize = 0x0422_0422;
        let key = |code, control| Hotkey { control, alt: true, shift: false, win: false, code };
        assert_eq!((key(b'U', false).typed(), Hotkey::ALT_SPACE.typed(), Hotkey::COMMON[1].typed()), (None, None, None));
        let mut known = [HKL::default(); 16];
        // SAFETY: Windows is told how long the list is.
        let count = unsafe { GetKeyboardLayoutList(Some(&mut known)) } as usize;
        if !known[..count].contains(&HKL(UKRAINIAN as *mut _)) {
            return eprintln!("this PC does not have the layout");
        }
        assert_eq!(key(b'U', true).typed(), Some('ґ'));
    }

    #[test]
    fn a_forgotten_layout_can_be_undone() {
        /// The first is English, the second Russian.
        const LAYOUTS: [u32; 2] = [0x0409_0409, 0x0419_0419];
        let mut known = [HKL::default(); 16];
        // SAFETY: Windows is told how long the list is.
        let count = unsafe { GetKeyboardLayoutList(Some(&mut known)) } as usize;
        assert!(count > 0);
        assert!(in_other_layouts("", &[]).is_empty());
        let other = in_other_layouts("report ext:pdf", std::slice::from_ref(&(7..14)));
        assert!(other.len() < count && other.iter().all(|text| text.ends_with("ext:pdf") && *text != "report ext:pdf"), "{other:?}");
        // The rest needs both layouts, and they are only there if the user has them.
        let layouts = LAYOUTS.map(|id| HKL(id as usize as *mut _));
        if !layouts.iter().all(|layout| known[..count].contains(layout)) {
            return eprintln!("this PC does not have both layouts");
        }
        let on_other = |text: &str, from, to| text.chars().map(|c| on_same_key(c, from, to).unwrap_or(c)).collect::<String>();
        for (english, russian) in [("Report", "Кузщке"), ("ext:pdf", "учеЖзва"), ("a.b/c?", "фюи.с,"), ("ALL [1]", "ФДД х1ъ")]
        {
            assert_eq!(on_other(english, layouts[0], layouts[1]), russian);
            assert_eq!(on_other(russian, layouts[1], layouts[0]), english);
        }
        assert_eq!([on_same_key('ж', layouts[0], layouts[1]), on_same_key('😀', layouts[0], layouts[1])], [None; 2]);
    }

    #[test]
    fn important_combinations_stay_free() {
        let problem = |text: &str| {
            let (modifiers, name) = text.rsplit_once('+').unwrap_or(("", text));
            let code = NAMES.iter().find(|(_, known)| *known == name).map_or_else(
                || {
                    if let Some(number) = name.strip_prefix('F').and_then(|n| n.parse::<u8>().ok()) {
                        number + 0x6F
                    } else {
                        name.as_bytes()[0]
                    }
                },
                |(code, _)| *code,
            );
            let has = |name| modifiers.contains(name);
            Hotkey { control: has("Ctrl"), alt: has("Alt"), shift: has("Shift"), win: has("Win"), code }.problem().is_some()
        };
        for bad in ["A", "Shift+A", "F5", "Ctrl+C", "Ctrl+V", "Ctrl+S", "Alt+Tab", "Ctrl+Esc", "Alt+F4", "Ctrl+Enter", "Ctrl+Home"] {
            assert!(problem(bad), "{bad}");
        }
        for good in ["Alt+Space", "Ctrl+Space", "Ctrl+Alt+F", "Ctrl+Shift+F", "Win+J", "Alt+S", "Alt+F1", "F13", "Ctrl+F1"] {
            assert!(!problem(good), "{good}");
        }
    }
}
