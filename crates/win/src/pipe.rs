//! A named pipe between the service and the programs of one user.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::null_mut;
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Security::Authorization::SE_KERNEL_OBJECT;
use windows_sys::Win32::Security::{OWNER_SECURITY_INFORMATION, RevertToSelf, SECURITY_ATTRIBUTES, TOKEN_QUERY};
use windows_sys::Win32::Storage::FileSystem as fs;
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, ImpersonateNamedPipeClient, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
    PIPE_WAIT,
};
use windows_sys::Win32::System::Threading::{GetCurrentThread, OpenThreadToken};

use crate::identity::{Token, descriptor};
use crate::security::{from_text, to_text};
use crate::{Event, check, wait, wide};

/// What a user may do with their pipe: read, write and wait. Not create another one with its name,
/// which would let one of their programs pose as the service.
const TALK: u32 = fs::FILE_GENERIC_READ | fs::FILE_WRITE_DATA | fs::FILE_WRITE_ATTRIBUTES;
/// How many programs of a user can be connected at once, and one that is waiting.
const MOST: u32 = 9;
const BUFFER: u32 = 1 << 16;

/// The names of the pipes for a user, given by their number in text form. Only administrators may create one
/// with the first name, so nobody can take it before the service does. The second one is there for a service
/// that somebody tries out without administrator rights.
fn pipe_names(user: &str) -> [String; 2] {
    // The tests must not get in the way of a RustySeek that is installed on the same PC.
    let own = if cfg!(test) { format!(" test {}", std::process::id()) } else { String::new() };
    [r"ProtectedPrefix\Administrators\", ""].map(|folder| format!(r"\\.\pipe\{folder}RustySeek{own}.{user}"))
}

/// Offers a pipe that only one user of this PC can open.
pub struct PipeServer {
    name: Vec<u16>,
    /// In the security descriptor language.
    permissions: String,
    /// The one that the next program will be connected to. There always is one, so that nobody else
    /// can take the name.
    waiting: OwnedHandle,
}

impl PipeServer {
    /// One or two pipes that lead to the same user. Fails if none can be made, for example because there is
    /// another service.
    pub fn all(user: &str) -> io::Result<Vec<Self>> {
        let (mut servers, mut last) = (Vec::new(), None);
        for name in pipe_names(user) {
            match Self::new(&name, user) {
                Ok(server) => servers.push(server),
                Err(error) => last = Some(error),
            }
        }
        match last {
            Some(error) if servers.is_empty() => Err(error),
            _ => Ok(servers),
        }
    }

    /// Fails if somebody has a pipe with this name already.
    fn new(name: &str, user: &str) -> io::Result<Self> {
        let own = Token::own()?.user()?;
        // Nobody who comes over the network, whoever they are. The account that creates the pipe has
        // full access to it.
        let permissions = format!("D:P(D;;GA;;;NU)(A;;GA;;;{own})(A;;{TALK:#x};;;{user})");
        let name = wide(name);
        let waiting = create(&name, &permissions, fs::FILE_FLAG_FIRST_PIPE_INSTANCE)?;
        Ok(Self { name, permissions, waiting })
    }

    /// Waits for a program to connect. `None` if `stop` has been set.
    pub fn accept(&mut self, stop: &Event) -> io::Result<Option<Connection>> {
        let event = Event::new()?;
        let pipe = self.waiting.as_raw_handle();
        let connected = overlapped(pipe, &event, stop, None, |request| {
            // SAFETY: the pipe is open for overlapped requests, and `request` stays where it is until this
            // one has ended.
            unsafe { ConnectNamedPipe(pipe, request) }
        });
        match connected {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => return Ok(None),
            // It has gone away already, and this pipe cannot be used again.
            Err(error) if error.raw_os_error() != Some(ERROR_PIPE_CONNECTED as i32) => {
                self.waiting = create(&self.name, &self.permissions, 0)?;
                return Err(error);
            }
            _ => {}
        }
        let next = loop {
            match create(&self.name, &self.permissions, 0) {
                // All are in use. The program that has just connected has to wait until another one leaves.
                Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                    if wait(&[stop], Some(Duration::from_millis(200)))?.is_some() {
                        return Ok(None);
                    }
                }
                next => break next?,
            }
        };
        Ok(Some(Connection { pipe: std::mem::replace(&mut self.waiting, next), event }))
    }
}

