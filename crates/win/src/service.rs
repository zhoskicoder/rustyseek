//! Running as a Windows service, and installing and removing one.

use std::ffi::c_void;
use std::io;
use std::ptr::{null, null_mut};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    ERROR_CALL_NOT_IMPLEMENTED, ERROR_SERVICE_ALREADY_RUNNING, ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SERVICE_NOT_ACTIVE, NO_ERROR,
};
use windows_sys::Win32::Security::DACL_SECURITY_INFORMATION;
use windows_sys::Win32::System::Services as sc;

use crate::security::from_text;
use crate::{Event, check, wide};

/// What Windows tells a service.
#[derive(Clone)]
pub struct Signals {
    /// Set when it has to end.
    pub stop: Arc<Event>,
    /// Set when somebody signs in or out.
    pub sessions: Arc<Event>,
}

impl Signals {
    pub fn new() -> io::Result<Self> {
        Ok(Self { stop: Arc::new(Event::new()?), sessions: Arc::new(Event::new()?) })
    }
}

type Main = fn(&Signals) -> Result<(), String>;

struct Running {
    main: Main,
    name: Vec<u16>,
    signals: Signals,
    /// A SERVICE_STATUS_HANDLE, once Windows has given out one.
    status: OnceLock<usize>,
}

static RUNNING: OnceLock<Running> = OnceLock::new();

/// Runs `main` as the service with this name. Fails if the program was not started by Windows as a
/// service. Only the first call counts.
pub fn run_service(name: &str, main: Main) -> io::Result<()> {
    let running = Running { main, name: wide(name), signals: Signals::new()?, status: OnceLock::new() };
    let running = RUNNING.get_or_init(|| running);
    let table = [
        sc::SERVICE_TABLE_ENTRYW { lpServiceName: running.name.as_ptr().cast_mut(), lpServiceProc: Some(service_main) },
        sc::SERVICE_TABLE_ENTRYW { lpServiceName: null_mut(), lpServiceProc: None },
    ];
    // SAFETY: the table ends with an empty entry, and the name in it stays valid as long as the
    // program runs. The call returns when the service has ended.
    check(unsafe { sc::StartServiceCtrlDispatcherW(table.as_ptr()) })
}

extern "system" fn service_main(_: u32, _: *mut *mut u16) {
    let Some(running) = RUNNING.get() else { return };
    // SAFETY: the name is null-terminated, and the function stays valid as long as the program runs.
    let status = unsafe { sc::RegisterServiceCtrlHandlerExW(running.name.as_ptr(), Some(on_control), null()) };
    if status.is_null() || running.status.set(status as usize).is_err() {
        return;
    }
    report(running, sc::SERVICE_RUNNING, NO_ERROR);
    let result = (running.main)(&running.signals);
    // Any code will do. It makes Windows start the service again after a while.
    report(running, sc::SERVICE_STOPPED, if result.is_ok() { NO_ERROR } else { 1 });
}

fn report(running: &Running, state: u32, code: u32) {
    let Some(handle) = running.status.get() else { return };
    let accepted = sc::SERVICE_ACCEPT_STOP | sc::SERVICE_ACCEPT_PRESHUTDOWN | sc::SERVICE_ACCEPT_SESSIONCHANGE;
    let status = sc::SERVICE_STATUS {
        dwServiceType: sc::SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == sc::SERVICE_RUNNING { accepted } else { 0 },
        dwWin32ExitCode: code,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        // Saving the index takes a few seconds.
        dwWaitHint: if state == sc::SERVICE_STOP_PENDING { 30_000 } else { 0 },
    };
    // SAFETY: the handle is that of this service, and the status is complete.
    unsafe { sc::SetServiceStatus(*handle as sc::SERVICE_STATUS_HANDLE, &status) };
}

extern "system" fn on_control(control: u32, _: u32, _: *mut c_void, _: *mut c_void) -> u32 {
    let Some(running) = RUNNING.get() else { return ERROR_CALL_NOT_IMPLEMENTED };
    match control {
        sc::SERVICE_CONTROL_STOP | sc::SERVICE_CONTROL_PRESHUTDOWN => {
            report(running, sc::SERVICE_STOP_PENDING, NO_ERROR);
            running.signals.stop.set();
        }
        sc::SERVICE_CONTROL_SESSIONCHANGE => running.signals.sessions.set(),
        sc::SERVICE_CONTROL_INTERROGATE => {}
        _ => return ERROR_CALL_NOT_IMPLEMENTED,
    }
    NO_ERROR
}

struct Handle(sc::SC_HANDLE);

impl Handle {
    fn new(handle: sc::SC_HANDLE) -> io::Result<Self> {
        if handle.is_null() { Err(io::Error::last_os_error()) } else { Ok(Self(handle)) }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: the handle is open and closed only here.
        unsafe { sc::CloseServiceHandle(self.0) };
    }
}

fn manager(access: u32) -> io::Result<Handle> {
    // SAFETY: no names mean this PC and its usual list of services.
    Handle::new(unsafe { sc::OpenSCManagerW(null(), null(), access) })
}

