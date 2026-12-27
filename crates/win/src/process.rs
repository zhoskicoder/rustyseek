use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::null_mut;

use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// Whether this process runs with administrator rights.
pub fn is_elevated() -> bool {
    let query = || -> io::Result<bool> {
        // SAFETY: takes no arguments and returns a constant that needs no closing.
        let process = unsafe { GetCurrentProcess() };
        let mut token = null_mut();
        // SAFETY: `process` is valid and `token` is writable.
        super::check(unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) })?;
        // SAFETY: the call above succeeded, so `token` is an open handle that nobody else owns.
        let token = unsafe { OwnedHandle::from_raw_handle(token) };
        let mut elevation = TOKEN_ELEVATION::default();
        let mut written = 0;
        // SAFETY: the buffer is a TOKEN_ELEVATION, which this information class fills, and its
        // exact size is passed.
        super::check(unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TokenElevation,
                (&raw mut elevation).cast(),
                size_of::<TOKEN_ELEVATION>() as u32,
                &mut written,
            )
        })?;
        Ok(elevation.TokenIsElevated != 0)
    };
    query().unwrap_or(false)
}

/// Memory used by this process, in bytes.
#[derive(Clone, Copy, Debug, Default)]
pub struct Memory {
    /// Physical memory in use now, as Task Manager's "working set".
    pub working_set: usize,
    pub peak_working_set: usize,
    /// Memory that belongs to this process alone, in RAM or not.
    pub private: usize,
}

pub fn memory() -> Memory {
    let mut counters = PROCESS_MEMORY_COUNTERS_EX { cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32, ..Default::default() };
    // SAFETY: takes no arguments and returns a constant that needs no closing.
    let process = unsafe { GetCurrentProcess() };
    // SAFETY: the extended structure begins with the basic one the function is declared with, and
    // `cb` tells it the full size.
    let ok = unsafe { K32GetProcessMemoryInfo(process, (&raw mut counters).cast(), counters.cb) };
    if ok == 0 {
        return Memory::default();
    }
    Memory { working_set: counters.WorkingSetSize, peak_working_set: counters.PeakWorkingSetSize, private: counters.PrivateUsage }
}

#[cfg(test)]
mod tests {
    #[test]
    fn memory_is_reported() {
        let before = super::memory();
        assert!(before.working_set > 100_000 && before.private > 100_000);
        let block = std::hint::black_box(vec![1u8; 64 << 20]);
        assert!(super::memory().private >= before.private + (60 << 20));
        drop(block);
    }
}
