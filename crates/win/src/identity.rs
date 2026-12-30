//! Who somebody is, and what they may do.

use std::fs::File;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{ERROR_NO_TOKEN, ERROR_NOT_ALL_ASSIGNED, HANDLE, LocalFree};
use windows_sys::Win32::Security::Authorization::{ConvertSidToStringSidW, GetSecurityInfo, SE_FILE_OBJECT, SE_OBJECT_TYPE};
use windows_sys::Win32::Security::{
    AccessCheck, AdjustTokenPrivileges, DACL_SECURITY_INFORMATION, DuplicateToken, GENERIC_MAPPING, GROUP_SECURITY_INFORMATION,
    GetSecurityDescriptorLength, GetTokenInformation, LABEL_SECURITY_INFORMATION, LookupPrivilegeValueW, OWNER_SECURITY_INFORMATION, PSID,
    SE_PRIVILEGE_ENABLED, SecurityIdentification, TOKEN_ADJUST_PRIVILEGES, TOKEN_DUPLICATE, TOKEN_PRIVILEGES, TOKEN_QUERY, TOKEN_USER,
    TokenUser,
};
use windows_sys::Win32::Storage::FileSystem as fs;
use windows_sys::Win32::System::RemoteDesktop::{
    WTS_SESSION_INFOW, WTSActive, WTSConnected, WTSDisconnected, WTSEnumerateSessionsW, WTSFreeMemory, WTSQueryUserToken,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

use crate::{check, from_wide, wide};

/// Memory that Windows allocated for a result.
pub(crate) struct Local(pub *mut std::ffi::c_void);

impl Drop for Local {
    fn drop(&mut self) {
        // SAFETY: the pointer was returned by a call that documents LocalFree as its release
        // function, and it is released only here.
        unsafe { LocalFree(self.0) };
    }
}

pub(crate) fn own_token(access: u32) -> io::Result<OwnedHandle> {
    // SAFETY: takes no arguments and returns a constant that needs no closing.
    let process = unsafe { GetCurrentProcess() };
    let mut token = null_mut();
    // SAFETY: `process` is valid and `token` is writable.
    check(unsafe { OpenProcessToken(process, access, &mut token) })?;
    // SAFETY: the call above succeeded, so `token` is an open handle that nobody else owns.
    Ok(unsafe { OwnedHandle::from_raw_handle(token) })
}

/// Stands for a user and their groups.
pub struct Token(OwnedHandle);

impl Token {
    pub(crate) fn new(handle: OwnedHandle) -> Self {
        Self(handle)
    }

    /// The user this program runs as.
    pub fn own() -> io::Result<Self> {
        let token = own_token(TOKEN_QUERY | TOKEN_DUPLICATE)?;
        let mut copy = null_mut();
        // Only a copy of this kind can be used to ask what the user may do.
        // SAFETY: the token is open with the right to duplicate it, and `copy` is writable.
        check(unsafe { DuplicateToken(token.as_raw_handle(), SecurityIdentification, &mut copy) })?;
        // SAFETY: the call above succeeded, so `copy` is an open handle that nobody else owns.
        Ok(Self(unsafe { OwnedHandle::from_raw_handle(copy) }))
    }

    /// The user's number in text form: `S-1-5-21-...`.
    pub fn user(&self) -> io::Result<String> {
        /// A TOKEN_USER and the longest number there can be need less than 100 bytes.
        const ROOM: usize = 256;
        let mut buffer = [0u64; ROOM / 8];
        let mut written = 0;
        // SAFETY: the buffer has the size that is passed, and is aligned for a TOKEN_USER.
        check(unsafe { GetTokenInformation(self.0.as_raw_handle(), TokenUser, buffer.as_mut_ptr().cast(), ROOM as u32, &mut written) })?;
        // SAFETY: the call above has put a TOKEN_USER at the beginning of the buffer.
        let user = unsafe { buffer.as_ptr().cast::<TOKEN_USER>().read() };
        // The number itself is in the buffer too, which is still there.
        sid_text(user.User.Sid)
    }

    /// Whether this user may list a folder with these permissions.
    pub fn may_list(&self, permissions: &Permissions) -> bool {
        const MAPPING: GENERIC_MAPPING = GENERIC_MAPPING {
            GenericRead: fs::FILE_GENERIC_READ,
            GenericWrite: fs::FILE_GENERIC_WRITE,
            GenericExecute: fs::FILE_GENERIC_EXECUTE,
            GenericAll: fs::FILE_ALL_ACCESS,
        };
        // Room for the privileges that were used, which nobody wants to know.
        let mut privileges = [0u64; 32];
        let mut room = size_of_val(&privileges) as u32;
        let (mut granted, mut is_granted) = (0, 0);
        // SAFETY: the descriptor is complete and valid as long as `permissions` is borrowed, the token
        // is one for impersonation, and all results are writable with the size that is passed.
        let ok = unsafe {
            AccessCheck(
                permissions.0.0,
                self.0.as_raw_handle(),
                fs::FILE_LIST_DIRECTORY,
                &MAPPING,
                privileges.as_mut_ptr().cast(),
                &mut room,
                &mut granted,
                &mut is_granted,
            )
        };
        ok != 0 && is_granted != 0
    }
}

/// `sid` must come from a result of Windows that is still there.
fn sid_text(sid: PSID) -> io::Result<String> {
    let mut text = null_mut();
    // SAFETY: `sid` is valid according to the caller, and `text` is writable.
    check(unsafe { ConvertSidToStringSidW(sid, &mut text) })?;
    let text = Local(text.cast());
    let units = text.0.cast::<u16>();
    // The longest possible one has less than 200 characters.
    let mut copy = Vec::new();
    while copy.last() != Some(&0) {
        // SAFETY: the text ends with a null, and nothing after that is looked at.
        let unit = unsafe { units.add(copy.len()) };
        // SAFETY: as above.
        copy.push(unsafe { unit.read() });
    }
    Ok(from_wide(&copy))
}

/// Owner, group and access list of a file or folder.
pub struct Permissions(Local);

impl Permissions {
    /// `file` must have been opened with the right to read them; see
    /// [`open_for_permissions`](crate::open_for_permissions).
    pub fn of(file: &File) -> io::Result<Self> {
        const PARTS: u32 = OWNER_SECURITY_INFORMATION | GROUP_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
        // With the label, a folder can also be closed to programs that Windows trusts less.
        let with_label = descriptor(file.as_raw_handle(), SE_FILE_OBJECT, PARTS | LABEL_SECURITY_INFORMATION);
        with_label.or_else(|_| descriptor(file.as_raw_handle(), SE_FILE_OBJECT, PARTS)).map(Self)
    }

    /// Two folders for which these are the same have the same permissions.
    pub fn bytes(&self) -> &[u8] {
        // SAFETY: the descriptor is valid until `self` is dropped.
        let length = unsafe { GetSecurityDescriptorLength(self.0.0) };
        // SAFETY: Windows returned it in one piece of this length.
        unsafe { std::slice::from_raw_parts(self.0.0.cast(), length as usize) }
    }
}

/// Reads parts of the security descriptor of something that is open with the right to do so.
pub(crate) fn descriptor(object: HANDLE, kind: SE_OBJECT_TYPE, parts: u32) -> io::Result<Local> {
    let mut descriptor = null_mut();
    // SAFETY: the handle is open and `descriptor` is writable. The pointers into the descriptor are
    // not wanted and may be null.
    let status = unsafe { GetSecurityInfo(object, kind, parts, null_mut(), null_mut(), null_mut(), null_mut(), &mut descriptor) };
    if status == 0 { Ok(Local(descriptor)) } else { Err(io::Error::from_raw_os_error(status as i32)) }
}

/// Lets this program make use of rights that it has, but that are switched off at first. Fails if it
/// does not have all of them.
pub fn use_privileges(names: &[&str]) -> io::Result<()> {
    let token = own_token(TOKEN_ADJUST_PRIVILEGES)?;
    for name in names {
        let mut wanted = TOKEN_PRIVILEGES { PrivilegeCount: 1, ..Default::default() };
        wanted.Privileges[0].Attributes = SE_PRIVILEGE_ENABLED;
        // SAFETY: the name is null-terminated, the result is writable, and no computer means this one.
        check(unsafe { LookupPrivilegeValueW(std::ptr::null(), wide(name).as_ptr(), &mut wanted.Privileges[0].Luid) })?;
        // SAFETY: the token is open with the right to change this, `wanted` holds as many as it says,
        // and the previous state is not wanted.
        check(unsafe { AdjustTokenPrivileges(token.as_raw_handle(), 0, &wanted, 0, null_mut(), null_mut()) })?;
        // It also succeeds if there was nothing it could do.
        let result = io::Error::last_os_error();
        if result.raw_os_error() == Some(ERROR_NOT_ALL_ASSIGNED as i32) {
            return Err(result);
        }
    }
    Ok(())
}

/// Everybody who is signed in at this PC, whether or not their desktop is on the screen. Only for a
/// service that runs as SYSTEM.
pub fn signed_in_users() -> io::Result<Vec<String>> {
    struct Sessions(*mut WTS_SESSION_INFOW);
    impl Drop for Sessions {
        fn drop(&mut self) {
            // SAFETY: Windows returned the list with this as its release function.
            unsafe { WTSFreeMemory(self.0.cast()) };
        }
    }
    let (mut list, mut count) = (null_mut(), 0);
    // SAFETY: no server means this PC, and both results are writable.
    check(unsafe { WTSEnumerateSessionsW(null_mut(), 0, 1, &mut list, &mut count) })?;
    let list = Sessions(list);
    let mut users = Vec::new();
    for i in 0..count as usize {
        // SAFETY: the list has `count` elements.
        let session = unsafe { list.0.add(i) };
        // SAFETY: the list is released after this loop.
        let WTS_SESSION_INFOW { SessionId: number, State: state, .. } = unsafe { session.read() };
        if ![WTSActive, WTSConnected, WTSDisconnected].contains(&state) {
            continue;
        }
        let mut token = null_mut();
        // SAFETY: `token` is writable.
        if let Err(error) = check(unsafe { WTSQueryUserToken(number, &mut token) }) {
            /// The session has just ended.
            const ENDED: [i32; 2] = [2, 7022];
            match error.raw_os_error() {
                // Nobody has signed in there yet.
                Some(code) if code == ERROR_NO_TOKEN as i32 || ENDED.contains(&code) => continue,
                _ => return Err(error),
            }
        }
        // SAFETY: the call above succeeded, so `token` is an open handle that nobody else owns.
        let user = Token(unsafe { OwnedHandle::from_raw_handle(token) }).user()?;
        if !users.contains(&user) {
            users.push(user);
        }
    }
    Ok(users)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{open_folder, open_for_permissions};
    use std::path::Path;

    #[test]
    fn a_user_may_list_what_windows_lets_them_list() {
        let me = Token::own().unwrap();
        assert!(me.user().unwrap().starts_with("S-1-"));
        let windows = std::env::var("SystemRoot").unwrap();
        // Compared with Windows' own answer for everything at the top of the drive and in its own folder.
        let mut kinds = [0; 2];
        for entry in std::fs::read_dir(r"C:\").unwrap().chain(std::fs::read_dir(windows).unwrap()).flatten() {
            let path = entry.path();
            if !entry.file_type().unwrap().is_dir() {
                continue;
            }
            // Some do not even let everybody read their permissions.
            let Ok(folder) = open_for_permissions(&path) else { continue };
            let expected = std::fs::read_dir(&path).is_ok();
            assert_eq!(me.may_list(&Permissions::of(&folder).unwrap()), expected, "{}", path.display());
            kinds[usize::from(expected)] += 1;
        }
        assert!(kinds[1] > 10, "{kinds:?}");
    }

    #[test]
    fn a_folder_closed_to_everybody_is_closed_to_the_user() {
        let folder = std::env::temp_dir().join(format!("rustyseek-closed-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let may_list = || Token::own().unwrap().may_list(&Permissions::of(&open_for_permissions(&folder).unwrap()).unwrap());
        let before = may_list();
        // Everybody may still read the permissions, but not the contents.
        let icacls = |rule: &[&str]| std::process::Command::new("icacls").arg(&folder).args(rule).output().unwrap().status.success();
        assert!(icacls(&["/deny", "*S-1-1-0:(RD)"]));
        let after = may_list();
        assert!(icacls(&["/remove:d", "*S-1-1-0"]));
        std::fs::remove_dir(&folder).unwrap();
        assert_eq!((before, after), (true, false));
    }

    #[test]
    fn labels_count_too() {
        let of = |text: &str| Permissions(crate::security::from_text(text).unwrap());
        let me = Token::own().unwrap();
        assert!(me.may_list(&of("O:BAG:BAD:(A;;FA;;;WD)")));
        assert!(me.may_list(&of("O:BAG:BAD:(A;;FA;;;WD)S:(ML;;NR;;;ME)")));
        // Not to be read by programs without administrator rights, whoever they belong to.
        assert_eq!(me.may_list(&of("O:BAG:BAD:(A;;FA;;;WD)S:(ML;;NR;;;HI)")), crate::is_elevated());
        // The folder for programs with few rights has one, and its descriptor contains it.
        let low = Path::new(&std::env::var("LOCALAPPDATA").unwrap()).with_file_name("LocalLow");
        let permissions = Permissions::of(&open_for_permissions(low).unwrap()).unwrap();
        let text = crate::security::to_text(&permissions.0, LABEL_SECURITY_INFORMATION).unwrap();
        assert!(text.contains("ML") && text.contains("LW") && me.may_list(&permissions), "{text}");
    }

    #[test]
    fn equal_permissions_have_equal_bytes() {
        let folder = std::env::temp_dir().join(format!("rustyseek-permissions-{}", std::process::id()));
        let of = |path: &Path| Permissions::of(&open_for_permissions(path).unwrap()).unwrap().bytes().to_vec();
        let paths = [folder.join("a"), folder.join("b")];
        paths.iter().for_each(|path| std::fs::create_dir_all(path).unwrap());
        let bytes = paths.each_ref().map(|path| of(path));
        let others = of(Path::new(&std::env::var("SystemRoot").unwrap()));
        std::fs::remove_dir_all(&folder).unwrap();
        assert!(bytes[0] == bytes[1] && bytes[0] != others && bytes[0].len() > 40);
    }

    #[test]
    fn permissions_need_the_right_to_read_them() {
        assert!(Permissions::of(&open_folder(std::env::temp_dir()).unwrap()).is_err());
    }

    #[test]
    fn rights_that_nobody_has_cannot_be_used() {
        assert!(use_privileges(&["SeNoSuchPrivilege"]).is_err());
        use_privileges(&["SeChangeNotifyPrivilege"]).unwrap();
    }
}