/// `None` if there is no such service.
fn open(name: &str, access: u32) -> io::Result<Option<Handle>> {
    let manager = manager(sc::SC_MANAGER_CONNECT)?;
    // SAFETY: the manager is open and the name is null-terminated.
    match Handle::new(unsafe { sc::OpenServiceW(manager.0, wide(name).as_ptr(), access) }) {
        Ok(service) => Ok(Some(service)),
        Err(error) if error.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST as i32) => Ok(None),
        Err(error) => Err(error),
    }
}

/// How a service is to be installed.
pub struct ServiceSpec<'a> {
    pub name: &'a str,
    pub title: &'a str,
    pub description: &'a str,
    /// The program, in quotation marks if its path contains spaces.
    pub command: &'a str,
    /// The only rights it keeps of the many that the account SYSTEM has.
    pub privileges: &'a [&'a str],
}

/// Installs a service that Windows starts by itself, or brings an installed one up to date. Needs
/// administrator rights.
pub fn install_service(spec: &ServiceSpec) -> io::Result<()> {
    let [name, title, command] = [spec.name, spec.title, spec.command].map(wide);
    /// The standard right to change permissions.
    const WRITE_DAC: u32 = 0x4_0000;
    let access = sc::SERVICE_CHANGE_CONFIG | sc::SERVICE_START | WRITE_DAC;
    let service = match open(spec.name, access)? {
        Some(service) => {
            // SAFETY: the service is open with the right to change it, and all text is null-terminated.
            check(unsafe {
                sc::ChangeServiceConfigW(
                    service.0,
                    sc::SERVICE_WIN32_OWN_PROCESS,
                    sc::SERVICE_AUTO_START,
                    sc::SERVICE_ERROR_NORMAL,
                    command.as_ptr(),
                    null(),
                    null_mut(),
                    null(),
                    null(),
                    null(),
                    title.as_ptr(),
                )
            })?;
            service
        }
        None => {
            let manager = manager(sc::SC_MANAGER_CREATE_SERVICE)?;
            // SAFETY: the manager is open with the right to create services, and all text is
            // null-terminated. No account means SYSTEM.
            Handle::new(unsafe {
                sc::CreateServiceW(
                    manager.0,
                    name.as_ptr(),
                    title.as_ptr(),
                    access,
                    sc::SERVICE_WIN32_OWN_PROCESS,
                    sc::SERVICE_AUTO_START,
                    sc::SERVICE_ERROR_NORMAL,
                    command.as_ptr(),
                    null(),
                    null_mut(),
                    null(),
                    null(),
                    null(),
                )
            })?
        }
    };
    let mut description = wide(spec.description);
    configure(&service, sc::SERVICE_CONFIG_DESCRIPTION, &sc::SERVICE_DESCRIPTIONW { lpDescription: description.as_mut_ptr() })?;
    // One after another, each with a null, and one more at the end.
    let mut privileges: Vec<u16> = spec.privileges.iter().flat_map(|name| wide(name)).chain([0]).collect();
    configure(
        &service,
        sc::SERVICE_CONFIG_REQUIRED_PRIVILEGES_INFO,
        &sc::SERVICE_REQUIRED_PRIVILEGES_INFOW { pmszRequiredPrivileges: privileges.as_mut_ptr() },
    )?;
    // If it crashes, it is started again after 5 seconds, then after a minute, and then no more until a
    // day later.
    let mut actions = [(sc::SC_ACTION_RESTART, 5_000), (sc::SC_ACTION_RESTART, 60_000), (sc::SC_ACTION_NONE, 0)]
        .map(|(kind, delay)| sc::SC_ACTION { Type: kind, Delay: delay });
    let failure = sc::SERVICE_FAILURE_ACTIONSW {
        dwResetPeriod: 86_400,
        lpRebootMsg: null_mut(),
        lpCommand: null_mut(),
        cActions: actions.len() as u32,
        lpsaActions: actions.as_mut_ptr(),
    };
    configure(&service, sc::SERVICE_CONFIG_FAILURE_ACTIONS, &failure)?;
    configure(
        &service,
        sc::SERVICE_CONFIG_FAILURE_ACTIONS_FLAG,
        &sc::SERVICE_FAILURE_ACTIONS_FLAG { fFailureActionsOnNonCrashFailures: 1 },
    )?;
    let descriptor = from_text(PERMISSIONS)?;
    // SAFETY: the service is open with the right to change its permissions, and the descriptor is complete.
    check(unsafe { sc::SetServiceObjectSecurity(service.0, DACL_SECURITY_INFORMATION, descriptor.0) })
}

/// Those that Windows gives to every service, and one more: whoever is signed in may also start it (`RP`),
/// for the case that it has ended too often to be started again by Windows. Nobody but administrators may
/// stop or change it.
const PERMISSIONS: &str =
    "D:(A;;CCLCSWRPWPDTLOCRRC;;;SY)(A;;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;BA)(A;;CCLCSWRPLOCRRC;;;IU)(A;;CCLCSWLOCRRC;;;SU)";

