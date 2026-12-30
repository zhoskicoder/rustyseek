//! Icons, apps, and opening things. Most of this can take long, so it belongs into other threads than the
//! window's.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString, c_void};
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{FromRawHandle, OwnedHandle};
use std::path::Path;
use std::time::Duration;

use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HWND, MAX_PATH, SIZE};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, DeleteObject, GetDC, GetDIBits, GetObjectW, HBITMAP, ReleaseDC,
};
use windows::Win32::Security::{TOKEN_DUPLICATE, TOKEN_QUERY};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize, IPersistFile,
};
use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows::Win32::System::Threading::{CreateMutexW, GetCurrentProcess, OpenProcessToken};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    BHID_EnumItems, FOLDERID_AppsFolder, IEnumShellItems, ILFree, IShellItem, IShellItemImageFactory, IShellLinkW, KF_FLAG_DEFAULT,
    SEE_MASK_FLAG_NO_UI, SEE_MASK_INVOKEIDLIST, SEE_MASK_NOASYNC, SHCreateItemFromIDList, SHCreateItemFromParsingName, SHELLEXECUTEINFOW,
    SHGetKnownFolderItem, SHGetKnownFolderPath, SHOpenFolderAndSelectItems, SHParseDisplayName, SHSimpleIDListFromPath, SIGDN,
    SIGDN_NORMALDISPLAY, SIGDN_PARENTRELATIVEPARSING, SIIGBF_ICONONLY, ShellExecuteExW, ShellLink,
};
use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_ICONINFORMATION, MB_OK, MessageBoxW, SW_SHOWNORMAL};
use windows::core::{GUID, HRESULT, HSTRING, Interface, PCWSTR, PWSTR, w};

use crate::draw::Picture;
use crate::wide;

/// Lets the current thread use the shell.
pub struct Com {
    /// Belongs to this thread.
    _not_send: std::marker::PhantomData<*const ()>,
}

impl Com {
    pub fn start() -> io::Result<Self> {
        // SAFETY: the reserved parameter is none, and `drop` undoes this in the same thread.
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) }.ok()?;
        Ok(Self { _not_send: std::marker::PhantomData })
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        // SAFETY: undoes the call in `start`, which has succeeded.
        unsafe { CoUninitialize() };
    }
}

fn wide_os(text: &OsStr) -> io::Result<Vec<u16>> {
    let units: Vec<u16> = text.encode_wide().chain([0]).collect();
    if units[..units.len() - 1].contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "the name contains a null"));
    }
    Ok(units)
}

/// The place of something in the shell, freed at the end.
struct Id(*mut ITEMIDLIST);

impl Drop for Id {
    fn drop(&mut self) {
        // SAFETY: the shell has made it, and it is freed only here.
        unsafe { ILFree(Some(self.0)) };
    }
}

impl Id {
    fn of(path: &OsStr) -> io::Result<Self> {
        let path = wide_os(path)?;
        let mut id = std::ptr::null_mut();
        // SAFETY: the path ends with a null, and the result is writable.
        unsafe { SHParseDisplayName(PCWSTR(path.as_ptr()), None, &mut id, 0, None)? };
        Ok(Self(id))
    }
}

/// Whose icon to get.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum IconOf {
    /// Of a file, folder or app itself. It has to exist.
    Item(OsString),
    /// Of any file with such a name. Nothing is read from its drive.
    Type(OsString),
}

/// "The data necessary to complete this operation is not yet available."
const PENDING: HRESULT = HRESULT(0x8000_000A_u32 as i32);

