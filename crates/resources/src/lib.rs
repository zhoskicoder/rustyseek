//! Writes the resources of a program, for its build script: the icon, what Windows shows as its version,
//! and the manifest, which says how it wants to be treated. The result is a `.res` file, which the linker
//! takes as it is.
#![forbid(unsafe_code)]

use std::fmt::Write;
use std::path::PathBuf;
use std::{env, fs, io};

/// What to put into a program.
pub struct Program<'a> {
    /// Shown in the task manager, and when Windows asks for the rights of an administrator.
    pub description: &'a str,
    pub file_name: &'a str,
    /// Windows asks the user before it starts, and gives it all rights.
    pub needs_administrator: bool,
    /// An `.ico` file.
    pub icon: Option<&'a [u8]>,
}

const ICON: u16 = 3;
const ICON_GROUP: u16 = 14;
const VERSION: u16 = 16;
const MANIFEST: u16 = 24;

/// Links the resources into the programs of the crate whose build script calls this.
///
/// # Errors
/// If the file cannot be written.
pub fn link(program: &Program) -> io::Result<()> {
    let folder = env::var_os("OUT_DIR").map(PathBuf::from).ok_or(io::ErrorKind::NotFound)?;
    let file = folder.join("program.res");
    let version = env::var("CARGO_PKG_VERSION").unwrap_or_default();
    fs::write(&file, resources(program, &version))?;
    println!("cargo:rustc-link-arg-bins={}", file.display());
    // Windows looks for DLLs only in its own folder. Otherwise it would first look next to the program, and
    // for a downloaded one that is a folder where anybody may have put something.
    println!("cargo:rustc-link-arg-bins=/DEPENDENTLOADFLAG:0x800");
    println!("cargo:rerun-if-changed=build.rs");
    Ok(())
}

fn resources(program: &Program, version: &str) -> Vec<u8> {
    let mut all = Vec::new();
    // The first one is empty and marks the format.
    add(&mut all, 0, 0, &[]);
    if let Some(icon) = program.icon {
        add_icon(&mut all, icon);
    }
    add(&mut all, VERSION, 1, &version_info(program, version));
    add(&mut all, MANIFEST, 1, manifest(program.needs_administrator).as_bytes());
    all
}

/// Appends a resource with its header. Everything begins at a multiple of 4 bytes.
fn add(all: &mut Vec<u8>, kind: u16, number: u16, data: &[u8]) {
    const HEADER: u32 = 32;
    const ENGLISH: u16 = 0x409;
    for part in [data.len() as u32, HEADER, u32::from(kind) << 16 | 0xFFFF, u32::from(number) << 16 | 0xFFFF, 0] {
        all.extend(part.to_le_bytes());
    }
    let (flags, language) = if kind == 0 { (0u16, 0) } else { (0x30, ENGLISH) };
    all.extend(flags.to_le_bytes());
    all.extend(language.to_le_bytes());
    all.extend([0; 8]);
    all.extend(data);
    pad(all);
}

fn pad(all: &mut Vec<u8>) {
    all.resize(all.len().next_multiple_of(4), 0);
}

/// Each picture is a resource of its own, and a directory names them.
fn add_icon(all: &mut Vec<u8>, file: &[u8]) {
    let number = |at: usize| u32::from_le_bytes([file[at], file[at + 1], file[at + 2], file[at + 3]]) as usize;
    let count = u16::from_le_bytes([file[4], file[5]]);
    let mut directory = file[..6].to_vec();
    for i in 0..count {
        // In the file an entry ends with the place of the picture, and here with its number.
        let entry = 6 + 16 * usize::from(i);
        let (length, start) = (number(entry + 8), number(entry + 12));
        add(all, ICON, i + 1, &file[start..start + length]);
        directory.extend(&file[entry..entry + 12]);
        directory.extend((i + 1).to_le_bytes());
    }
    add(all, ICON_GROUP, 1, &directory);
}

fn manifest(needs_administrator: bool) -> String {
    let level = if needs_administrator { "requireAdministrator" } else { "asInvoker" };
    let mut text = String::from(r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#);
    // The new version of the common controls has dialogs with a progress bar. The number stands for
    // Windows 10 and 11. Each monitor may have its own scale, and paths may be long.
    let _ = write!(
        text,
        r#"
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <dependency>
    <dependentAssembly>
      <assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0" processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/>
    </dependentAssembly>
  </dependency>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="{level}" uiAccess="false"/>
      </requestedPrivileges>
    </security>
  </trustInfo>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}}"/>
    </application>
  </compatibility>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
      <longPathAware xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">true</longPathAware>
    </windowsSettings>
  </application>
</assembly>
"#
    );
    text
}

