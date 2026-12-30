//! Listens as a screen reader does. The window that speaks is never shown.

use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{Sender, channel};
use std::time::Duration;

use rustyseek_gui::{Event, Ui, quit_other, run};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};
use windows::Win32::UI::Accessibility::{
    CUIAutomation8, IUIAutomation5, IUIAutomationElement, IUIAutomationNotificationEventHandler,
    IUIAutomationNotificationEventHandler_Impl, NotificationKind, NotificationProcessing, TreeScope_Subtree,
};
use windows::Win32::UI::WindowsAndMessaging::FindWindowW;
use windows::core::{BSTR, HSTRING, Ref, Result, implement};

static IS_LISTENING: AtomicBool = AtomicBool::new(false);

#[implement(IUIAutomationNotificationEventHandler)]
struct Ear(Sender<String>);

impl IUIAutomationNotificationEventHandler_Impl for Ear_Impl {
    fn HandleNotificationEvent(
        &self,
        _: Ref<IUIAutomationElement>,
        _: NotificationKind,
        _: NotificationProcessing,
        text: &BSTR,
        _: &BSTR,
    ) -> Result<()> {
        let _ = self.0.send(text.to_string());
        Ok(())
    }
}

/// Other copies of this test have other windows.
fn class() -> String {
    format!("RustySeek speech test {}", std::process::id())
}

/// Returns the first thing that the window says.
fn listen() -> Option<String> {
    let (sender, heard) = channel();
    // SAFETY: Windows is started for this thread before it is used, and the text ends with a null.
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap();
        let window = (0..200).find_map(|_| {
            std::thread::sleep(Duration::from_millis(20));
            FindWindowW(&HSTRING::from(class()), None).ok()
        });
        let automation: IUIAutomation5 = CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER).unwrap();
        let element = automation.ElementFromHandle(window.expect("the window opens")).unwrap();
        let ear: IUIAutomationNotificationEventHandler = Ear(sender).into();
        automation.AddNotificationEventHandler(&element, TreeScope_Subtree, None, &ear).unwrap();
        IS_LISTENING.store(true, Relaxed);
        let text = heard.recv_timeout(Duration::from_secs(5)).ok();
        automation.RemoveNotificationEventHandler(&element, &ear).unwrap();
        text
    }
}

#[test]
fn screen_readers_hear_what_is_said() {
    let listener = std::thread::spawn(|| {
        let heard = std::panic::catch_unwind(listen);
        quit_other(&class());
        heard.unwrap()
    });
    let ended = run(&class(), "test", |ui: &Ui| {
        ui.set_timer(1, Some(50));
        |ui: &Ui, event| match event {
            Event::Timer(1) if IS_LISTENING.load(Relaxed) => ui.announce("Größe.txt, 1 of 3"),
            Event::Quit => ui.quit(),
            _ => {}
        }
    });
    ended.unwrap();
    assert_eq!(listener.join().unwrap().as_deref(), Some("Größe.txt, 1 of 3"));
}
