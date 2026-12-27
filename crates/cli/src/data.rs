//! Where the index is kept.
//!
//! An index built with administrator rights lists every file on the PC, so it goes into a folder
//! that only administrators can open. An index built without them contains only what the user can
//! see anyway and goes into the user's own profile.

use std::path::PathBuf;

use rustyseek_core::{Catalog, store};
use rustyseek_indexer::EXTENSION;

fn folder() -> Result<PathBuf, String> {
    let (variable, what) = if rustyseek_win::is_elevated() { ("ProgramData", "shared") } else { ("LOCALAPPDATA", "user") };
    let base = std::env::var_os(variable).ok_or(format!("Windows does not say where {what} data belongs"))?;
    Ok(PathBuf::from(base).join("RustySeek"))
}

pub fn folder_for_writing() -> Result<PathBuf, String> {
    let folder = folder()?;
    let made = if rustyseek_win::is_elevated() { rustyseek_win::create_private_dir(&folder) } else { std::fs::create_dir_all(&folder) };
    made.map_err(|e| format!("cannot use {}: {e}", folder.display()))?;
    Ok(folder)
}

fn index_files() -> Result<Vec<PathBuf>, String> {
    let folder = folder()?;
    let listing = match std::fs::read_dir(&folder) {
        Ok(listing) => listing,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("cannot open {}: {e}", folder.display())),
    };
    let mut files: Vec<PathBuf> = listing.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == EXTENSION)).collect();
    files.sort();
    Ok(files)
}

/// Loads the index of every drive that is connected now. Notices about others go to stderr.
pub fn load() -> Result<Catalog, String> {
    let volumes = rustyseek_win::volumes().map_err(|e| format!("cannot list the drives: {e}"))?;
    let mut catalog = Catalog { volumes: Vec::new() };
    let mut skipped = 0;
    for file in index_files()? {
        match store::load(&file) {
            Ok(mut index) => match volumes.iter().find(|v| v.id == index.meta.id).and_then(|v| v.mounts.first()) {
                Some(mount) => {
                    if *mount != index.meta.mount {
                        index.set_mount(mount.clone());
                    }
                    catalog.volumes.push(index);
                }
                None => {
                    skipped += 1;
                    eprintln!("{} {} is not connected; its files are left out.", index.meta.mount, index.meta.label);
                }
            },
            Err(error) => {
                skipped += 1;
                eprintln!("{} {error}. Run 'rsk index' to rebuild it.", file.display());
            }
        }
    }
    if catalog.volumes.is_empty() {
        let hint = if rustyseek_win::is_elevated() {
            ""
        } else {
            " (An index built as administrator can only be used by an administrator until the RustySeek service exists.)"
        };
        return Err(if skipped > 0 { "no usable index".into() } else { format!("there is no index yet; run 'rsk index' first.{hint}") });
    }
    catalog.volumes.sort_by(|a, b| a.meta.mount.cmp(&b.meta.mount));
    Ok(catalog)
}

/// Deletes the index files, and the folder if nothing else is in it.
pub fn clear() -> Result<usize, String> {
    let files = index_files()?;
    for file in &files {
        std::fs::remove_file(file).map_err(|e| format!("cannot delete {}: {e}", file.display()))?;
    }
    let _ = std::fs::remove_dir(folder()?);
    Ok(files.len())
}