/// Gets an icon with about this many pixels on each side.
pub fn icon(of: &IconOf, pixels: u32) -> Option<Picture> {
    let size = SIZE { cx: pixels as i32, cy: pixels as i32 };
    let factory: IShellItemImageFactory = match of {
        IconOf::Item(name) => {
            let name = wide_os(name).ok()?;
            // SAFETY: the name ends with a null.
            unsafe { SHCreateItemFromParsingName(PCWSTR(name.as_ptr()), None) }.ok()?
        }
        IconOf::Type(name) => {
            let name = wide_os(name).ok()?;
            // SAFETY: the name ends with a null, and the ID is freed by `Id`.
            let id = unsafe { SHSimpleIDListFromPath(PCWSTR(name.as_ptr())) };
            if id.is_null() {
                return None;
            }
            let id = Id(id);
            // SAFETY: the ID is valid.
            unsafe { SHCreateItemFromIDList(id.0) }.ok()?
        }
    };
    // SAFETY: only passes numbers. The bitmap is deleted below.
    let get = || unsafe { factory.GetImage(size, SIIGBF_ICONONLY) };
    let mut bitmap = get();
    // When Windows is busy it says that the icon is on its way. All of this together takes two seconds.
    for wait in [10, 20, 40, 80, 150, 300, 500, 900] {
        if !bitmap.as_ref().is_err_and(|error| error.code() == PENDING) {
            break;
        }
        std::thread::sleep(Duration::from_millis(wait));
        bitmap = get();
    }
    let bitmap = bitmap.ok()?;
    let picture = pixels_of(bitmap);
    // SAFETY: the bitmap belongs to this function, and nobody uses it any more.
    let _ = unsafe { DeleteObject(bitmap.into()) };
    picture
}

fn pixels_of(bitmap: HBITMAP) -> Option<Picture> {
    let mut info = BITMAP::default();
    // SAFETY: the structure is writable and as large as stated.
    let got = unsafe { GetObjectW(bitmap.into(), size_of::<BITMAP>() as i32, Some((&raw mut info).cast())) };
    let (width, height) = (u32::try_from(info.bmWidth).ok()?, info.bmHeight.unsigned_abs());
    if got == 0 || width == 0 || height == 0 || width > 1024 || height > 1024 {
        return None;
    }
    let mut wanted = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            // Negative: the first line is at the top.
            biHeight: -(height as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut pixels = vec![0u8; width as usize * height as usize * 4];
    // SAFETY: the buffer has room for all lines with 4 bytes for each pixel, and the context is released.
    let lines = unsafe {
        let context = GetDC(None);
        let lines = GetDIBits(context, bitmap, 0, height, Some(pixels.as_mut_ptr().cast()), &mut wanted, DIB_RGB_COLORS);
        ReleaseDC(None, context);
        lines
    };
    if lines == 0 {
        return None;
    }
    let all = pixels.as_chunks_mut::<4>().0;
    if all.iter().all(|pixel| pixel[3] == 0) {
        // Old icons have no opacity at all.
        all.iter_mut().for_each(|pixel| pixel[3] = 255);
    } else if all.iter().any(|[blue, green, red, opacity]| blue.max(green).max(red) > opacity) {
        // In a picture that can be drawn, the colours have been multiplied with the opacity. Windows leaves
        // that out for icons.
        for [blue, green, red, opacity] in all {
            [blue, green, red].into_iter().for_each(|color| *color = ((u32::from(*color) * u32::from(*opacity) + 127) / 255) as u8);
        }
    }
    Some(Picture { width, height, pixels })
}

/// Something in the start menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct App {
    pub name: String,
    /// `shell:AppsFolder\` and this open it.
    pub id: OsString,
    /// Where it is, if there are several apps with this name and Windows says it.
    pub folder: Option<String>,
}