/// `T` must be the structure that belongs to `level`, and whatever it points to must be valid.
fn configure<T>(service: &Handle, level: sc::SERVICE_CONFIG, value: &T) -> io::Result<()> {
    // SAFETY: the service is open with the right to change it. This is private to this file, where every
    // call passes the structure for its level.
    check(unsafe { sc::ChangeServiceConfig2W(service.0, level, (&raw const *value).cast()) })
}

/// Whether a service is running. `None` if it is not installed.
pub fn is_service_running(name: &str) -> io::Result<Option<bool>> {
    let Some(service) = open(name, sc::SERVICE_QUERY_STATUS)? else { return Ok(None) };
    Ok(Some(state(&service)? == sc::SERVICE_RUNNING))
}

fn state(service: &Handle) -> io::Result<u32> {
    let mut status = sc::SERVICE_STATUS::default();
    // SAFETY: the service is open with the right to ask for this, and the result is writable.
    check(unsafe { sc::QueryServiceStatus(service.0, &mut status) })?;
    Ok(status.dwCurrentState)
}

fn wait_for(service: &Handle, wanted: u32, limit: Duration) -> io::Result<()> {
    let started = Instant::now();
    while state(service)? != wanted {
        if started.elapsed() > limit {
            return Err(io::ErrorKind::TimedOut.into());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

/// Starts a service and waits until it runs. Needs administrator rights.
pub fn start_service(name: &str) -> io::Result<()> {
    const LIMIT: Duration = Duration::from_secs(30);
    let service = open(name, sc::SERVICE_START | sc::SERVICE_QUERY_STATUS)?.ok_or(io::ErrorKind::NotFound)?;
    if state(&service)? != sc::SERVICE_RUNNING {
        // SAFETY: the service is open with the right to start it, and gets no arguments.
        check(unsafe { sc::StartServiceW(service.0, 0, null()) })?;
    }
    wait_for(&service, sc::SERVICE_RUNNING, LIMIT)
}

/// Starts a service without waiting for it. Unlike the other functions this one works without administrator
/// rights for a service of [`install_service`].
pub fn ask_service_to_start(name: &str) -> io::Result<()> {
    let service = open(name, sc::SERVICE_START)?.ok_or(io::ErrorKind::NotFound)?;
    // SAFETY: the service is open with the right to start it, and gets no arguments.
    match check(unsafe { sc::StartServiceW(service.0, 0, null()) }) {
        Err(error) if error.raw_os_error() == Some(ERROR_SERVICE_ALREADY_RUNNING as i32) => Ok(()),
        result => result,
    }
}

/// Lets nobody start a service, if it is there, until it is [installed](install_service) again. Needs
/// administrator rights.
pub fn disable_service(name: &str) -> io::Result<()> {
    let Some(service) = open(name, sc::SERVICE_CHANGE_CONFIG)? else { return Ok(()) };
    let same = sc::SERVICE_NO_CHANGE;
    // SAFETY: the service is open with the right to change it. Whatever is null stays as it is.
    check(unsafe {
        sc::ChangeServiceConfigW(service.0, same, sc::SERVICE_DISABLED, same, null(), null(), null_mut(), null(), null(), null(), null())
    })
}

/// Stops a service, if it is there, and waits until it has ended. Needs administrator rights.
pub fn stop_service(name: &str) -> io::Result<()> {
    const LIMIT: Duration = Duration::from_secs(60);
    let Some(service) = open(name, sc::SERVICE_STOP | sc::SERVICE_QUERY_STATUS)? else { return Ok(()) };
    let mut status = sc::SERVICE_STATUS::default();
    // SAFETY: the service is open with the right to stop it, and the result is writable.
    match check(unsafe { sc::ControlService(service.0, sc::SERVICE_CONTROL_STOP, &mut status) }) {
        Err(error) if error.raw_os_error() == Some(ERROR_SERVICE_NOT_ACTIVE as i32) => Ok(()),
        // It may be stopping already.
        Err(error) if state(&service)? != sc::SERVICE_STOP_PENDING => Err(error),
        _ => wait_for(&service, sc::SERVICE_STOPPED, LIMIT),
    }
}

/// Removes a service that has been stopped. Does nothing if there is none. Needs administrator rights.
pub fn remove_service(name: &str) -> io::Result<()> {
    /// The standard right to delete something.
    const DELETE: u32 = 0x1_0000;
    let Some(service) = open(name, DELETE)? else { return Ok(()) };
    // SAFETY: the service is open with the right to delete it.
    check(unsafe { sc::DeleteService(service.0) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn services_can_be_asked_about() {
        // The event log runs on every PC.
        assert_eq!(is_service_running("EventLog").unwrap(), Some(true));
        assert_eq!(is_service_running("RustySeekNoSuchService").unwrap(), None);
        stop_service("RustySeekNoSuchService").unwrap();
        disable_service("RustySeekNoSuchService").unwrap();
        remove_service("RustySeekNoSuchService").unwrap();
        assert_eq!(start_service("RustySeekNoSuchService").unwrap_err().kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn a_program_that_is_no_service_is_told_so() {
        // ERROR_FAILED_SERVICE_CONTROLLER_CONNECT
        assert_eq!(run_service("RustySeekTest", |_| Ok(())).unwrap_err().raw_os_error(), Some(1063));
    }
}
