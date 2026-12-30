//! The RustySeek service. It reads names, sizes and dates of all files, keeps the index up to date, and
//! answers the searches of the users who are signed in, each through a pipe that only they can open.
//! It never changes a file.
//!
//! ```text
//! rustyseek-service                             started by Windows
//! rustyseek-service --console [C: D: ...]       for this user only, until Ctrl+C; all drives or these
//! rustyseek-service --console --made-up 1000000 with that many files that do not exist
//! ```
#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::io::ErrorKind;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustyseek_win::{Connection, Event, Hurry, PipeServer, Signals, Token, run_service, signed_in_users, use_privileges, wait};
use rustyseek_wire::{LONGEST_REPLY, LONGEST_REQUEST, Reply, Request, receive};

use rustyseek_service::talk::{Source, Talk};
use rustyseek_service::{live, made_up};

/// Also known to the installer.
const SERVICE: &str = "RustySeek";
/// Lets the service look at the permissions of folders that are closed to it.
const PRIVILEGE: &str = "SeBackupPrivilege";
/// Windows tells when somebody signs in or out, but not always at once.
const LOOK_AGAIN: Duration = Duration::from_secs(20);

fn main() -> ExitCode {
    rustyseek_win::only_system_libraries();
    // These threads work on a search together, and the last of them decides how long it takes. Reading a drive, which
    // nobody waits for, is done by others. Without this there is a pool that is only slower.
    let _ = rayon::ThreadPoolBuilder::new().start_handler(|_| Hurry::for_ever()).build_global();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.split_first() {
        None => run_service(SERVICE, serve).map_err(|error| match error.raw_os_error() {
            Some(1063) => "Windows starts this program as a service. To try it by hand, use --console.".into(),
            _ => error.to_string(),
        }),
        Some((first, rest)) if first == "--console" => console(rest),
        Some((first, _)) if first == "--version" => {
            println!("rustyseek-service {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some((first, _)) => Err(format!("unknown option {first}")),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("{why}");
            ExitCode::FAILURE
        }
    }
}

/// Runs until Windows ends the service.
fn serve(signals: &Signals) -> Result<(), String> {
    use_privileges(&[PRIVILEGE]).map_err(|error| error.to_string())?;
    let mut source = live::Live::start(Vec::new(), |_| {})?;
    let everybody = || signed_in_users().ok();
    offer(&(source.shared() as Arc<dyn Source>), signals, everybody, |_| {});
    source.stop();
    Ok(())
}

fn console(args: &[String]) -> Result<(), String> {
    let signals = Signals::new().map_err(|error| error.to_string())?;
    let me = Token::own().and_then(|token| token.user()).map_err(|error| error.to_string())?;
    let ended = Arc::new(Event::new().map_err(|error| error.to_string())?);
    let (stop, until) = (signals.stop.clone(), ended.clone());
    // Windows ends the program as soon as this returns.
    let on_exit = move || {
        stop.set();
        let _ = wait(&[&until], Some(Duration::from_secs(25)));
    };
    rustyseek_win::before_exit(on_exit).map_err(|error| error.to_string())?;
    let say = |text: &str| println!("{text}");
    let only_me = || Some(vec![me.clone()]);
    match args {
        [option, number] if option == "--made-up" => {
            let entries = number.parse().map_err(|_| format!("{number} is not a number"))?;
            let source: Arc<dyn Source> = Arc::new(made_up::MadeUp::new(entries));
            offer(&source, &signals, only_me, say);
        }
        drives if drives.iter().all(|drive| drive.len() == 2 && drive.ends_with(':')) => {
            // Without administrator rights there is nothing to look at anyway.
            let _ = use_privileges(&[PRIVILEGE]);
            let mounts = drives.iter().map(|drive| format!("{}\\", drive.to_uppercase())).collect();
            let mut source = live::Live::start(mounts, |text| println!("{text}"))?;
            offer(&(source.shared() as Arc<dyn Source>), &signals, only_me, say);
            source.stop();
        }
        _ => return Err("usage: rustyseek-service --console [--made-up NUMBER | C: D: ...]".into()),
    }
    ended.set();
    Ok(())
}

/// Offers a pipe to each user until the service has to end. `users` returns `None` if that cannot be
/// found out at the moment.
fn offer(source: &Arc<dyn Source>, signals: &Signals, users: impl Fn() -> Option<Vec<String>>, say: impl Fn(&str)) {
    let mut offers: HashMap<String, Arc<Event>> = HashMap::new();
    loop {
        signals.sessions.reset();
        if let Some(users) = users() {
            offers.retain(|user, leave| {
                let stays = users.contains(user);
                if !stays {
                    leave.set();
                }
                stays
            });
            for user in users {
                if offers.contains_key(&user) {
                    continue;
                }
                let begin = || -> std::io::Result<Arc<Event>> {
                    let leave = Arc::new(Event::new()?);
                    for server in PipeServer::all(&user)? {
                        let (source, stop) = (source.clone(), leave.clone());
                        std::thread::Builder::new().name("pipe".into()).spawn(move || listen(server, &source, &stop))?;
                    }
                    Ok(leave)
                };
                match begin() {
                    Ok(leave) => {
                        say("ready");
                        offers.insert(user, leave);
                    }
                    // It is tried again.
                    Err(error) => say(&format!("no pipe yet: {error}")),
                }
            }
        }
        match wait(&[&signals.stop, &signals.sessions], Some(LOOK_AGAIN)) {
            Ok(Some(0)) | Err(_) => break,
            // Whoever signs in is not known at once.
            Ok(Some(_)) if wait(&[&signals.stop], Some(Duration::from_millis(500))).is_ok_and(|stop| stop.is_some()) => break,
            _ => {}
        }
    }
    offers.values().for_each(|leave| leave.set());
}

/// Waits for the programs of one user.
fn listen(mut server: PipeServer, source: &Arc<dyn Source>, stop: &Arc<Event>) {
    loop {
        match server.accept(stop) {
            Ok(None) => break,
            Ok(Some(connection)) => {
                let (source, stop) = (source.clone(), stop.clone());
                // Without a thread the program is disconnected and tries again.
                let _ = std::thread::Builder::new().name("talk".into()).spawn(move || talk(&connection, &*source, &stop));
            }
            Err(_) => {
                if wait(&[stop], Some(Duration::from_millis(100))).is_ok_and(|stop| stop.is_some()) {
                    break;
                }
            }
        }
    }
}

/// Answers one program until it disconnects or does something that it should not.
fn talk(connection: &Connection, source: &dyn Source, stop: &Event) {
    /// After so long without a question, somebody has probably just opened the window.
    const REST: Duration = Duration::from_secs(20);
    Hurry::for_ever();
    let mut talk = None;
    let mut answered = Instant::now();
    while let Ok(Some(message)) = receive(|buffer| connection.read(buffer, stop), LONGEST_REQUEST) {
        let Ok(request) = Request::decode(&message) else { break };
        // Who it is can be asked after the first message has been read.
        let talk = match &mut talk {
            Some(talk) => talk,
            None => {
                let Ok(user) = connection.user() else { break };
                talk.insert(Talk::new(source.permits(user)))
            }
        };
        let is_first = matches!(request, Request::Hello { .. });
        let has_rested = answered.elapsed() > REST;
        let mut reply = talk.answer(request, source).encode();
        if reply.len() > LONGEST_REPLY {
            reply = Reply::Refused("the answer is too long".into()).encode();
        }
        match connection.write_all(&reply, stop) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::Interrupted => break,
            Err(_) => break,
        }
        if is_first {
            talk.prepare(source);
        } else if has_rested {
            talk.wake(source);
        }
        answered = Instant::now();
    }
}
