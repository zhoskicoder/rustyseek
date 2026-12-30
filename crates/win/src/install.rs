//! What a program needs to install and remove others.

use std::ffi::{OsStr, c_void};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::time::Duration;

use windows_sys::Win32::Foundation::{ERROR_NOT_FOUND, WAIT_OBJECT_0};
use windows_sys::Win32::Security::{
    DuplicateTokenEx, SecurityImpersonation, TOKEN_ADJUST_DEFAULT, TOKEN_ADJUST_SESSIONID, TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE,
    TOKEN_QUERY, TokenPrimary,
};
use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_DELAY_UNTIL_REBOOT, MoveFileExW};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock, SetEnvironmentVariableW};
use windows_sys::Win32::System::LibraryLoader::{LOAD_LIBRARY_SEARCH_SYSTEM32, SetDefaultDllDirectories};
use windows_sys::Win32::System::ProcessStatus::K32EnumProcesses;
use windows_sys::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;
use windows_sys::Win32::System::Threading::{
    CREATE_UNICODE_ENVIRONMENT, CreateProcessWithTokenW, OpenProcess, OpenProcessToken, PROCESS_INFORMATION,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, QueryFullProcessImageNameW, STARTUPINFOW, TerminateProcess,
    WaitForSingleObject,
};
use windows_sys::Win32::UI::Shell::{
    FOLDERID_CommonPrograms, FOLDERID_ProgramData, FOLDERID_ProgramFiles, FOLDERID_Windows, SHGetKnownFolderPath,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow, GetShellWindow, GetWindowThreadProcessId};

use crate::{check, from_wide, wide};

/// Folders that Windows knows. A program with administrator rights must not ask the environment for
/// them, because every user can change that for themself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Known {
    ProgramFiles,
    ProgramData,
    /// The start menu of all users.
    StartMenu,
    Windows,
}

pub fn known_folder(folder: Known) -> io::Result<PathBuf> {
    let id = match folder {
        Known::ProgramFiles => FOLDERID_ProgramFiles,
        Known::ProgramData => FOLDERID_ProgramData,
        Known::StartMenu => FOLDERID_CommonPrograms,
        Known::Windows => FOLDERID_Windows,
    };
    let mut path = null_mut();
    // SAFETY: the ID is readable, no token means this user, and `path` is writable.
    let result = unsafe { SHGetKnownFolderPath(&id, 0, null_mut(), &mut path) };
    let mut units = Vec::new();
    if result >= 0 {
        while units.last() != Some(&0) {
            // SAFETY: the path ends with a null, and nothing after that is looked at.
            let unit = unsafe { path.add(units.len()) };
            // SAFETY: as above.
            units.push(unsafe { unit.read() });
        }
    }
    // SAFETY: the memory comes from the call above. It may be null, and has to be freed after errors too.
    unsafe { CoTaskMemFree(path.cast()) };
    if result < 0 { Err(io::Error::from_raw_os_error(result)) } else { Ok(from_wide(&units).into()) }
}

/// Corrects the variables by which Windows itself finds some [folders](known_folder). Every user can change them
/// for all their programs, also for those that run with administrator rights. Has to be called before anything
/// asks for a folder, and while there is only one thread.
pub fn correct_environment() -> io::Result<()> {
    let mut units = [0; 260];
    // SAFETY: the buffer has the length that is passed.
    let length = unsafe { GetSystemWindowsDirectoryW(units.as_mut_ptr(), units.len() as u32) } as usize;
    if length == 0 || length >= units.len() {
        return Err(io::Error::last_os_error());
    }
    let windows = from_wide(&units);
    let drive = windows.get(..2).ok_or(io::ErrorKind::InvalidData)?;
    for (name, value) in [("SystemDrive", drive), ("SystemRoot", &windows), ("windir", &windows)] {
        set_variable(name, value)?;
    }
    // Windows works this one out from the drive, and the start menu from this one.
    let data = known_folder(Known::ProgramData)?.display().to_string();
    ["ProgramData", "ALLUSERSPROFILE"].iter().try_for_each(|name| set_variable(name, &data))
}

fn set_variable(name: &str, value: &str) -> io::Result<()> {
    // SAFETY: both texts are null-terminated.
    check(unsafe { SetEnvironmentVariableW(wide(name).as_ptr(), wide(value).as_ptr()) })
}

/// From now on, libraries are looked for only in the folder of Windows, unless somebody asks for another one.
/// Otherwise a file next to a program that runs as administrator could take part in it.
pub fn only_system_libraries() {
    // SAFETY: only passes a number. If it fails, everything is as before.
    unsafe { SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32) };
}

/// Lets Windows delete a file or an empty folder when it starts the next time. Needs administrator
/// rights.
pub fn delete_at_restart(path: &Path) -> io::Result<()> {
    // SAFETY: the path is null-terminated, and no new name means that it is to be deleted.
    check(unsafe { MoveFileExW(wide_path(path.as_os_str()).as_ptr(), null(), MOVEFILE_DELAY_UNTIL_REBOOT) })
}

