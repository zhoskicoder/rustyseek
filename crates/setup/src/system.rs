//! What the steps need from Windows. Tests use something else instead.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rustyseek_gui::{Com, make_shortcut, quit_other};
use rustyseek_win::{
    Known, ServiceSpec, create_private_dir, delete_at_restart, disable_service, install_service, known_folder, remove_service,
    running_copies, start_as_user, start_service, stop_service, use_privileges,
};

use crate::{SERVICE, WINDOW};

pub trait System {
    /// Ends all windows, also those of other users.
    fn close_windows(&self, app: &Path) -> io::Result<()>;
    /// Lets the window of the user who is signed in remove what it has saved for them.
    fn forget_user(&self, app: &Path) -> io::Result<()>;
    /// Makes the folder for the index. Fails if somebody else has made one there, because they could read it.
    fn prepare_data(&self, folder: &Path) -> io::Result<()>;
    /// A folder that only administrators can open, on the same drive as the programs. It is deleted when Windows
    /// starts the next time.
    fn waste_folder(&self) -> io::Result<PathBuf>;
    /// Installs the service, or changes the one that is there.
    fn install_service(&self, program: &Path) -> io::Result<()>;
    fn start_service(&self) -> io::Result<()>;
    /// Nobody can start it until it is installed again. Does nothing if it is not there.
    fn stop_service(&self) -> io::Result<()>;
    fn remove_service(&self) -> io::Result<()>;
    fn make_shortcut(&self, file: &Path, program: &Path) -> io::Result<()>;
    fn delete_at_restart(&self, path: &Path) -> io::Result<()>;
}

/// This PC.
pub struct Windows;

/// The rights that the service keeps. It opens drives and looks at the permissions of folders that are
/// closed to it, finds out who is signed in, and acts for them to learn what they may see.
const PRIVILEGES: [&str; 4] = ["SeBackupPrivilege", "SeChangeNotifyPrivilege", "SeImpersonatePrivilege", "SeTcbPrivilege"];

impl System for Windows {
    fn close_windows(&self, app: &Path) -> io::Result<()> {
        const PATIENCE: Duration = Duration::from_secs(5);
        quit_other(WINDOW);
        // Those of other users can only be found and ended with this right.
        let _ = use_privileges(&["SeDebugPrivilege"]);
        for (i, copy) in running_copies(app).into_iter().enumerate() {
            // Only the window of this user was asked. The others lose nothing, because everything is saved at
            // once.
            if !copy.wait(if i == 0 { PATIENCE } else { Duration::from_millis(500) }) {
                // It can have ended by itself just now.
                if let Err(error) = copy.end()
                    && !copy.wait(Duration::ZERO)
                {
                    return Err(error);
                }
                copy.wait(PATIENCE);
            }
        }
        Ok(())
    }

    fn forget_user(&self, app: &Path) -> io::Result<()> {
        const PATIENCE: Duration = Duration::from_secs(15);
        if start_as_user(app, "--remove-settings")?.wait(PATIENCE) { Ok(()) } else { Err(io::ErrorKind::TimedOut.into()) }
    }

    fn prepare_data(&self, folder: &Path) -> io::Result<()> {
        create_private_dir(folder)
    }

    fn waste_folder(&self) -> io::Result<PathBuf> {
        let base = known_folder(Known::Windows)?.join("Temp");
        // Everybody may make folders there, so the first name could be taken.
        let names = (0..50).map(|i| base.join(format!("RustySeek {}", std::process::id() + i)));
        let folder = names.into_iter().find(|folder| create_private_dir(folder).is_ok());
        folder.ok_or_else(|| io::ErrorKind::PermissionDenied.into())
    }

    fn install_service(&self, program: &Path) -> io::Result<()> {
        install_service(&ServiceSpec {
            name: SERVICE,
            title: "RustySeek",
            description: "Reads the names, sizes and dates of files, so that RustySeek can find them at once. It never changes a file, \
                          and nothing leaves this PC.",
            command: &format!("\"{}\"", program.display()),
            privileges: &PRIVILEGES,
        })
    }

    fn start_service(&self) -> io::Result<()> {
        start_service(SERVICE)
    }

    fn stop_service(&self) -> io::Result<()> {
        // Every user may start it, and then the old one would run although there is a new one.
        disable_service(SERVICE)?;
        stop_service(SERVICE)
    }

    fn remove_service(&self) -> io::Result<()> {
        remove_service(SERVICE)
    }

    fn make_shortcut(&self, file: &Path, program: &Path) -> io::Result<()> {
        let _com = Com::start()?;
        make_shortcut(file, program, "Finds files, apps and settings")
    }

    fn delete_at_restart(&self, path: &Path) -> io::Result<()> {
        delete_at_restart(path)
    }
}
