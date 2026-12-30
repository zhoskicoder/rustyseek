//! The RustySeek window. It runs with the rights of the user, asks the service through a pipe, and never
//! changes a file except its own few; see [`store`] and [`crash`].
//!
//! ```text
//! rustyseek                  shows the window
//! rustyseek --hidden         waits for the hotkey, as when Windows starts
//! rustyseek --again          the same after a crash or an update, whatever the options say
//! rustyseek --quit           ends the running copy
//! rustyseek --remove-settings ends it and removes what was saved for this user; for the uninstaller
//! rustyseek --measure FILE   see [`measure`]
//! ```
#![forbid(unsafe_code)]
#![windows_subsystem = "windows"]

mod app;
mod crash;
mod filter;
mod link;
mod measure;
mod rows;
mod settings;
mod store;
#[cfg(test)]
mod tests;
mod text;
mod view;
mod workers;

use std::path::PathBuf;
use std::process::{Command, ExitCode};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustyseek_gui::{Ended, Single, message_box, quit_other, run, use_dark_menus, wake_other};

/// The name of the window class. Also known to the installer.
const CLASS: &str = "RustySeekWindow";
/// Held while the window exists, whether it can be seen or not.
const SINGLE: &str = "RustySeek window";

fn main() -> ExitCode {
    match start() {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            message_box("RustySeek", &why, true);
            ExitCode::FAILURE
        }
    }
}

/// What the user has chosen. The entry for the start is there for all users.
fn starts_with_windows() -> bool {
    let options = store::folder().and_then(|folder| store::Options::load(&folder).ok());
    options.is_none_or(|options| options.start_with_windows)
}

fn start() -> Result<(), String> {
    let since = Instant::now();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (is_hidden, measure) = match args[..] {
        [] => (false, None),
        ["--hidden"] if !starts_with_windows() => return Ok(()),
        ["--hidden" | "--again"] => (true, None),
        ["--quit"] => {
            quit_other(CLASS);
            return Ok(());
        }
        ["--remove-settings"] => {
            quit_other(CLASS);
            // It may still be saving something.
            let is_alone = (0..100).any(|_| {
                std::thread::sleep(Duration::from_millis(50));
                Single::claim(SINGLE).is_some()
            });
            if let Some(folder) = store::folder().filter(|_| is_alone) {
                store::remove_all(&folder);
            }
            return Ok(());
        }
        ["--measure", file] => (false, Some(PathBuf::from(file))),
        _ => return Err(format!("RustySeek does not know the option {}.", args.join(" "))),
    };
    // Measuring neither uses nor changes what the user has chosen.
    let is_measure = measure.is_some();
    let folder = store::folder().filter(|_| !is_measure);
    let mut single = None;
    if !is_measure {
        // After a crash the copy from before may need another moment to end.
        let tries = if args == ["--again"] { 60 } else { 1 };
        single = (0..tries).find_map(|at| {
            std::thread::sleep(Duration::from_millis(if at > 0 { 50 } else { 0 }));
            Single::claim(SINGLE)
        });
        if single.is_none() {
            // The other one shows itself.
            if !is_hidden {
                wake_other(CLASS);
            }
            return Ok(());
        }
        crash::prepare(folder.clone());
    }
    use_dark_menus();
    let mut problem = None;
    let place = &mut problem;
    let class = if is_measure { "RustySeekMeasure" } else { CLASS };
    // This thread draws and does what the user wants, and gives everything that takes long to others.
    rustyseek_win::Hurry::for_ever();
    let ended = run(class, "RustySeek", move |ui| {
        crash::watch(folder.clone(), ui.waker());
        let setup = app::Setup { folder, connect: link::to_service(), shell: Arc::new(workers::Windows), is_hidden, measure };
        let mut app = app::App::start(ui, setup).inspect_err(|error| *place = Some(error.clone())).ok();
        if app.is_none() {
            ui.quit();
        }
        move |ui, event| {
            if let Some(app) = &mut app {
                app.handle(ui, event);
            }
        }
    });
    if let Some(problem) = problem {
        return Err(problem);
    }
    match ended.map_err(|error| format!("RustySeek cannot open its window: {error}"))? {
        Ended::Quit => Ok(()),
        Ended::Crashed if !is_measure && crash::may_restart(since) => {
            drop(single);
            let own = std::env::current_exe().map_err(|error| error.to_string())?;
            Command::new(own).arg("--again").spawn().map(drop).map_err(|error| format!("RustySeek cannot start again: {error}"))
        }
        Ended::Crashed => Err("RustySeek had to close because of a mistake in it. What happened is written in crash.txt in the folder \
             %LOCALAPPDATA%\\RustySeek. Please start it again."
            .into()),
    }
}