fn wide_path(path: &OsStr) -> Vec<u16> {
    path.encode_wide().chain([0]).collect()
}

/// Another running program.
pub struct Process(OwnedHandle);

impl Process {
    /// `None` if it does not exist or belongs to somebody else.
    fn open(id: u32, access: u32) -> Option<Self> {
        // SAFETY: only passes numbers.
        let handle = unsafe { OpenProcess(access, 0, id) };
        // SAFETY: a handle that is not null is open, and nobody else owns it.
        (!handle.is_null()).then(|| Self(unsafe { OwnedHandle::from_raw_handle(handle) }))
    }

    fn program(&self) -> Option<PathBuf> {
        /// The longest path that Windows allows.
        const ROOM: usize = 32_768;
        let mut units = vec![0; ROOM];
        let mut length = ROOM as u32;
        // SAFETY: the process is open with the right to ask, and the buffer has the length that is passed.
        check(unsafe { QueryFullProcessImageNameW(self.0.as_raw_handle(), 0, units.as_mut_ptr(), &mut length) }).ok()?;
        Some(from_wide(&units).into())
    }

    /// Returns whether it has ended.
    pub fn wait(&self, patience: Duration) -> bool {
        // SAFETY: the process is open with the right to wait for it.
        unsafe { WaitForSingleObject(self.0.as_raw_handle(), patience.as_millis() as u32) == WAIT_OBJECT_0 }
    }

    /// Ends it without asking.
    pub fn end(&self) -> io::Result<()> {
        // SAFETY: the process is open with the right to end it.
        check(unsafe { TerminateProcess(self.0.as_raw_handle(), 1) })
    }
}

/// All running copies of a program that this one may look at.
pub fn running_copies(program: &Path) -> Vec<Process> {
    /// More than any PC runs.
    const ROOM: usize = 16_384;
    let mut ids = vec![0u32; ROOM];
    let mut bytes = 0;
    // SAFETY: the buffer has the size that is passed, and `bytes` is writable.
    if unsafe { K32EnumProcesses(ids.as_mut_ptr(), size_of_val(&ids[..]) as u32, &mut bytes) } == 0 {
        return Vec::new();
    }
    ids.truncate(bytes as usize / size_of::<u32>());
    let own = std::process::id();
    let is_same = |other: PathBuf| other.as_os_str().eq_ignore_ascii_case(program.as_os_str());
    let access = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE | PROCESS_TERMINATE;
    let all = ids.into_iter().filter(|id| *id != 0 && *id != own).filter_map(|id| Process::open(id, access));
    all.filter(|process| process.program().is_some_and(is_same)).collect()
}

/// The variables that a user gets when they sign in.
struct Variables(*mut c_void);

impl Variables {
    /// `token` must be open with the rights to ask and to duplicate it.
    fn of(token: &OwnedHandle) -> io::Result<Self> {
        let mut block = null_mut();
        // SAFETY: `block` is writable, and the token is open. Nothing is taken over from this program.
        check(unsafe { CreateEnvironmentBlock(&mut block, token.as_raw_handle(), 0) })?;
        Ok(Self(block))
    }
}

impl Drop for Variables {
    fn drop(&mut self) {
        // SAFETY: the block comes from the call above, and is released only here.
        unsafe { DestroyEnvironmentBlock(self.0) };
    }
}

