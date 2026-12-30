//! The setup program of RustySeek.
//!
//! ```text
//! rustyseek-setup                      asks, and then installs, updates or removes
//! rustyseek-setup --quiet              installs or updates without asking
//! rustyseek-setup --uninstall          asks, and then removes; also started by the Windows settings
//! rustyseek-setup --uninstall --quiet  removes without asking
//! ```
//!
//! The exit code is 0 if everything went well, and 1 otherwise.
#![forbid(unsafe_code)]
#![windows_subsystem = "windows"]

use std::process::ExitCode;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, TryRecvError, channel};

use rustyseek_gui::dialog::{BUSY, CANCEL, Next, Page, dialog};
use rustyseek_gui::{Single, is_at_least, message_box, use_dark_menus};
use rustyseek_setup::{LICENSES, Left, Places, SETUP, Windows, install, installed_version, remove};
use rustyseek_win::{Known, correct_environment, known_folder, only_system_libraries, start_as_user};

include!(concat!(env!("OUT_DIR"), "/programs.rs"));

const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Windows 10 version 1809.
const OLDEST_WINDOWS: u32 = 17_763;

/// The buttons.
const INSTALL: i32 = 10;
const REMOVE: i32 = 11;
const OPEN: i32 = 12;
const CLOSE: i32 = 13;

fn main() -> ExitCode {
    only_system_libraries();
    let environment = correct_environment();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let has = |wanted: &str| args.iter().any(|arg| arg == wanted);
    let (is_quiet, is_removal) = (has("--quiet"), has("--uninstall"));
    let result = if let Some(other) = args.iter().find(|arg| !["--quiet", "--uninstall"].contains(&arg.as_str())) {
        Err(format!("This program does not know the option {other}."))
    } else {
        environment.map_err(|error| format!("Windows does not say where it is: {error}")).and_then(|()| start(is_quiet, is_removal))
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            if !is_quiet {
                message_box("RustySeek Setup", &why, true);
            }
            ExitCode::FAILURE
        }
    }
}

fn start(is_quiet: bool, is_removal: bool) -> Result<(), String> {
    let places = Places::real().map_err(|error| format!("Windows does not say where programs belong: {error}"))?;
    // It is needed again to remove everything. While it waits for an answer, somebody could put another file in
    // its place, so it is read now.
    let own = if is_removal { Ok(Vec::new()) } else { std::env::current_exe().and_then(std::fs::read) };
    let own: Arc<[u8]> = own.map_err(|error| format!("This program cannot read itself: {error}"))?.into();
    // The folder that it was started in could not be removed.
    let _ = known_folder(Known::Windows).and_then(std::env::set_current_dir);
    let _single = Single::claim("RustySeek setup").ok_or("The setup of RustySeek is running already.")?;
    use_dark_menus();
    match (is_quiet, is_removal) {
        (true, true) => told(&remove(&places, &Windows, &|_| {})),
        (true, false) => check().and_then(|()| install_now(&places, &own, &|_| {})).map(|()| _ = open(&places, "--again")),
        (false, _) => talk(&places, &own, is_removal),
    }
}

fn told(left: &Left) -> Result<(), String> {
    let things = left.things.join("\n");
    if things.is_empty() { Ok(()) } else { Err(format!("RustySeek has been removed, except for this:\n{things}")) }
}

fn check() -> Result<(), String> {
    if !is_at_least(OLDEST_WINDOWS) {
        return Err("RustySeek needs Windows 10 version 1809 or newer.".into());
    }
    if PROGRAMS.is_empty() {
        return Err("This setup program was built without the programs. See package.ps1.".into());
    }
    Ok(())
}

/// `own` is this program.
fn install_now(places: &Places, own: &[u8], say: &dyn Fn(&str)) -> Result<(), String> {
    let programs: Vec<(&str, &[u8])> = PROGRAMS.iter().copied().chain([(SETUP, own), (LICENSES, LICENSES_TEXT)]).collect();
    install(places, &programs, VERSION, &Windows, say)
}

/// Starts the window with the rights of the user, and returns whether that worked.
fn open(places: &Places, args: &str) -> bool {
    start_as_user(&places.app(), args).is_ok()
}

enum Work {
    Install,
    Remove,
}

/// What is worth telling at the end.
#[derive(Clone, Copy, Default)]
struct Outcome {
    /// The window runs, so the shortcut works.
    is_running: bool,
    /// See [`Left::has_settings`].
    has_settings: bool,
}

enum Report {
    Step(String),
    Done(Outcome, Result<(), String>),
}

fn begin(work: Work, own: Arc<[u8]>) -> Receiver<Report> {
    let (sender, reports) = channel();
    std::thread::spawn(move || {
        let say = |step: &str| _ = sender.send(Report::Step(format!("{step} \u{2026}")));
        let mut outcome = Outcome::default();
        let result = Places::real().map_err(|error| error.to_string()).and_then(|places| match work {
            Work::Install => install_now(&places, &own, &say).map(|()| {
                say("Starting RustySeek");
                outcome.is_running = open(&places, "--again");
            }),
            Work::Remove => {
                let left = remove(&places, &Windows, &say);
                outcome.has_settings = left.has_settings;
                told(&left)
            }
        });
        let _ = sender.send(Report::Done(outcome, result));
    });
    reports
}

