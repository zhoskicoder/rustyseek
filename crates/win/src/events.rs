//! Events, and waiting for them.

use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::null;
use std::time::Duration;

use windows_sys::Win32::Foundation::{HANDLE, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::Threading::{CreateEventW, INFINITE, ResetEvent, SetEvent, WaitForMultipleObjects};

/// Something a thread can wait for. Once set, it stays set until it is reset.
pub struct Event(OwnedHandle);

impl Event {
    pub fn new() -> io::Result<Self> {
        // SAFETY: the security attributes and the name may be null.
        let handle = unsafe { CreateEventW(null(), 1, 0, null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the call succeeded, so this is an open handle that nobody else owns.
        Ok(Self(unsafe { OwnedHandle::from_raw_handle(handle) }))
    }

    pub fn set(&self) {
        // SAFETY: the handle is an open event.
        let ok = unsafe { SetEvent(self.0.as_raw_handle()) };
        debug_assert!(ok != 0);
    }

    pub fn reset(&self) {
        // SAFETY: the handle is an open event.
        let ok = unsafe { ResetEvent(self.0.as_raw_handle()) };
        debug_assert!(ok != 0);
    }

    pub fn is_set(&self) -> bool {
        matches!(wait(&[self], Some(Duration::ZERO)), Ok(Some(_)))
    }
}

impl AsRawHandle for Event {
    fn as_raw_handle(&self) -> HANDLE {
        self.0.as_raw_handle()
    }
}

/// Waits until at least one of the events is set and returns the position of the first one that
/// is, or `None` when the time is up. Windows allows 64 events at most.
pub fn wait(events: &[&Event], limit: Option<Duration>) -> io::Result<Option<usize>> {
    let handles: Vec<HANDLE> = events.iter().map(|event| event.as_raw_handle()).collect();
    let limit = limit.map_or(INFINITE, |limit| limit.as_micros().div_ceil(1000).min(u128::from(INFINITE - 1)) as u32);
    // SAFETY: the handles stay open while `events` is borrowed, and their number is passed.
    match unsafe { WaitForMultipleObjects(handles.len() as u32, handles.as_ptr(), 0, limit) } {
        WAIT_TIMEOUT => Ok(None),
        WAIT_FAILED => Err(io::Error::last_os_error()),
        first => Ok(Some((first - WAIT_OBJECT_0) as usize)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_wake_a_waiting_thread() {
        let (a, b) = (Event::new().unwrap(), Event::new().unwrap());
        assert_eq!(wait(&[&a, &b], Some(Duration::from_millis(1))).unwrap(), None);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(20));
                b.set();
            });
            assert_eq!(wait(&[&a, &b], None).unwrap(), Some(1));
        });
        a.set();
        assert_eq!(wait(&[&a, &b], None).unwrap(), Some(0));
        a.reset();
        assert!(b.is_set() && !a.is_set());
    }
}