/// Everything in the start menu.
pub fn apps() -> io::Result<Vec<App>> {
    // SAFETY: the IDs are constants, and no token is passed.
    let all: IEnumShellItems = unsafe {
        let folder: IShellItem = SHGetKnownFolderItem(&FOLDERID_AppsFolder, KF_FLAG_DEFAULT, None)?;
        folder.BindToHandler(None, &BHID_EnumItems)?
    };
    let mut apps = Vec::new();
    loop {
        let (mut items, mut count) = ([None], 0);
        // SAFETY: there is room for one, which is the length of the slice.
        let more = unsafe { all.Next(&mut items, Some(&mut count)) };
        let [Some(item)] = items else { break };
        if let (Some(name), Some(id)) = (name_of(&item, SIGDN_NORMALDISPLAY), name_of(&item, SIGDN_PARENTRELATIVEPARSING)) {
            apps.push(App { name: name.to_string_lossy().into_owned(), id, folder: None });
        }
        if more.is_err() {
            break;
        }
    }
    Ok(told_apart(apps))
}

/// Two versions of a program often have the same name. Sometimes Windows also lists the same app twice.
fn told_apart(mut apps: Vec<App>) -> Vec<App> {
    let mut seen = HashSet::new();
    apps.retain(|app| seen.insert((app.name.clone(), app.id.clone())));
    let mut count = HashMap::<String, usize>::new();
    apps.iter().for_each(|app| *count.entry(app.name.to_lowercase()).or_default() += 1);
    for app in &mut apps {
        if count[&app.name.to_lowercase()] > 1 {
            app.folder = folder_of(&app.id);
        }
    }
    apps
}

/// The folder of a program with an ID such as `C:\Games\Chess\chess.exe`, which can also begin with the number of a
/// folder that Windows knows: `{6D809377-6AF0-444B-8957-A3773F02200E}\Chess\chess.exe`. Apps from the store have
/// other IDs.
fn folder_of(id: &OsStr) -> Option<String> {
    let (folder, _) = id.to_str()?.rsplit_once('\\')?;
    let Some((number, rest)) = folder.strip_prefix('{').and_then(|folder| folder.split_once('}')) else {
        return Some(folder.into());
    };
    let number = GUID::try_from(number).ok()?;
    // SAFETY: the number is readable, and no token is passed. The text is freed below.
    let start = unsafe { SHGetKnownFolderPath(&number, KF_FLAG_DEFAULT, None) }.ok()?;
    Some(format!("{}{rest}", taken(start).to_string_lossy()))
}

fn name_of(item: &IShellItem, kind: SIGDN) -> Option<OsString> {
    // SAFETY: only passes a number. The text is freed by `taken`.
    unsafe { item.GetDisplayName(kind) }.ok().map(taken)
}

/// Copies a text that Windows has made for this program, and frees it.
fn taken(text: PWSTR) -> OsString {
    // SAFETY: this is only called with texts that end with a null and belong to the caller, and only once.
    unsafe {
        let copy = OsString::from_wide(text.as_wide());
        CoTaskMemFree(Some(text.0.cast_const().cast::<c_void>()));
        copy
    }
}

/// What to do with something.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verb {
    /// The same as a double click in Explorer.
    Open,
    /// Windows asks the user first.
    AsAdmin,
    /// Shows the window with the size, the dates and the permissions.
    Properties,
}

/// Opens a file, folder, app or setting.
pub fn open(target: &OsStr, verb: Verb) -> io::Result<()> {
    let file = wide_os(target)?;
    // Programs expect to be started where they are, and everything else where the user is at home.
    let folder = Path::new(target).parent().filter(|folder| folder.is_absolute()).map(|folder| folder.as_os_str().to_owned());
    let folder = folder.or_else(|| std::env::var_os("USERPROFILE")).map(|folder| wide_os(&folder)).transpose()?;
    let (name, how) = match verb {
        Verb::Open => (PCWSTR::null(), SEE_MASK_NOASYNC),
        Verb::AsAdmin => (w!("runas"), SEE_MASK_NOASYNC),
        Verb::Properties => (w!("properties"), SEE_MASK_INVOKEIDLIST),
    };
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: how | SEE_MASK_FLAG_NO_UI,
        lpVerb: name,
        lpFile: PCWSTR(file.as_ptr()),
        lpDirectory: folder.as_ref().map_or(PCWSTR::null(), |folder| PCWSTR(folder.as_ptr())),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    // SAFETY: the texts end with a null and live until the call returns.
    let result = unsafe { ShellExecuteExW(&mut info) };
    result.map_err(|error| {
        // Windows starts no programs with such a path, and gives a number that it cannot explain itself.
        let is_too_long = file.len() > MAX_PATH as usize && error.message().is_empty();
        if is_too_long { io::Error::other("its path is too long for Windows") } else { error.into() }
    })
}

