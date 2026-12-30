//! A picture in memory, to draw on before the window gets it.

use std::ffi::c_void;

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GdiFlush,
    GetDC, HBITMAP, HDC, HGDIOBJ, ReleaseDC, SRCCOPY, SelectObject,
};
use windows::core::Result;

/// Has 4 bytes for each pixel: blue, green, red, and one that means nothing.
pub(crate) struct Memory {
    pub(crate) context: HDC,
    bitmap: HBITMAP,
    before: HGDIOBJ,
    #[cfg(feature = "testing")]
    bits: *const u8,
    pub(crate) size: (u32, u32),
}

impl Memory {
    pub(crate) fn blank(size: (u32, u32)) -> Result<Self> {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size.0 as i32,
                biHeight: -(size.1 as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        // SAFETY: the structures are complete, and `bits` is writable. Everything is freed by `drop`. Without a
        // context nothing can be drawn, which is noticed then.
        unsafe {
            let mut bits = std::ptr::null_mut::<c_void>();
            let bitmap = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0)?;
            let context = CreateCompatibleDC(None);
            let before = SelectObject(context, bitmap.into());
            Ok(Self {
                context,
                bitmap,
                before,
                #[cfg(feature = "testing")]
                bits: bits.cast(),
                size,
            })
        }
    }

    /// Copies everything into a window, except for what the text box in it covers.
    pub(crate) fn show_in(&self, window: HWND) {
        // SAFETY: both contexts exist, and that of the window is given back. Windows collects what is drawn, and
        // GdiFlush makes it visible at once.
        unsafe {
            let inside = GetDC(Some(window));
            let _ = BitBlt(inside, 0, 0, self.size.0 as i32, self.size.1 as i32, Some(self.context), 0, 0, SRCCOPY);
            ReleaseDC(Some(window), inside);
            let _ = GdiFlush();
        }
    }

    #[cfg(feature = "testing")]
    pub(crate) fn copy(&self) -> crate::draw::Picture {
        // SAFETY: the bitmap has 4 bytes for each pixel and is not changed while it is copied.
        let mut pixels = unsafe {
            let _ = GdiFlush();
            std::slice::from_raw_parts(self.bits, self.size.0 as usize * self.size.1 as usize * 4).to_vec()
        };
        // The text box knows nothing of the fourth byte and leaves it empty.
        pixels.chunks_mut(4).for_each(|pixel| pixel[3] = 255);
        crate::draw::Picture { width: self.size.0, height: self.size.1, pixels }
    }
}

impl Drop for Memory {
    fn drop(&mut self) {
        // SAFETY: all of it was made by `blank` and is freed only here.
        unsafe {
            SelectObject(self.context, self.before);
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.context);
        }
    }
}
