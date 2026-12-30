//! Shows the icon next to the clock for real, but not in the taskbar of whoever runs the tests: a new window station
//! has none, so this makes one that is late, loses an answer and starts again.

use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use rustyseek_gui::{Event, Ui, run};
use windows::Win32::Foundation::{GENERIC_ALL, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::StationsAndDesktops::{CreateDesktopW, CreateWindowStationW, SetProcessWindowStation, SetThreadDesktop};
use windows::Win32::UI::Shell::{NIM_ADD, NIM_DELETE, NIM_MODIFY, NIN_BALLOONUSERCLICK, NOTIFY_ICON_MESSAGE};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, FindWindowW, RegisterClassW, RegisterWindowMessageW, SendMessageW, WINDOW_EX_STYLE, WINDOW_STYLE,
    WM_COPYDATA, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_RBUTTONUP, WNDCLASSW,
};
use windows::core::w;

/// The taskbar.
#[derive(Default)]
struct Bar {
    has_icon: bool,
    /// The next time an icon is added, the answer comes too late.
    is_slow: bool,
    /// What it was told.
    told: Vec<NOTIFY_ICON_MESSAGE>,
    /// The message that a click on the icon causes.
    callback: u32,
}

static BAR: Mutex<Bar> = Mutex::new(Bar { has_icon: false, is_slow: true, told: Vec::new(), callback: 0 });

/// # Safety
/// Only Windows may call this, with the parameters that belong to the message.
unsafe extern "system" fn taskbar(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if message != WM_COPYDATA {
        // SAFETY: passes on what Windows has passed to this function.
        return unsafe { DefWindowProcW(window, message, wparam, lparam) };
    }
    // SAFETY: with this message Windows passes such a structure, and the number of bytes in it.
    let data = unsafe {
        let copy = &*(lparam.0 as *const COPYDATASTRUCT);
        std::slice::from_raw_parts(copy.lpData.cast::<u8>(), copy.cbData as usize)
    };
    let number = |at: usize| u32::from_le_bytes(data[4 * at..4 * at + 4].try_into().unwrap());
    let mut bar = BAR.lock().unwrap();
    let what = NOTIFY_ICON_MESSAGE(number(1));
    bar.told.push(what);
    bar.callback = number(6);
    let is_done = if what == NIM_ADD { !bar.has_icon } else { bar.has_icon };
    match what {
        NIM_ADD => bar.has_icon = true,
        NIM_DELETE => bar.has_icon = false,
        _ => {}
    }
    let is_too_late = what == NIM_ADD && std::mem::take(&mut bar.is_slow);
    LRESULT((is_done && !is_too_late).into())
}

#[test]
fn the_icon_is_there_in_the_end() {
    let mut child = Command::new(std::env::current_exe().unwrap());
    let output = child.args(["--ignored", "--exact", "in_a_station_of_its_own", "--nocapture"]).output().unwrap();
    let said = String::from_utf8_lossy(&output.stdout) + String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success() && said.contains("1 passed"), "{said}");
}

#[test]
#[ignore = "changes the window station of its process, so the other test starts it in a new one"]
fn in_a_station_of_its_own() {
    const CLASS: &str = "RustySeek tray test";
    // SAFETY: the texts end with a null, and this thread has no windows yet. Nothing is ever closed, so it stays
    // valid until the process ends.
    unsafe {
        let station = CreateWindowStationW(None, 0, GENERIC_ALL.0, None).expect("a new window station");
        SetProcessWindowStation(station).expect("the process moves there");
        let desktop = CreateDesktopW(w!("Test"), None, None, Default::default(), GENERIC_ALL.0, None).expect("a new desktop");
        SetThreadDesktop(desktop).expect("the thread moves there");
    }
    let send = |message: u32, lparam: u32| {
        // SAFETY: the names end with a null, and the numbers mean what the window expects.
        unsafe {
            let window = FindWindowW(w!("RustySeek tray test"), None).unwrap();
            SendMessageW(window, message, None, Some(LPARAM(lparam as isize)));
        }
    };
    let told = || std::mem::take(&mut BAR.lock().unwrap().told);
    let (mut step, since) = (0, Instant::now());
    let ended = run(CLASS, "test", |ui: &Ui| {
        // Nobody is there who could hear that.
        ui.set_tray(Some("one"));
        ui.set_timer(1, Some(50));
        let mut clicks = Vec::new();
        move |ui: &Ui, event| match (event, step) {
            // Nobody should have to wait for ever.
            _ if since.elapsed() > Duration::from_secs(20) => panic!("step {step}, told {:?}", told()),
            (Event::Timer(1), 0) => {
                let class = WNDCLASSW { lpfnWndProc: Some(taskbar), lpszClassName: w!("Shell_TrayWnd"), ..Default::default() };
                // SAFETY: the structure is complete, the names end with a null, and the function has the right form.
                unsafe {
                    RegisterClassW(&class);
                    let (style, more) = (WINDOW_STYLE(0), WINDOW_EX_STYLE(0));
                    CreateWindowExW(more, w!("Shell_TrayWnd"), None, style, 0, 0, 0, 0, None, None, None, None).unwrap();
                }
                step = 1;
            }
            (Event::Timer(1), 1) if BAR.lock().unwrap().told.len() >= 3 => {
                // At first there is nothing to change. The next time there is.
                assert_eq!(told(), [NIM_MODIFY, NIM_ADD, NIM_MODIFY]);
                step = 2;
            }
            (Event::Timer(1), 2) => {
                ui.set_tray(Some("two"));
                assert_eq!(told(), [NIM_MODIFY]);
                // The size of everything on the screen has changed.
                // SAFETY: the name ends with a null.
                let created = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
                send(created, 0);
                assert_eq!(told(), [NIM_MODIFY]);
                // The taskbar has crashed and is new.
                BAR.lock().unwrap().has_icon = false;
                send(created, 0);
                assert_eq!(told(), [NIM_MODIFY, NIM_ADD]);
                let callback = BAR.lock().unwrap().callback;
                let double = [WM_LBUTTONDOWN, WM_LBUTTONUP, WM_LBUTTONDBLCLK, WM_LBUTTONUP];
                double.into_iter().chain([WM_RBUTTONUP, NIN_BALLOONUSERCLICK]).for_each(|what| send(callback, what));
                step = 3;
            }
            (Event::Timer(1), 3) => {
                assert_eq!(clicks, [Event::TrayClick(false), Event::Show, Event::TrayClick(true), Event::Show]);
                assert!(told().is_empty(), "nobody asks again when all is well");
                ui.set_tray(None);
                assert_eq!((told(), BAR.lock().unwrap().has_icon), (vec![NIM_DELETE], false));
                ui.quit();
            }
            (event @ (Event::TrayClick(_) | Event::Show), _) => clicks.push(event),
            _ => {}
        }
    });
    assert_eq!(ended.unwrap(), rustyseek_gui::Ended::Quit);
}
