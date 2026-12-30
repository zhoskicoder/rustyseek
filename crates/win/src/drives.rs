//! News about drives: plugged in, pulled out, or about to be ejected or formatted.

use std::ffi::c_void;
use std::fs::File;
use std::io;
use std::os::windows::io::AsRawHandle;
use std::ptr::null_mut;
use std::sync::Arc;
use std::time::Duration;

use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    CM_NOTIFY_ACTION, CM_NOTIFY_ACTION_DEVICECUSTOMEVENT, CM_NOTIFY_ACTION_DEVICEINTERFACEARRIVAL, CM_NOTIFY_ACTION_DEVICEINTERFACEREMOVAL,
    CM_NOTIFY_ACTION_DEVICEQUERYREMOVE, CM_NOTIFY_EVENT_DATA, CM_NOTIFY_FILTER, CM_NOTIFY_FILTER_0_0, CM_NOTIFY_FILTER_0_1,
    CM_NOTIFY_FILTER_TYPE_DEVICEHANDLE, CM_NOTIFY_FILTER_TYPE_DEVICEINTERFACE, CM_Register_Notification, CM_Unregister_Notification,
    CR_SUCCESS, HCMNOTIFICATION, PCM_NOTIFY_CALLBACK,
};
use windows_sys::Win32::System::Ioctl::GUID_DEVINTERFACE_VOLUME;
use windows_sys::Win32::UI::WindowsAndMessaging::{GUID_IO_VOLUME_CHANGE, GUID_IO_VOLUME_LOCK};
use windows_sys::core::GUID;

use crate::{Event, wait};

/// A callback registered with Windows, and what it works on.
struct Registration<T> {
    handle: HCMNOTIFICATION,
    context: Arc<T>,
}

impl<T: Send + Sync> Registration<T> {
    /// `callback` is called on a thread of Windows' with a pointer to `context`.
    fn new(mut filter: CM_NOTIFY_FILTER, context: Arc<T>, callback: PCM_NOTIFY_CALLBACK) -> io::Result<Self> {
        filter.cbSize = size_of::<CM_NOTIFY_FILTER>() as u32;
        let mut handle = null_mut();
        // SAFETY: the filter is complete and states its size. The context stays valid until the
        // registration has ended, because this object keeps it alive and ends the registration
        // when dropped. Both callers pass a callback that expects this type of context.
        let result = unsafe { CM_Register_Notification(&filter, Arc::as_ptr(&context).cast(), callback, &mut handle) };
        if result == CR_SUCCESS {
            Ok(Self { handle, context })
        } else {
            Err(io::Error::other(format!("Windows cannot report changes of this drive (configuration manager error {result})")))
        }
    }
}

impl<T> Drop for Registration<T> {
    fn drop(&mut self) {
        // SAFETY: the registration is active, and ended only here and never inside a callback.
        // The call waits for a running callback, so afterwards nobody uses the context any more.
        unsafe { CM_Unregister_Notification(self.handle) };
    }
}

/// Sets an event whenever a volume appears or disappears. Its drive letter can follow a moment
/// later.
pub struct DriveWatch {
    _registration: Registration<Event>,
}

impl DriveWatch {
    pub fn new(event: Arc<Event>) -> io::Result<Self> {
        let mut filter = CM_NOTIFY_FILTER { FilterType: CM_NOTIFY_FILTER_TYPE_DEVICEINTERFACE, ..Default::default() };
        filter.u.DeviceInterface = CM_NOTIFY_FILTER_0_0 { ClassGuid: GUID_DEVINTERFACE_VOLUME };
        Ok(Self { _registration: Registration::new(filter, event, Some(on_volume_change))? })
    }
}

unsafe extern "system" fn on_volume_change(
    _: HCMNOTIFICATION,
    context: *const c_void,
    action: CM_NOTIFY_ACTION,
    _: *const CM_NOTIFY_EVENT_DATA,
    _: u32,
) -> u32 {
    if matches!(action, CM_NOTIFY_ACTION_DEVICEINTERFACEARRIVAL | CM_NOTIFY_ACTION_DEVICEINTERFACEREMOVAL) {
        // SAFETY: `DriveWatch` registered this function with an `Event`, which outlives the
        // registration.
        unsafe { &*context.cast::<Event>() }.set();
    }
    0
}

/// Notices when Windows wants to eject, lock or format the drive that an open file is on, which
/// fails as long as anything on it is open. Also notices when the drive gets another label.
pub struct ReleaseWatch {
    registration: Registration<Release>,
}

struct Release {
    wanted: Arc<Event>,
    done: Event,
    relabeled: Arc<Event>,
}

impl ReleaseWatch {
    /// How long Windows is kept waiting at most.
    const PATIENCE: Duration = Duration::from_secs(4);

