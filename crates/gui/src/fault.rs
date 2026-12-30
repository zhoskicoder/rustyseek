//! What happens after a mistake that Rust does not notice, above all in extensions of other companies that the
//! Windows shell loads into every program that shows icons or opens files. Windows would only end the program, and
//! the shortcut would do nothing until somebody starts it again.

use std::io;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::Diagnostics::Debug::{EXCEPTION_POINTERS, SetUnhandledExceptionFilter};
use windows::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, GetModuleFileNameW, GetModuleHandleExW,
};
use windows::Win32::System::Threading::{
    CreateProcessW, GetCurrentProcess, PROCESS_CREATION_FLAGS, PROCESS_INFORMATION, STARTUPINFOW, TerminateProcess,
};
use windows::core::{HSTRING, PCWSTR, PWSTR};

use crate::wide;

/// Everything is ready before, because hardly anything can be relied on afterwards.
struct Will {
    since: Instant,
    not_before: Duration,
    program: HSTRING,
    /// Windows wants to be able to write into it.
    command: Vec<u16>,
    file: Option<PathBuf>,
    heading: String,
}

static WILL: Mutex<Option<Will>> = Mutex::new(None);

/// After such a fault this program is started again with other arguments, unless it has lived for less than
/// `not_before`. What is known about the fault goes into `file`, below the heading.
pub fn restart_after_fault(arguments: &str, not_before: Duration, file: Option<PathBuf>, heading: &str) -> io::Result<()> {
    let program = std::env::current_exe()?;
    let command = wide(&format!("\"{}\" {arguments}", program.display()));
    let will =
        Will { since: Instant::now(), not_before, program: HSTRING::from(program.as_path()), command, file, heading: heading.into() };
    *WILL.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(will);
    // SAFETY: the function has the right form and lives as long as the program.
    unsafe { SetUnhandledExceptionFilter(Some(last_words)) };
    Ok(())
}

/// Called by Windows in the thread with the fault, instead of ending the program and reporting it to Microsoft.
///
/// # Safety
/// Only Windows may call this, with a description of the fault.
unsafe extern "system" fn last_words(info: *const EXCEPTION_POINTERS) -> i32 {
    static IS_DYING: AtomicBool = AtomicBool::new(false);
    // SAFETY: Windows passes a description that is valid until this returns.
    let (code, address) = unsafe {
        let record = &*(*info).ExceptionRecord;
        (record.ExceptionCode.0 as u32, record.ExceptionAddress)
    };
    if IS_DYING.swap(true, SeqCst) {
        // Another thread is already here, or this one has failed again.
        std::thread::sleep(Duration::from_secs(2));
    } else if let Ok(mut will) = WILL.try_lock()
        && let Some(will) = &mut *will
    {
        // First what matters most. The new copy waits for the end of this one.
        if will.since.elapsed() >= will.not_before {
            start(&will.program, &mut will.command);
        }
        if let Some(file) = &will.file {
            let text = format!("{}\nfault {code:#010X} {}\n", will.heading, place_of(address as usize));
            let _ = file.parent().map(std::fs::create_dir_all);
            let _ = std::fs::write(file, text);
        }
    }
    // SAFETY: the program cannot go on, and nothing has to be saved.
    let _ = unsafe { TerminateProcess(GetCurrentProcess(), code) };
    1
}

fn start(program: &HSTRING, command: &mut [u16]) {
    let startup = STARTUPINFOW { cb: size_of::<STARTUPINFOW>() as u32, ..Default::default() };
    let mut process = PROCESS_INFORMATION::default();
    // SAFETY: both texts end with a null, and the second one is writable. The handles are closed together with this
    // program, which ends in a moment.
    let _ = unsafe {
        let command = Some(PWSTR(command.as_mut_ptr()));
        CreateProcessW(program, command, None, None, false, PROCESS_CREATION_FLAGS(0), None, None, &startup, &mut process)
    };
}

/// `in shell32.dll at 0x1234`, to find out whose mistake it was.
fn place_of(address: usize) -> String {
    let mut module = HMODULE::default();
    let mut name = [0u16; 300];
    // SAFETY: only looks for the address, and the results are writable.
    let length = unsafe {
        let flags = GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT;
        match GetModuleHandleExW(flags, PCWSTR(address as *const u16), &mut module) {
            Ok(()) => GetModuleFileNameW(Some(module), &mut name) as usize,
            Err(_) => return format!("at {address:#X}"),
        }
    };
    let name = String::from_utf16_lossy(&name[..length]);
    format!("in {} at {:#X}", name.rsplit('\\').next().unwrap_or_default(), address - module.0 as usize)
}