/// Starts a program with the ordinary rights of the user who is signed in, although this one runs with
/// those of an administrator. It gets the same rights as the desktop.
pub fn start_as_user(program: &Path, args: &str) -> io::Result<Process> {
    // SAFETY: takes no arguments.
    let desktop = unsafe { GetShellWindow() };
    let mut id = 0;
    // SAFETY: a window that is null or gone gives no process, and `id` is writable.
    unsafe { GetWindowThreadProcessId(desktop, &mut id) };
    let missing = || io::Error::from_raw_os_error(ERROR_NOT_FOUND as i32);
    let shell = if id == 0 { None } else { Process::open(id, PROCESS_QUERY_LIMITED_INFORMATION) }.ok_or_else(missing)?;
    let mut token = null_mut();
    // SAFETY: the process is open with the right to ask, and `token` is writable.
    check(unsafe { OpenProcessToken(shell.0.as_raw_handle(), TOKEN_DUPLICATE, &mut token) })?;
    // SAFETY: the call above succeeded, so `token` is an open handle that nobody else owns.
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    let access = TOKEN_QUERY | TOKEN_ASSIGN_PRIMARY | TOKEN_DUPLICATE | TOKEN_ADJUST_DEFAULT | TOKEN_ADJUST_SESSIONID;
    let mut copy = null_mut();
    // SAFETY: the token is open with the right to duplicate it, and `copy` is writable.
    check(unsafe { DuplicateTokenEx(token.as_raw_handle(), access, null(), SecurityImpersonation, TokenPrimary, &mut copy) })?;
    // SAFETY: as for the first one.
    let copy = unsafe { OwnedHandle::from_raw_handle(copy) };
    // The administrator can be somebody else, and then theirs would lead to the wrong folders.
    let variables = Variables::of(&copy)?;
    let program = program.to_str().ok_or(io::ErrorKind::InvalidInput)?;
    // Windows may write into the command line.
    let mut command = wide(&format!("\"{program}\" {args}"));
    let startup = STARTUPINFOW { cb: size_of::<STARTUPINFOW>() as u32, ..Default::default() };
    let mut process = PROCESS_INFORMATION::default();
    // Windows only lets a program take the keyboard if the one that the user has just clicked allows it. This one
    // starts the program through a service, so it cannot pass that on in the usual way.
    // SAFETY: only passes a number. It fails if this program has not been clicked, and then nothing changes.
    unsafe { AllowSetForegroundWindow(ASFW_ANY) };
    // SAFETY: the token may be used for this, all texts are null-terminated, the variables are in the form that is
    // announced, and the structures are complete.
    check(unsafe {
        CreateProcessWithTokenW(
            copy.as_raw_handle(),
            0,
            wide(program).as_ptr(),
            command.as_mut_ptr(),
            CREATE_UNICODE_ENVIRONMENT,
            variables.0,
            null(),
            &startup,
            &mut process,
        )
    })?;
    // SAFETY: the call above succeeded, so both are open handles that nobody else owns.
    drop(unsafe { OwnedHandle::from_raw_handle(process.hThread) });
    // SAFETY: as above.
    Ok(Process(unsafe { OwnedHandle::from_raw_handle(process.hProcess) }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_are_known() {
        for (folder, variable) in
            [(Known::ProgramFiles, "ProgramFiles"), (Known::ProgramData, "ProgramData"), (Known::Windows, "SystemRoot")]
        {
            let expected = std::env::var(variable).unwrap();
            assert!(known_folder(folder).unwrap().as_os_str().eq_ignore_ascii_case(&expected), "{folder:?}");
        }
        assert!(known_folder(Known::StartMenu).unwrap().ends_with(r"Start Menu\Programs"));
    }

    /// Run by the test below, as a program of somebody who has changed these variables.
    #[test]
    #[ignore = "it needs a wrong environment"]
    fn in_a_wrong_environment() {
        correct_environment().unwrap();
        let windows = known_folder(Known::Windows).unwrap();
        assert!(std::env::var("SystemRoot").unwrap().eq_ignore_ascii_case(windows.to_str().unwrap()));
        for folder in [Known::ProgramFiles, Known::ProgramData, Known::StartMenu] {
            let folder = known_folder(folder).unwrap();
            assert!(folder.is_dir() && !folder.starts_with("Q:"), "{}", folder.display());
        }
        println!("all is well");
    }

    #[test]
    fn nobody_can_redirect_folders_with_variables() {
        let program = std::env::current_exe().unwrap();
        let mut child = std::process::Command::new(program);
        child.args(["--exact", "install::tests::in_a_wrong_environment", "--ignored", "--nocapture"]);
        for (name, value) in [("SystemDrive", "Q:"), ("ProgramData", r"Q:\trap"), ("ALLUSERSPROFILE", r"Q:\trap"), ("windir", r"Q:\trap")] {
            child.env(name, value);
        }
        let output = child.output().unwrap();
        assert!(output.status.success() && String::from_utf8_lossy(&output.stdout).contains("all is well"), "{output:?}");
    }

    #[test]
    fn a_user_has_their_own_variables() {
        let variables = Variables::of(&crate::identity::own_token(TOKEN_QUERY | TOKEN_DUPLICATE).unwrap()).unwrap();
        let mut units: Vec<u16> = Vec::new();
        while !units.ends_with(&[0, 0]) {
            // SAFETY: the block ends with two nulls, and nothing after them is looked at.
            let unit = unsafe { variables.0.cast::<u16>().add(units.len()) };
            // SAFETY: as above.
            units.push(unsafe { unit.read() });
        }
        let all: Vec<String> = units.split(|unit| *unit == 0).map(|one| String::from_utf16_lossy(one).to_lowercase()).collect();
        for name in ["LOCALAPPDATA", "USERPROFILE", "SystemRoot"] {
            let expected = format!("{name}={}", std::env::var(name).unwrap()).to_lowercase();
            assert!(all.contains(&expected), "{name}");
        }
    }

    #[test]
    fn running_programs_are_found_and_ended() {
        let program = known_folder(Known::Windows).unwrap().join(r"System32\ping.exe");
        // Its own copy, so that nobody else's is ended.
        let copy = std::env::temp_dir().join(format!("rustyseek ping {}.exe", std::process::id()));
        std::fs::copy(program, &copy).unwrap();
        assert!(running_copies(&copy).is_empty());
        let mut child =
            std::process::Command::new(&copy).args(["-n", "30", "127.0.0.1"]).stdout(std::process::Stdio::null()).spawn().unwrap();
        let found = running_copies(&copy);
        assert!(found.len() == 1 && !found[0].wait(Duration::from_millis(10)));
        found[0].end().unwrap();
        assert!(found[0].wait(Duration::from_secs(10)));
        child.wait().unwrap();
        std::fs::remove_file(copy).unwrap();
    }
}
