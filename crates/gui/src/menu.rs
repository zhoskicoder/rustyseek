//! Ordinary Windows menus. They work with the keyboard and with screen readers.

use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CheckMenuItem, CreatePopupMenu, DestroyMenu, HMENU, MF_CHECKED, MF_GRAYED, MF_POPUP, MF_SEPARATOR, MF_STRING,
};
use windows::core::{HSTRING, PCWSTR};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MenuItem {
    Item { id: u32, text: String, is_checked: bool, is_enabled: bool },
    Menu { text: String, items: Vec<MenuItem> },
    Line,
}

impl MenuItem {
    /// What stands after a tab is shown at the right side. IDs begin with 1.
    pub fn new(id: u32, text: impl Into<String>) -> Self {
        Self::Item { id, text: text.into(), is_checked: false, is_enabled: true }
    }

    pub fn menu(text: impl Into<String>, items: Vec<Self>) -> Self {
        Self::Menu { text: text.into(), items }
    }

    pub fn checked(self, checked: bool) -> Self {
        match self {
            Self::Item { id, text, is_enabled, .. } => Self::Item { id, text, is_checked: checked, is_enabled },
            other => other,
        }
    }

    pub fn enabled(self, enabled: bool) -> Self {
        match self {
            Self::Item { id, text, is_checked, .. } => Self::Item { id, text, is_checked, is_enabled: enabled },
            other => other,
        }
    }
}

pub(crate) struct Menu(pub(crate) HMENU);

/// In a menu, `&` marks the letter that chooses an item. Names of files and drives contain it as a letter.
fn literal(text: &str) -> HSTRING {
    HSTRING::from(text.replace('&', "&&"))
}

impl Menu {
    pub(crate) fn new(items: &[MenuItem]) -> Option<Self> {
        // SAFETY: takes no arguments. The menu is destroyed by `drop`.
        let menu = Self(unsafe { CreatePopupMenu() }.ok()?);
        for item in items {
            // SAFETY: the menu exists and the texts end with a null. A menu inside another one is
            // destroyed together with it, so its owner must forget it.
            unsafe {
                match item {
                    MenuItem::Line => _ = AppendMenuW(menu.0, MF_SEPARATOR, 0, PCWSTR::null()),
                    MenuItem::Item { id, text, is_checked, is_enabled } => {
                        let state = if *is_enabled { MF_STRING } else { MF_STRING | MF_GRAYED };
                        let _ = AppendMenuW(menu.0, state, *id as usize, &literal(text));
                        if *is_checked {
                            CheckMenuItem(menu.0, *id, MF_CHECKED.0);
                        }
                    }
                    MenuItem::Menu { text, items } => {
                        let inner = Self::new(items)?;
                        if AppendMenuW(menu.0, MF_POPUP, inner.0.0 as usize, &literal(text)).is_ok() {
                            std::mem::forget(inner);
                        }
                    }
                }
            }
        }
        Some(menu)
    }
}

impl Drop for Menu {
    fn drop(&mut self) {
        // SAFETY: made by `new` and destroyed only here.
        let _ = unsafe { DestroyMenu(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::{GetMenuItemCount, GetMenuItemID, GetSubMenu};

    #[test]
    fn menus_contain_what_they_should() {
        let items = [
            MenuItem::new(1, "Open\tEnter"),
            MenuItem::Line,
            MenuItem::menu("Drive R&D", vec![MenuItem::new(2, "C:").checked(true), MenuItem::new(3, "D:").enabled(false)]),
        ];
        let menu = Menu::new(&items).unwrap();
        // SAFETY: the menus exist.
        unsafe {
            assert_eq!((GetMenuItemCount(Some(menu.0)), GetMenuItemID(menu.0, 0)), (3, 1));
            let inner = GetSubMenu(menu.0, 2);
            assert_eq!((GetMenuItemCount(Some(inner)), GetMenuItemID(inner, 1)), (2, 3));
        }
        assert_eq!(literal("R&D"), HSTRING::from("R&&D"));
    }
}