fn create(name: &[u16], permissions: &str, flags: u32) -> io::Result<OwnedHandle> {
    let descriptor = from_text(permissions)?;
    let attributes =
        SECURITY_ATTRIBUTES { nLength: size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: descriptor.0, bInheritHandle: 0 };
    // SAFETY: the name is null-terminated, and the descriptor outlives the call.
    let pipe = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            fs::PIPE_ACCESS_DUPLEX | fs::FILE_FLAG_OVERLAPPED | flags,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            MOST,
            BUFFER,
            BUFFER,
            0,
            &attributes,
        )
    };
    if pipe == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call succeeded, so this is an open handle that nobody else owns.
    Ok(unsafe { OwnedHandle::from_raw_handle(pipe) })
}

/// Starts a request and waits until it has ended. If `stop` is set first or the time is up, it is
/// called off. `start` gets an address that is valid until then.
fn overlapped(
    pipe: HANDLE,
    event: &Event,
    stop: &Event,
    limit: Option<Duration>,
    start: impl FnOnce(*mut OVERLAPPED) -> i32,
) -> io::Result<usize> {
    let mut request = OVERLAPPED { hEvent: event.as_raw_handle(), ..Default::default() };
    if start(&mut request) == 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
            return Err(error);
        }
    }
    let ended = wait(&[event, stop], limit);
    if !matches!(ended, Ok(Some(0))) {
        // SAFETY: the handle is open, and the request is one that was started for it.
        unsafe { CancelIoEx(pipe, &request) };
    }
    let mut transferred = 0;
    // Even a request that has been called off has to end before its memory can be used for something
    // else.
    // SAFETY: the handle is open, the request was started for it, and the result is writable.
    let result = check(unsafe { GetOverlappedResult(pipe, &request, &mut transferred, 1) });
    match (result, ended) {
        // It may have succeeded at the last moment.
        (Ok(()), _) => Ok(transferred as usize),
        (Err(error), Ok(Some(0))) => Err(error),
        (Err(_), Ok(Some(_))) => Err(io::ErrorKind::Interrupted.into()),
        (Err(_), Ok(None)) => Err(io::ErrorKind::TimedOut.into()),
        (Err(_), Err(error)) => Err(error),
    }
}

/// The service's end of a pipe to a program.
pub struct Connection {
    pipe: OwnedHandle,
    event: Event,
}

impl Connection {
    /// Waits for something to read. Returns 0 if the program has disconnected. If `stop` is set, the
    /// error is [`Interrupted`](io::ErrorKind::Interrupted).
    pub fn read(&self, buffer: &mut [u8], stop: &Event) -> io::Result<usize> {
        let pipe = self.pipe.as_raw_handle();
        let result = overlapped(pipe, &self.event, stop, None, |request| {
            // SAFETY: the pipe is open for overlapped requests. The buffer has the size that is passed, and
            // it stays borrowed until the request has ended, as does `request`.
            unsafe { fs::ReadFile(pipe, buffer.as_mut_ptr(), buffer.len() as u32, null_mut(), request) }
        });
        match result {
            Err(error) if error.raw_os_error() == Some(ERROR_BROKEN_PIPE as i32) => Ok(0),
            result => result,
        }
    }

    /// Gives up if the program does not read what it has asked for.
    pub fn write_all(&self, mut bytes: &[u8], stop: &Event) -> io::Result<()> {
        const PATIENCE: Duration = Duration::from_secs(10);
        let pipe = self.pipe.as_raw_handle();
        while !bytes.is_empty() {
            let written = overlapped(pipe, &self.event, stop, Some(PATIENCE), |request| {
                let length = bytes.len().min(1 << 20) as u32;
                // SAFETY: the pipe is open for overlapped requests. At least `length` bytes can be read, and
                // they stay borrowed until the request has ended, as does `request`.
                unsafe { fs::WriteFile(pipe, bytes.as_ptr(), length, null_mut(), request) }
            })?;
            bytes = &bytes[written..];
        }
        Ok(())
    }

    /// Who is at the other end. Only possible after something has been read.
    pub fn user(&self) -> io::Result<Token> {
        // SAFETY: the handle is the server's end of a pipe.
        check(unsafe { ImpersonateNamedPipeClient(self.pipe.as_raw_handle()) })?;
        // SAFETY: takes no arguments and returns a constant that needs no closing.
        let thread = unsafe { GetCurrentThread() };
        let mut token = null_mut();
        // SAFETY: the thread is valid, `token` is writable, and it is opened with the rights of the
        // service.
        let opened = check(unsafe { OpenThreadToken(thread, TOKEN_QUERY, 1, &mut token) });
        // SAFETY: may be called at any time.
        if unsafe { RevertToSelf() } == 0 {
            // The thread would go on with the rights of somebody else.
            std::process::abort();
        }
        opened?;
        // SAFETY: the call succeeded, so this is an open handle that nobody else owns.
        Ok(Token::new(unsafe { OwnedHandle::from_raw_handle(token) }))
    }
}