fn first_page(places: &Places, is_removal: bool) -> Page {
    let cancel = (CANCEL, "Cancel".to_owned());
    let before = installed_version(places);
    if is_removal {
        return Page {
            heading: "Remove RustySeek?".into(),
            text: "The program, its service and the index are removed, and also what it has remembered for you. Your files stay as they \
                   are."
                .into(),
            buttons: vec![(REMOVE, "Remove".into()), cancel],
            ..Page::default()
        };
    }
    let Some(before) = before else {
        return Page {
            heading: "Install RustySeek?".into(),
            text: "It finds every file on every drive of this PC as fast as you can type.\n\n\
                   A small service with administrator rights reads the names, sizes and dates of your files. It never changes a file, and \
                   nothing leaves this PC."
                .into(),
            footer: format!("Version {VERSION}. Free and open source. You can remove it at any time in the Windows settings."),
            buttons: vec![(INSTALL, "Install".into()), cancel],
            ..Page::default()
        };
    };
    let (heading, button) = if before == VERSION {
        (format!("RustySeek {VERSION} is installed"), "Install again")
    } else {
        (format!("Change RustySeek {before} to {VERSION}?"), "Update")
    };
    Page {
        heading,
        text: "Your settings and the index are kept.".into(),
        buttons: vec![(INSTALL, button.into()), (REMOVE, "Remove".into()), cancel],
        ..Page::default()
    }
}

/// Asks, works, and tells how it went.
fn talk(places: &Places, own: &Arc<[u8]>, is_removal: bool) -> Result<(), String> {
    let first = match if is_removal { Ok(()) } else { check() } {
        Ok(()) => first_page(places, is_removal),
        Err(why) => return Err(why),
    };
    let mut reports: Option<Receiver<Report>> = None;
    let mut is_removing = is_removal;
    let mut result = Ok(());
    let shown = dialog("RustySeek Setup", first, |pressed| match pressed {
        Some(what @ (INSTALL | REMOVE)) => {
            is_removing = what == REMOVE;
            reports = Some(begin(if is_removing { Work::Remove } else { Work::Install }, own.clone()));
            Next::Show(Page {
                heading: if is_removing { "Removing RustySeek" } else { "Installing RustySeek" }.into(),
                text: "This takes a few seconds.".into(),
                buttons: vec![(BUSY, "Please wait".into())],
                is_busy: true,
                ..Page::default()
            })
        }
        Some(OPEN) => {
            // It runs already, and this brings it to the front.
            open(places, "");
            Next::Close
        }
        Some(_) => Next::Close,
        None => match reports.as_ref().map(Receiver::try_recv) {
            Some(Ok(Report::Step(step))) => Next::Say(step),
            Some(Ok(Report::Done(outcome, end))) => {
                result = end;
                Next::Show(last_page(is_removing, outcome, &result))
            }
            Some(Err(TryRecvError::Disconnected)) => {
                result = Err("Something went wrong inside the setup program. Please start it again.".into());
                Next::Show(last_page(is_removing, Outcome::default(), &result))
            }
            Some(Err(TryRecvError::Empty)) | None => Next::Stay,
        },
    });
    shown.map_err(|error| format!("Windows cannot show the setup: {error}"))?;
    // The user has seen it already, and only the exit code is left to say.
    if result.is_err() {
        std::process::exit(1);
    }
    Ok(())
}

fn last_page(is_removing: bool, outcome: Outcome, result: &Result<(), String>) -> Page {
    let close = (CLOSE, "Close".to_owned());
    match (result, is_removing) {
        (Ok(()), false) if !outcome.is_running => Page {
            heading: "RustySeek is installed".into(),
            text: "Please open it from the start menu. From then on you can press Alt+Space whenever you look for something.".into(),
            buttons: vec![close],
            ..Page::default()
        },
        (Ok(()), false) => Page {
            heading: "RustySeek is ready".into(),
            text:
                "Press Alt+Space whenever you look for something.\n\nThe first time, your drives are read. That takes a few seconds, and \
                   you can search right away."
                    .into(),
            buttons: vec![(OPEN, "Open RustySeek".into()), close],
            ..Page::default()
        },
        (Ok(()), true) => Page {
            heading: "RustySeek has been removed".into(),
            text: if outcome.has_settings {
                "Its settings and what you have opened are still in the folder AppData\\Local\\RustySeek of your own folder, which this \
                 program cannot reach. You can delete it."
            } else {
                "Thank you for trying it."
            }
            .into(),
            buttons: vec![close],
            ..Page::default()
        },
        (Err(why), _) => Page {
            heading: if is_removing { "Not everything could be removed" } else { "RustySeek could not be installed" }.into(),
            text: why.clone(),
            buttons: vec![close],
            is_error: true,
            ..Page::default()
        },
    }
}
