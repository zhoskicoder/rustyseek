//! What screen readers such as Narrator and NVDA say.
//!
//! The text box is one of Windows, and they know it. Everything else is only drawn, so it is told to them
//! whenever something changes.

use windows::Win32::Foundation::HWND;
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::{
    IRawElementProviderSimple, IRawElementProviderSimple_Impl, NotificationKind_Other, NotificationProcessing_ImportantMostRecent,
    ProviderOptions, ProviderOptions_ServerSideProvider, UIA_PATTERN_ID, UIA_PROPERTY_ID, UiaClientsAreListening, UiaHostProviderFromHwnd,
    UiaRaiseNotificationEvent,
};
use windows::core::{BSTR, Error, IUnknown, Result, implement};

/// The window, when Windows asks who is speaking. It has to be an object of this program: if it is the one that
/// Windows itself has for the window, Windows takes the text and says that all is well, but nobody hears it.
#[implement(IRawElementProviderSimple)]
struct Speaker {
    window: HWND,
}

impl IRawElementProviderSimple_Impl for Speaker_Impl {
    fn ProviderOptions(&self) -> Result<ProviderOptions> {
        Ok(ProviderOptions_ServerSideProvider)
    }

    fn GetPatternProvider(&self, _: UIA_PATTERN_ID) -> Result<IUnknown> {
        Err(Error::empty())
    }

    fn GetPropertyValue(&self, _: UIA_PROPERTY_ID) -> Result<VARIANT> {
        Ok(VARIANT::default())
    }

    /// Windows knows everything else about it.
    fn HostRawElementProvider(&self) -> Result<IRawElementProviderSimple> {
        // SAFETY: only passes the window. If it is gone, this is an error.
        unsafe { UiaHostProviderFromHwnd(self.window) }
    }
}

/// Speaks for one window.
pub(crate) struct Speech(IRawElementProviderSimple);

impl Speech {
    pub(crate) fn of(window: HWND) -> Self {
        Self(Speaker { window }.into())
    }

    /// Lets a screen reader say this, if there is one. What it is saying ends.
    pub(crate) fn say(&self, text: &str) {
        // SAFETY: only passes texts and an object that counts who uses it.
        unsafe {
            if UiaClientsAreListening().as_bool() {
                let (kind, processing) = (NotificationKind_Other, NotificationProcessing_ImportantMostRecent);
                let _ = UiaRaiseNotificationEvent(&self.0, kind, processing, &BSTR::from(text), &BSTR::from("RustySeek"));
            }
        }
    }
}