/// A part of the version information, which can contain others. `length` counts bytes, or characters if the
/// value is text.
fn block(key: &str, is_text: bool, value: &[u8], length: usize, children: &[Vec<u8>]) -> Vec<u8> {
    let mut all = vec![0, 0];
    all.extend((length as u16).to_le_bytes());
    all.extend(u16::from(is_text).to_le_bytes());
    all.extend(wide(key));
    pad(&mut all);
    all.extend(value);
    for child in children {
        pad(&mut all);
        all.extend(child);
    }
    let total = (all.len() as u16).to_le_bytes();
    all[..2].copy_from_slice(&total);
    all
}

/// UTF-16 with a null at the end.
fn wide(text: &str) -> Vec<u8> {
    text.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect()
}

fn version_info(program: &Program, version: &str) -> Vec<u8> {
    let mut numbers = version.split(['.', '-']).map(|part| part.parse::<u32>().unwrap_or(0)).chain([0; 4]);
    let mut pair = || numbers.next().unwrap_or(0) << 16 | numbers.next().unwrap_or(0);
    let (high, low) = (pair(), pair());
    // `VS_FIXEDFILEINFO`: a signature, the version of the structure, those of file and product, no flags, a
    // program for Windows, and no date.
    let fixed = [0xFEEF_04BD, 0x1_0000, high, low, high, low, 0x3F, 0, 0x4_0004, 1, 0, 0, 0];
    let fixed: Vec<u8> = fixed.into_iter().flat_map(u32::to_le_bytes).collect();
    let text = |key: &str, value: &str| block(key, true, &wide(value), value.encode_utf16().count() + 1, &[]);
    let texts = [
        text("CompanyName", "RustySeek"),
        text("FileDescription", program.description),
        text("FileVersion", version),
        text("InternalName", program.file_name),
        text("LegalCopyright", "MIT License"),
        text("OriginalFilename", program.file_name),
        text("ProductName", "RustySeek"),
        text("ProductVersion", version),
    ];
    // English, in Unicode.
    let texts = block("StringFileInfo", true, &[], 0, &[block("040904B0", true, &[], 0, &texts)]);
    let language = block("VarFileInfo", true, &[], 0, &[block("Translation", false, &[0x09, 0x04, 0xB0, 0x04], 4, &[])]);
    block("VS_VERSION_INFO", false, &fixed, fixed.len(), &[texts, language])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn program(icon: Option<&[u8]>) -> Program<'_> {
        Program { description: "Größe", file_name: "x.exe", needs_administrator: true, icon }
    }

    /// Kind, number and data of each resource.
    fn read(mut all: &[u8]) -> Vec<(u16, u16, &[u8])> {
        let mut found = Vec::new();
        while !all.is_empty() {
            let number = |at: usize| u32::from_le_bytes(all[at..at + 4].try_into().unwrap());
            assert_eq!(number(4), 32);
            let (length, kind, own) = (number(0) as usize, number(8), number(12));
            assert_eq!((kind & 0xFFFF, own & 0xFFFF), (0xFFFF, 0xFFFF));
            found.push(((kind >> 16) as u16, (own >> 16) as u16, &all[32..32 + length]));
            all = &all[32 + length.next_multiple_of(4)..];
        }
        found
    }

    #[test]
    fn everything_is_in_its_place() {
        // Two pictures of 3 and 5 bytes.
        let mut icon = vec![0, 0, 1, 0, 2, 0];
        for (length, start) in [(3u32, 38u32), (5, 41)] {
            icon.extend([16, 16, 0, 0, 1, 0, 32, 0]);
            icon.extend(length.to_le_bytes());
            icon.extend(start.to_le_bytes());
        }
        icon.extend([1, 2, 3, 4, 5, 6, 7, 8]);
        let all = resources(&program(Some(&icon)), "1.2.3");
        let found = read(&all);
        assert_eq!(found[1..3], [(ICON, 1, &[1, 2, 3][..]), (ICON, 2, &[4, 5, 6, 7, 8])]);
        let (kind, number, group) = found[3];
        assert_eq!((kind, number, group.len(), group[4], group[18], group[32]), (ICON_GROUP, 1, 6 + 2 * 14, 2, 1, 2));
        assert_eq!((found[4].0, found[5].0, found.len()), (VERSION, MANIFEST, 6));
        assert!(String::from_utf8(found[5].2.to_vec()).unwrap().contains("requireAdministrator"));
    }

    #[test]
    fn the_version_can_be_read() {
        let info = version_info(&program(None), "1.2.3");
        assert_eq!(usize::from(u16::from_le_bytes([info[0], info[1]])), info.len());
        // The key ends at 6 + 32 bytes, and the next multiple of 4 is 40.
        assert_eq!(info[40..44], 0xFEEF_04BDu32.to_le_bytes());
        assert_eq!(info[48..56], [2, 0, 1, 0, 0, 0, 3, 0]);
        let place = info.windows(12).position(|part| *part == wide("Größe")).unwrap();
        assert_eq!(place % 4, 0);
    }
}
