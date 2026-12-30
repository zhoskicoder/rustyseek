use std::io;
use std::marker::PhantomData;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::null_mut;
use std::sync::OnceLock;
use std::time::Duration;

use windows_sys::Win32::Foundation::FILETIME;
use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, GetProcessTimes, GetThreadPriority, OpenProcessToken, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
};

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

/// Processor time this process has used so far, on all cores together.
pub fn cpu_time() -> Duration {
    // SAFETY: takes no arguments and returns a constant that needs no closing.
    let process = unsafe { GetCurrentProcess() };
    let mut times = [FILETIME::default(); 4];
    let [created, exited, kernel, user] = &mut times;
    // SAFETY: the process is valid and all four results are writable.
    unsafe { GetProcessTimes(process, created, exited, kernel, user) };
    let ticks = |t: &FILETIME| u64::from(t.dwHighDateTime) << 32 | u64::from(t.dwLowDateTime);
    Duration::from_nanos((ticks(kernel) + ticks(user)) * 100)
}

/// While this exists, the current thread goes before those of other programs, even if they keep all processors busy.
/// For what somebody is waiting for, if it takes only a few milliseconds.
pub struct Hurry {
    before: i32,
    /// It means the thread that has made it, so it must stay there.
    _is_of_this_thread: PhantomData<*const ()>,
}

impl Hurry {
    pub fn start() -> Self {
        // SAFETY: takes no arguments and returns a constant that needs no closing.
        let thread = unsafe { GetCurrentThread() };
        // SAFETY: the handle means this thread.
        let before = unsafe { GetThreadPriority(thread) };
        // SAFETY: as above. If it fails, this thread has to wait for its turn like all others.
        unsafe { SetThreadPriority(thread, THREAD_PRIORITY_HIGHEST) };
        Self { before, _is_of_this_thread: PhantomData }
    }

    /// Until the thread ends.
    pub fn for_ever() {
        std::mem::forget(Self::start());
    }
}

impl Drop for Hurry {
    fn drop(&mut self) {
        // SAFETY: takes no arguments and returns a constant that needs no closing.
        let thread = unsafe { GetCurrentThread() };
        // SAFETY: the handle means this thread, and this is what it had before.
        unsafe { SetThreadPriority(thread, self.before) };
    }
}

/// Calls `action` on another thread when the user presses Ctrl+C or closes the console window.
/// The program ends as soon as it returns. Only the first call of this function counts.
pub fn before_exit(action: impl Fn() + Send + Sync + 'static) -> io::Result<()> {
    static ACTION: OnceLock<Box<dyn Fn() + Send + Sync>> = OnceLock::new();
    extern "system" fn on_control(_: u32) -> i32 {
        if let Some(action) = ACTION.get() {
            action();
        }
        // Not handled: Windows goes on to end the program.
        0
    }
    if ACTION.set(Box::new(action)).is_err() {
        return Ok(());
    }
    // SAFETY: the function stays valid as long as the program runs.
    super::check(unsafe { SetConsoleCtrlHandler(Some(on_control), 1) })
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use windows_sys::Win32::System::Threading::{GetCurrentThread, GetThreadPriority, THREAD_PRIORITY_HIGHEST, THREAD_PRIORITY_NORMAL};

    use super::Hurry;

    #[test]
    fn a_thread_hurries_only_as_long_as_it_should() {
        let priority = || {
            // SAFETY: takes no arguments and returns a constant that needs no closing.
            let thread = unsafe { GetCurrentThread() };
            // SAFETY: the handle means this thread.
            unsafe { GetThreadPriority(thread) }
        };
        assert_eq!(priority(), THREAD_PRIORITY_NORMAL);
        let first = Hurry::start();
        let second = Hurry::start();
        assert_eq!(priority(), THREAD_PRIORITY_HIGHEST);
        drop(second);
        assert_eq!(priority(), THREAD_PRIORITY_HIGHEST, "the first one still needs it");
        drop(first);
        assert_eq!(priority(), THREAD_PRIORITY_NORMAL);
        std::thread::spawn(move || {
            Hurry::for_ever();
            assert_eq!(priority(), THREAD_PRIORITY_HIGHEST);
        })
        .join()
        .unwrap();
    }

    #[test]
    fn processor_time_grows_with_work() {
        let (before, started) = (super::cpu_time(), Instant::now());
        while super::cpu_time() - before < Duration::from_millis(50) {
            assert!(started.elapsed() < Duration::from_secs(30));
        }
        let cores = std::thread::available_parallelism().unwrap().get() as u32;
        let step = Duration::from_millis(16);
        assert!(super::cpu_time() - before <= (started.elapsed() + step) * cores);
    }

    #[test]
    fn memory_is_reported() {
        let before = super::memory();
        assert!(before.working_set > 100_000 && before.private > 100_000);
        let block = std::hint::black_box(vec![1u8; 64 << 20]);
        // Other tests may give back a few megabytes at the same time.
        assert!(super::memory().private >= before.private + (40 << 20));
        drop(block);
    }
}