/// Connects this user's programs with the service. It can find out who the user is, but not act on
/// their behalf.
///
/// Everybody can create a pipe with any name that is free. So one that does not belong to Windows,
/// an administrator or the user themselves is refused.
pub fn connect() -> io::Result<File> {
    let user = Token::own()?.user()?;
    let [first, second] = pipe_names(&user);
    // The first name is only refused if there is no such pipe, or if too many programs use it.
    connect_to(&first, &user).or_else(|_| connect_to(&second, &user))
}

fn connect_to(name: &str, user: &str) -> io::Result<File> {
    let pipe = OpenOptions::new().access_mode(TALK).security_qos_flags(fs::SECURITY_IDENTIFICATION).open(name)?;
    let owner = to_text(&descriptor(pipe.as_raw_handle(), SE_KERNEL_OBJECT, OWNER_SECURITY_INFORMATION)?, OWNER_SECURITY_INFORMATION)?;
    // Some accounts have an abbreviation there, so it has to be compared in the same form.
    let own = to_text(&from_text(&format!("O:{user}"))?, OWNER_SECURITY_INFORMATION)?;
    if owner == "O:SY" || owner == "O:BA" || owner == own {
        return Ok(pipe);
    }
    Err(io::Error::new(io::ErrorKind::PermissionDenied, "the pipe belongs to somebody else"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::sync::{Mutex, PoisonError};

    /// The name depends only on the user, so there can be only one at a time.
    static ONE: Mutex<()> = Mutex::new(());

    fn server() -> (PipeServer, String) {
        let me = Token::own().unwrap().user().unwrap();
        (PipeServer::all(&me).unwrap().pop().unwrap(), me)
    }

    #[test]
    fn the_first_name_is_only_for_administrators() {
        let me = Token::own().unwrap().user().unwrap();
        // The other tests use the name itself.
        let name = format!("{} first", pipe_names(&me)[0]);
        let server = PipeServer::new(&name, &me);
        if crate::is_elevated() {
            let _server = server.unwrap();
            connect_to(&name, &me).unwrap();
        } else {
            assert_eq!(server.err().unwrap().kind(), io::ErrorKind::PermissionDenied);
        }
    }

    #[test]
    fn a_program_of_the_same_user_can_talk_to_the_service() {
        let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
        let stop = Event::new().unwrap();
        let (mut server, me) = server();
        assert!(PipeServer::new(&pipe_names(&me)[1], &me).is_err(), "the name is taken");
        std::thread::scope(|scope| {
            let talk = scope.spawn(|| {
                for round in 0..3u8 {
                    let mut pipe = connect().unwrap();
                    pipe.write_all(&[round; 5]).unwrap();
                    // Much more than fits into the buffers.
                    let mut answer = vec![0; 3 << 20];
                    pipe.read_exact(&mut answer).unwrap();
                    assert!(answer.iter().all(|byte| *byte == round + 100));
                }
            });
            for _ in 0..3 {
                let connection = server.accept(&stop).unwrap().unwrap();
                let mut question = [0; 100];
                assert_eq!(connection.read(&mut question, &stop).unwrap(), 5);
                assert_eq!(connection.user().unwrap().user().unwrap(), me);
                connection.write_all(&vec![question[0] + 100; 3 << 20], &stop).unwrap();
                assert_eq!(connection.read(&mut question, &stop).unwrap(), 0);
            }
            talk.join().unwrap();
        });
    }

    #[test]
    fn waiting_ends_when_the_service_stops() {
        let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
        let (stop, never) = (Event::new().unwrap(), Event::new().unwrap());
        let mut server = server().0;
        let client = connect().unwrap();
        let connection = server.accept(&never).unwrap().unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(30));
                stop.set();
            });
            assert_eq!(connection.read(&mut [0; 10], &stop).unwrap_err().kind(), io::ErrorKind::Interrupted);
        });
        assert!(server.accept(&stop).unwrap().is_none());
        drop(client);
        assert_eq!(connection.read(&mut [0; 10], &never).unwrap(), 0);
        assert!(connection.write_all(&[1], &never).is_err());
    }

    #[test]
    fn no_more_than_a_few_programs_at_once() {
        let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
        let never = Event::new().unwrap();
        let mut server = server().0;
        let mut both = Vec::new();
        for _ in 0..MOST - 1 {
            let client = connect().unwrap();
            both.push((client, server.accept(&never).unwrap().unwrap()));
        }
        // The next one finds the last pipe, but nobody answers until another program has left.
        let next = connect().unwrap();
        assert!(connect().is_err());
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(50));
                both.clear();
            });
            server.accept(&never).unwrap().unwrap();
        });
        drop(next);
        connect().unwrap();
    }
}
