//! The few entries in the registry that an installed program needs.

use std::io;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows_sys::Win32::System::Registry as reg;

use crate::{from_wide, wide};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hive {
    /// For everybody on the PC. Only administrators may change it.
    Machine,
    /// For the user who runs the program.
    User,
}

impl Hive {
    fn handle(self) -> reg::HKEY {
        match self {
            Self::Machine => reg::HKEY_LOCAL_MACHINE,
            Self::User => reg::HKEY_CURRENT_USER,
        }
    }
}

/// These functions return the error instead of setting the last one.
fn check(result: u32) -> io::Result<()> {
    if result == ERROR_SUCCESS { Ok(()) } else { Err(io::Error::from_raw_os_error(result as i32)) }
}

/// An open key.
pub struct Key(reg::HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: the key is open and closed only here.
        unsafe { reg::RegCloseKey(self.0) };
    }
}

impl Key {
    /// Opens a key, and makes it if there is none.
    pub fn create(hive: Hive, path: &str) -> io::Result<Self> {
        let mut key = null_mut();
        let access = reg::KEY_READ | reg::KEY_WRITE | reg::KEY_WOW64_64KEY;
        // SAFETY: the path is null-terminated and `key` is writable. The other parameters may be null.
        check(unsafe {
            reg::RegCreateKeyExW(
                hive.handle(),
                wide(path).as_ptr(),
                0,
                null(),
                reg::REG_OPTION_NON_VOLATILE,
                access,
                null(),
                &mut key,
                null_mut(),
            )
        })?;
        Ok(Self(key))
    }

    /// `None` if there is no such key.
    pub fn open(hive: Hive, path: &str) -> io::Result<Option<Self>> {
        let mut key = null_mut();
        // SAFETY: the path is null-terminated and `key` is writable.
        let result = unsafe { reg::RegOpenKeyExW(hive.handle(), wide(path).as_ptr(), 0, reg::KEY_READ | reg::KEY_WOW64_64KEY, &mut key) };
        if result == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        check(result)?;
        Ok(Some(Self(key)))
    }

    fn set(&self, name: &str, kind: reg::REG_VALUE_TYPE, value: &[u8]) -> io::Result<()> {
        // SAFETY: the key is open, the name is null-terminated, and the value has the length that is passed.
        check(unsafe { reg::RegSetValueExW(self.0, wide(name).as_ptr(), 0, kind, value.as_ptr(), value.len() as u32) })
    }

    pub fn set_text(&self, name: &str, value: &str) -> io::Result<()> {
        let bytes: Vec<u8> = wide(value).into_iter().flat_map(u16::to_le_bytes).collect();
        self.set(name, reg::REG_SZ, &bytes)
    }

    pub fn set_number(&self, name: &str, value: u32) -> io::Result<()> {
        self.set(name, reg::REG_DWORD, &value.to_le_bytes())
    }

    /// `None` if there is no such value, or if it is no text.
    pub fn text(&self, name: &str) -> io::Result<Option<String>> {
        /// Longer than any path or name that is kept here.
        const ROOM: usize = 2_048;
        let mut units = [0u16; ROOM];
        let mut size = size_of_val(&units) as u32;
        // SAFETY: the key is open, the name is null-terminated, and the buffer has the size that is passed.
        // Windows puts a null at the end if there is none.
        let result = unsafe {
            reg::RegGetValueW(self.0, null(), wide(name).as_ptr(), reg::RRF_RT_REG_SZ, null_mut(), units.as_mut_ptr().cast(), &mut size)
        };
        match result {
            ERROR_FILE_NOT_FOUND => Ok(None),
            _ => check(result).map(|()| Some(from_wide(&units))),
        }
    }

    /// Does nothing if there is no such value.
    pub fn remove(&self, name: &str) -> io::Result<()> {
        // SAFETY: the key is open and the name is null-terminated.
        match unsafe { reg::RegDeleteValueW(self.0, wide(name).as_ptr()) } {
            ERROR_FILE_NOT_FOUND => Ok(()),
            result => check(result),
        }
    }
}

/// Removes a key with everything in it. Does nothing if there is none.
pub fn remove_key(hive: Hive, path: &str) -> io::Result<()> {
    // SAFETY: the path is null-terminated.
    match unsafe { reg::RegDeleteTreeW(hive.handle(), wide(path).as_ptr()) } {
        ERROR_FILE_NOT_FOUND => Ok(()),
        result => check(result),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_can_be_written_read_and_removed() {
        let path = format!(r"Software\RustySeek test {}", std::process::id());
        assert!(Key::open(Hive::User, &path).unwrap().is_none());
        let key = Key::create(Hive::User, &path).unwrap();
        key.set_text("Größe", r#""C:\Program Files\x.exe" --hidden"#).unwrap();
        key.set_number("number", 7).unwrap();
        let key = Key::open(Hive::User, &path).unwrap().unwrap();
        assert_eq!(key.text("Größe").unwrap().as_deref(), Some(r#""C:\Program Files\x.exe" --hidden"#));
        assert_eq!(key.text("nothing").unwrap(), None);
        assert!(key.text("number").is_err());
        let key = Key::create(Hive::User, &path).unwrap();
        key.remove("Größe").unwrap();
        key.remove("Größe").unwrap();
        assert_eq!(key.text("Größe").unwrap(), None);
        drop(key);
        remove_key(Hive::User, &path).unwrap();
        remove_key(Hive::User, &path).unwrap();
        assert!(Key::open(Hive::User, &path).unwrap().is_none());
    }
}
