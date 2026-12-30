//! Gives the program its icon, version and manifest.

use rustyseek_resources::{Program, link};

fn main() -> std::io::Result<()> {
    const ICON: &str = "../../assets/rustyseek.ico";
    println!("cargo:rerun-if-changed={ICON}");
    let icon = std::fs::read(ICON)?;
    link(&Program { description: "RustySeek", file_name: "rustyseek.exe", needs_administrator: false, icon: Some(&icon) })
}