    /// `relabeled` is set whenever the drive gets another label.
    pub fn new(file: &File, relabeled: Arc<Event>) -> io::Result<Self> {
        let mut filter = CM_NOTIFY_FILTER { FilterType: CM_NOTIFY_FILTER_TYPE_DEVICEHANDLE, ..Default::default() };
        filter.u.DeviceHandle = CM_NOTIFY_FILTER_0_1 { hTarget: file.as_raw_handle() };
        let release = Arc::new(Release { wanted: Arc::new(Event::new()?), done: Event::new()?, relabeled });
        Ok(Self { registration: Registration::new(filter, release, Some(on_file_event))? })
    }

    /// Set when everything on the drive has to be closed at once.
    pub fn wanted(&self) -> &Arc<Event> {
        &self.registration.context.wanted
    }

    /// Tells Windows, which is waiting for this, that everything has been closed.
    pub fn done(&self) {
        self.registration.context.done.set();
    }
}

unsafe extern "system" fn on_file_event(
    _: HCMNOTIFICATION,
    context: *const c_void,
    action: CM_NOTIFY_ACTION,
    data: *const CM_NOTIFY_EVENT_DATA,
    _: u32,
) -> u32 {
    // SAFETY: `ReleaseWatch` registered this function with a `Release`, which outlives the
    // registration.
    let release = unsafe { &*context.cast::<Release>() };
    let wanted = match action {
        CM_NOTIFY_ACTION_DEVICEQUERYREMOVE => true,
        CM_NOTIFY_ACTION_DEVICECUSTOMEVENT => {
            // SAFETY: Windows passes a valid structure with every event.
            let data = unsafe { &*data };
            // SAFETY: for a custom event on a file, this is the part that is filled in.
            let event = unsafe { data.u.DeviceHandle }.EventGuid;
            if same(event, GUID_IO_VOLUME_CHANGE) {
                release.relabeled.set();
            }
            same(event, GUID_IO_VOLUME_LOCK)
        }
        _ => false,
    };
    if wanted {
        release.wanted.set();
        let _ = wait(&[&release.done], Some(ReleaseWatch::PATIENCE));
    }
    0
}

fn same(a: GUID, b: GUID) -> bool {
    (a.data1, a.data2, a.data3, a.data4) == (b.data1, b.data2, b.data3, b.data4)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registrations_begin_and_end() {
        let event = Arc::new(Event::new().unwrap());
        let watch = DriveWatch::new(event.clone()).unwrap();
        assert!(!event.is_set());
        drop(watch);
        assert_eq!(Arc::strong_count(&event), 1);

        let path = std::env::temp_dir().join(format!("rustyseek-release-{}", std::process::id()));
        let file = File::create(&path).unwrap();
        let watch = ReleaseWatch::new(&file, event.clone()).unwrap();
        assert!(!watch.wanted().is_set());
        watch.done();
        drop(watch);
        drop(file);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn the_callbacks_do_what_windows_asks() {
        let event = Event::new().unwrap();
        let context: *const c_void = (&raw const event).cast();
        // SAFETY: called as Windows would, with the context the function expects.
        unsafe { on_volume_change(null_mut(), context, CM_NOTIFY_ACTION_DEVICEQUERYREMOVE, std::ptr::null(), 0) };
        assert!(!event.is_set());
        // SAFETY: as above.
        unsafe { on_volume_change(null_mut(), context, CM_NOTIFY_ACTION_DEVICEINTERFACEARRIVAL, std::ptr::null(), 0) };
        assert!(event.is_set());

        let new = || Arc::new(Event::new().unwrap());
        let release = Release { wanted: new(), done: Event::new().unwrap(), relabeled: new() };
        let ask = |action, guid| {
            release.wanted.reset();
            release.relabeled.reset();
            release.done.set();
            let mut data = CM_NOTIFY_EVENT_DATA::default();
            data.u.DeviceHandle.EventGuid = guid;
            // SAFETY: as above, with event data that is filled in.
            unsafe { on_file_event(null_mut(), (&raw const release).cast(), action, &data, 0) };
            (release.wanted.is_set(), release.relabeled.is_set())
        };
        assert_eq!(ask(CM_NOTIFY_ACTION_DEVICEQUERYREMOVE, GUID::default()), (true, false));
        assert_eq!(ask(CM_NOTIFY_ACTION_DEVICECUSTOMEVENT, GUID_IO_VOLUME_LOCK), (true, false));
        assert_eq!(ask(CM_NOTIFY_ACTION_DEVICECUSTOMEVENT, GUID_IO_VOLUME_CHANGE), (false, true));
        assert_eq!(ask(CM_NOTIFY_ACTION_DEVICECUSTOMEVENT, GUID_DEVINTERFACE_VOLUME), (false, false));
    }
}
