//! Puts the finished programs into the setup program. `RUSTYSEEK_PROGRAMS` names the folder they are in;
//! see `package.ps1`. Without it the setup program is empty and says so.

use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::{env, fs, io};

use rustyseek_resources::{Program, link};

const PROGRAMS: [&str; 2] = ["rustyseek.exe", "rustyseek-service.exe"];

fn main() -> io::Result<()> {
    println!("cargo:rerun-if-env-changed=RUSTYSEEK_PROGRAMS");
    let mut list = String::from("pub const PROGRAMS: &[(&str, &[u8])] = &[");
    if let Some(folder) = env::var_os("RUSTYSEEK_PROGRAMS") {
        for name in PROGRAMS {
            let path = Path::new(&folder).join(name);
            println!("cargo:rerun-if-changed={}", path.display());
            // Fails here rather than with a strange message of the compiler.
            fs::metadata(&path).map_err(|error| io::Error::other(format!("{}: {error}", path.display())))?;
            let _ = write!(list, "({name:?}, include_bytes!({:?})),", path.display().to_string());
        }
    }
    const LICENSES: &str = "../../assets/LICENSES.txt";
    println!("cargo:rerun-if-changed={LICENSES}");
    let _ = write!(list, "]; pub const LICENSES_TEXT: &[u8] = include_bytes!({:?});", fs::canonicalize(LICENSES)?);
    let folder = env::var_os("OUT_DIR").map(PathBuf::from).ok_or(io::ErrorKind::NotFound)?;
    fs::write(folder.join("programs.rs"), list)?;

    const ICON: &str = "../../assets/rustyseek.ico";
    println!("cargo:rerun-if-changed={ICON}");
    let icon = fs::read(ICON)?;
    link(&Program { description: "RustySeek Setup", file_name: "rustyseek-setup.exe", needs_administrator: true, icon: Some(&icon) })
}