/// Shows a file or folder in an Explorer window.
pub fn reveal(path: &OsStr) -> io::Result<()> {
    let id = Id::of(path)?;
    // SAFETY: the ID is valid. Without a list of files the item itself is selected in its folder.
    unsafe { SHOpenFolderAndSelectItems(id.0, None, 0) }.map_err(io::Error::from)
}

/// Takes over changes to the environment variables, for example after an installer has added a folder to
/// `PATH`. Programs that are opened get the variables of this one.
pub(crate) fn refresh_environment() {
    let mut block = std::ptr::null_mut();
    // SAFETY: the handles are writable, valid and closed. The block consists of texts that end with a null,
    // and of an empty one at the end.
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY | TOKEN_DUPLICATE, &mut token).is_err() {
            return;
        }
        if CreateEnvironmentBlock(&mut block, Some(token), false).is_ok() {
            let mut at = block.cast::<u16>().cast_const();
            loop {
                let line = PCWSTR(at);
                let units = line.as_wide();
                if units.is_empty() {
                    break;
                }
                // Some names begin with an equals sign; they are none of the user's.
                if let Some(end) = units.iter().skip(1).position(|unit| *unit == u16::from(b'=')) {
                    let (name, value) = (OsString::from_wide(&units[..end + 1]), OsString::from_wide(&units[end + 2..]));
                    if units[0] != u16::from(b'=') {
                        // On Windows this may be called at any time.
                        std::env::set_var(name, value);
                    }
                }
                at = at.add(units.len() + 1);
            }
            let _ = DestroyEnvironmentBlock(block);
        }
        let _ = CloseHandle(token);
    }
}

/// Writes a file that opens a program, as they are in the start menu.
pub fn make_shortcut(file: &Path, program: &Path, description: &str) -> io::Result<()> {
    let program = HSTRING::from(program);
    // SAFETY: only passes texts to objects that Windows has just made.
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.SetPath(&program)?;
        link.SetDescription(&HSTRING::from(description))?;
        link.SetIconLocation(&program, 0)?;
        link.cast::<IPersistFile>()?.Save(&HSTRING::from(file), true)?;
    }
    Ok(())
}

