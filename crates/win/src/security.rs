use std::fs::OpenOptions;
use std::io;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertSecurityDescriptorToStringSecurityDescriptorW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SDDL_REVISION_1, SE_FILE_OBJECT,
};
use windows_sys::Win32::Security::{DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, SECURITY_ATTRIBUTES};
use windows_sys::Win32::Storage::FileSystem::{
    CreateDirectoryW, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, READ_CONTROL,
};

use crate::{check, from_wide, wide};

/// Full access for SYSTEM and Administrators, inherited by everything inside, and nothing
/// inherited from above.
const PRIVATE: &str = "O:BAD:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";

/// Memory that Windows allocated for a result.
struct Local(*mut std::ffi::c_void);

impl Drop for Local {
    fn drop(&mut self) {
        // SAFETY: the pointer was returned by a call that documents LocalFree as its release
        // function, and it is released only here.
        unsafe { LocalFree(self.0) };
    }
}

/// Creates a folder that only SYSTEM and Administrators can open. The index inside lists every
/// file on the PC, including those the signed-in user has no permission to see.
///
/// Ordinary users may create folders in `ProgramData`. If the folder exists already, somebody
/// could have prepared it to read or redirect what is written there, so it is accepted only if
/// it has exactly the expected owner and permissions.
pub fn create_private_dir(path: &Path) -> io::Result<()> {
    let name = wide(path.to_str().ok_or(io::ErrorKind::InvalidInput)?);
    let mut descriptor = null_mut();
    // SAFETY: the text is null-terminated, `descriptor` is writable, and the size may be null.
    check(unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(wide(PRIVATE).as_ptr(), SDDL_REVISION_1, &mut descriptor, null_mut())
    })?;
    let descriptor = Local(descriptor);
    let attributes =
        SECURITY_ATTRIBUTES { nLength: size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: descriptor.0, bInheritHandle: 0 };
    // SAFETY: the path is null-terminated and the descriptor outlives the call.
    if let Err(error) = check(unsafe { CreateDirectoryW(name.as_ptr(), &attributes) })
        && error.raw_os_error() != Some(ERROR_ALREADY_EXISTS as i32)
    {
        return Err(error);
    }

    let folder =
        OpenOptions::new().access_mode(READ_CONTROL).custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).open(path)?;
    let metadata = folder.metadata()?;
    let redirected = metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0;
    if !metadata.is_dir() || redirected || !is_private(&permissions(&folder)?) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} exists but is not protected as expected; remove it and try again", path.display()),
        ));
    }
    Ok(())
}

/// Owner and access list of an open file or folder in the security descriptor language.
fn permissions(object: &std::fs::File) -> io::Result<String> {
    const PARTS: u32 = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
    let mut descriptor = null_mut();
    // SAFETY: the handle is open with READ_CONTROL and `descriptor` is writable. The pointers into
    // the descriptor are not wanted and may be null.
    let status = unsafe {
        GetSecurityInfo(object.as_raw_handle(), SE_FILE_OBJECT, PARTS, null_mut(), null_mut(), null_mut(), null_mut(), &mut descriptor)
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    let descriptor = Local(descriptor);
    let mut text = null_mut();
    let mut length = 0;
    // SAFETY: the descriptor is valid and both results are writable.
    check(unsafe { ConvertSecurityDescriptorToStringSecurityDescriptorW(descriptor.0, SDDL_REVISION_1, PARTS, &mut text, &mut length) })?;
    let text = Local(text.cast());
    // SAFETY: the call above returned a string of `length` characters, released only when `text`
    // is dropped at the end of this function.
    let units = unsafe { std::slice::from_raw_parts(text.0.cast::<u16>(), length as usize) };
    Ok(from_wide(units))
}

fn is_private(sddl: &str) -> bool {
    let Some((owner, access)) = sddl.split_once("D:") else { return false };
    let (flags, entries) = access.split_at(access.find('(').unwrap_or(access.len()));
    let mut entries: Vec<&str> = entries.split_inclusive(')').collect();
    entries.sort_unstable();
    matches!(owner, "O:BA" | "O:SY") && flags.starts_with('P') && entries == ["(A;OICI;FA;;;BA)", "(A;OICI;FA;;;SY)"]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_exact_permissions_count_as_private() {
        assert!(is_private(PRIVATE));
        assert!(is_private("O:SYD:P(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)"));
        for other in [
            "",
            "O:BA",
            "O:BAD:",
            "O:BAD:(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)",                   // inherits from above
            "O:S-1-5-21-1-2-3-1001D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)", // owned by a user
            "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FR;;;BU)",  // readable by users
            "O:BAD:P(A;OICI;FA;;;SY)",
        ] {
            assert!(!is_private(other), "{other}");
        }
    }

    #[test]
    fn a_folder_prepared_by_somebody_else_is_refused() {
        let path = std::env::temp_dir().join(format!("rustyseek-private-{}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        let result = create_private_dir(&path);
        std::fs::remove_dir(&path).unwrap();
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    }
}