/// Held by the only running copy of a program.
pub struct Single(#[expect(dead_code, reason = "exists only to be held")] OwnedHandle);

impl Single {
    /// `None` if another copy is running for this user.
    pub fn claim(name: &str) -> Option<Self> {
        let name = wide(&format!(r"Local\{name}"));
        // SAFETY: the name ends with a null. The last error is read right after the call, and the handle
        // is closed by its owner.
        unsafe {
            let handle = CreateMutexW(None, false, PCWSTR(name.as_ptr())).ok()?;
            let exists = GetLastError() == ERROR_ALREADY_EXISTS;
            let handle = OwnedHandle::from_raw_handle(handle.0);
            (!exists).then_some(Self(handle))
        }
    }
}

/// Tells the user something in a small window and waits until they close it.
pub fn message_box(title: &str, text: &str, is_error: bool) {
    let icon = if is_error { MB_ICONERROR } else { MB_ICONINFORMATION };
    // SAFETY: both texts end with a null.
    unsafe { MessageBoxW(Some(HWND::default()), &HSTRING::from(text), &HSTRING::from(title), MB_OK | icon) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icons_and_apps_are_found() {
        let _com = Com::start().unwrap();
        let windows = std::env::var_os("SystemRoot").unwrap();
        for of in [IconOf::Item(windows.clone()), IconOf::Type(r"Q:\no such drive\file.txt".into())] {
            let picture = icon(&of, 32).unwrap_or_else(|| panic!("no icon for {of:?}"));
            assert!((16..=256).contains(&picture.width) && picture.pixels.len() == (picture.width * picture.height * 4) as usize);
            let pixels = picture.pixels.as_chunks::<4>().0;
            assert!(pixels.iter().any(|pixel| pixel[3] > 0) && pixels.iter().any(|pixel| pixel[..3] != [0; 3]));
            assert!(pixels.iter().all(|[blue, green, red, opacity]| blue.max(green).max(red) <= opacity), "{of:?}");
        }
        assert!(icon(&IconOf::Item(r"C:\no such file".into()), 32).is_none());
        let apps = apps().unwrap();
        assert!(apps.len() > 5 && apps.iter().all(|app| !app.name.is_empty() && !app.id.is_empty()));
    }

    #[test]
    fn apps_with_the_same_name_can_be_told_apart() {
        let app = |name: &str, id: &str| App { name: name.into(), id: id.into(), folder: None };
        let apps = told_apart(vec![
            app("Chess", r"D:\games\Chess 2\chess.exe"),
            app("chess", r"{F38BF404-1D43-42F2-9305-67DE0B28FC23}\Chess 3\chess.exe"),
            app("Chess", "Chess.Store_5e1qkq7gw5abm!App"),
            app("Chess", "Chess.Store_5e1qkq7gw5abm!App"),
            app("Go", r"D:\games\go.exe"),
        ]);
        let windows = std::env::var("SystemRoot").unwrap();
        let folders: Vec<_> = apps.iter().map(|app| app.folder.clone()).collect();
        assert_eq!(folders, [Some(r"D:\games\Chess 2".into()), Some(format!(r"{windows}\Chess 3")), None, None]);
        assert_eq!(apps[3].name, "Go");
        assert_eq!(folder_of(OsStr::new(r"{no number}\a.exe")), None);
    }

    #[test]
    fn missing_things_are_reported() {
        let _com = Com::start().unwrap();
        assert!(open(OsStr::new(r"C:\no such file.txt"), Verb::Open).is_err());
        assert!(reveal(OsStr::new(r"C:\no such file.txt")).is_err());
        assert!(open(OsStr::new("a\0b"), Verb::Open).is_err());
    }

    #[test]
    fn long_paths_are_understood() {
        let _com = Com::start().unwrap();
        let root = std::env::temp_dir().join(format!("rustyseek long path {}", std::process::id()));
        let folder = root.join("a".repeat(150)).join("b".repeat(150));
        let real = |path: &Path| std::path::PathBuf::from(format!(r"\\?\{}", path.display()));
        std::fs::create_dir_all(real(&folder)).unwrap();
        let program = folder.join("nothing.exe");
        // Windows would only find out that this is no program if it tried to start it.
        std::fs::write(real(&program), "nothing").unwrap();
        assert!(Id::of(program.as_os_str()).is_ok());
        assert!(icon(&IconOf::Item(program.clone().into()), 32).is_some());
        let error = open(program.as_os_str(), Verb::Open).unwrap_err().to_string();
        assert!(!error.contains("OS Error"), "{error}");
        std::fs::remove_dir_all(real(&root)).unwrap();
    }

    #[test]
    fn the_environment_can_be_read_again() {
        let before = std::env::var("PATH").unwrap();
        refresh_environment();
        assert!(!std::env::var("PATH").unwrap().is_empty() && std::env::var_os("SystemRoot").is_some());
        // SAFETY: on Windows this may be called at any time.
        unsafe { std::env::set_var("PATH", before) };
    }

    #[test]
    fn only_one_copy_can_run() {
        let name = format!("RustySeek test {}", std::process::id());
        let first = Single::claim(&name).unwrap();
        assert!(Single::claim(&name).is_none());
        drop(first);
        assert!(Single::claim(&name).is_some());
    }
}
