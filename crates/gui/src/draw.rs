//! Drawing with Direct2D and DirectWrite. All lengths are in units of 1/96 inch, whatever the monitor.

use std::collections::HashMap;
use std::ops::Range;

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D_SIZE_U, D2D1_ALPHA_MODE_IGNORE, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, D2D1_BITMAP_PROPERTIES, D2D1_DRAW_TEXT_OPTIONS_CLIP,
    D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT, D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_RENDER_TARGET_PROPERTIES,
    D2D1_RENDER_TARGET_TYPE_SOFTWARE, D2D1_ROUNDED_RECT, D2D1CreateFactory, ID2D1Bitmap, ID2D1DCRenderTarget, ID2D1Factory,
    ID2D1SolidColorBrush,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT, DWRITE_FONT_WEIGHT_SEMI_BOLD,
    DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_TRAILING,
    DWRITE_TEXT_METRICS, DWRITE_TEXT_RANGE, DWRITE_TRIMMING, DWRITE_TRIMMING_GRANULARITY_CHARACTER, DWRITE_WORD_WRAPPING_NO_WRAP,
    DWRITE_WORD_WRAPPING_WRAP, DWriteCreateFactory, IDWriteFactory, IDWriteFontCollection, IDWriteTextFormat, IDWriteTextLayout,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::core::{BOOL, HSTRING, Result, w};
use windows_numerics::Vector2;

use crate::memory::Memory;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self { x, y, width, height }
    }

    pub fn contains(&self, x: f32, y: f32) -> bool {
        (self.x..self.x + self.width).contains(&x) && (self.y..self.y + self.height).contains(&y)
    }

    /// Smaller by this much on each side.
    pub fn inset(&self, x: f32, y: f32) -> Self {
        Self::new(self.x + x, self.y + y, (self.width - 2.0 * x).max(0.0), (self.height - 2.0 * y).max(0.0))
    }

    pub fn right(&self) -> f32 {
        self.x + self.width
    }

    pub fn bottom(&self) -> f32 {
        self.y + self.height
    }

    fn raw(&self) -> D2D_RECT_F {
        D2D_RECT_F { left: self.x, top: self.y, right: self.right(), bottom: self.bottom() }
    }
}

/// `0xRRGGBB` and how opaque it is, from 0 to 1.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Color(pub u32, pub f32);

impl Color {
    pub const fn solid(rgb: u32) -> Self {
        Self(rgb, 1.0)
    }

    fn raw(self) -> D2D1_COLOR_F {
        let part = |shift: u32| (self.0 >> shift & 0xFF) as f32 / 255.0;
        D2D1_COLOR_F { r: part(16), g: part(8), b: part(0), a: self.1 }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Align {
    #[default]
    Left,
    Center,
    Right,
}

/// What to do with text that is too long.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Shorten {
    /// `A long na...`
    #[default]
    End,
    /// `A long na....pdf`, for names that have a short type at the end
    Name,
    /// `C:\Users\...\Pictures`
    Path,
    /// Goes on in the next line.
    Wrap,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Font {
    pub size: f32,
    /// 400 is normal, 600 is half bold.
    pub weight: u16,
    pub align: Align,
    pub shorten: Shorten,
    /// The font with the symbols that Windows itself uses.
    is_symbols: bool,
}

impl Font {
    pub const fn new(size: f32, weight: u16) -> Self {
        Self { size, weight, align: Align::Left, shorten: Shorten::End, is_symbols: false }
    }

    /// Symbols such as `\u{E713}` for settings, in the middle of their place.
    pub const fn symbols(size: f32) -> Self {
        Self { size, weight: 400, align: Align::Center, shorten: Shorten::End, is_symbols: true }
    }

    pub const fn align(self, align: Align) -> Self {
        Self { align, ..self }
    }

    pub const fn shorten(self, shorten: Shorten) -> Self {
        Self { shorten, ..self }
    }
}

/// An image with 4 bytes for each pixel: blue, green, red and opacity. The colours are already multiplied
/// by the opacity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

/// The font that somebody wants, as a key: size in eighths, weight, alignment, shortening, symbols or not.
type FormatKey = (u32, u16, Align, Shorten, bool);

pub(crate) struct Renderer {
    window: HWND,
    factory: ID2D1Factory,
    write: IDWriteFactory,
    /// The newer of the two standard fonts, if the PC has it, and the same for symbols.
    family: HSTRING,
    symbols: HSTRING,
    formats: HashMap<FormatKey, IDWriteTextFormat>,
    surface: Option<Surface>,
    /// The last picture of the window.
    pub(crate) memory: Option<Memory>,
}

/// Everything that belongs together while drawing.
struct Surface {
    target: ID2D1DCRenderTarget,
    brush: ID2D1SolidColorBrush,
    mark: ID2D1SolidColorBrush,
    bitmaps: HashMap<u64, ID2D1Bitmap>,
}

/// Pictures to keep ready.
const MOST_BITMAPS: usize = 500;

impl Renderer {
    pub(crate) fn new(window: HWND) -> Result<Self> {
        // SAFETY: both only create objects, which are freed when they are dropped. The out parameter is
        // writable.
        let (factory, write, fonts) = unsafe {
            let factory: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let write: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let mut fonts: Option<IDWriteFontCollection> = None;
            write.GetSystemFontCollection(&mut fonts, false)?;
            (factory, write, fonts)
        };
        let choose = |newer: &str, older: &str| {
            let (name, mut index, mut exists) = (HSTRING::from(newer), 0, BOOL(0));
            // SAFETY: the out parameters are writable, and the name ends with a null.
            let is_there = fonts.as_ref().is_some_and(|fonts| unsafe { fonts.FindFamilyName(&name, &mut index, &mut exists) }.is_ok());
            if is_there && exists.as_bool() { name } else { HSTRING::from(older) }
        };
        Ok(Self {
            window,
            family: choose("Segoe UI Variable Text", "Segoe UI"),
            symbols: choose("Segoe Fluent Icons", "Segoe MDL2 Assets"),
            factory,
            write,
            formats: HashMap::new(),
            surface: None,
            memory: None,
        })
    }

    pub(crate) fn family(&self) -> &HSTRING {
        &self.family
    }

    fn surface(&mut self) -> Result<&mut Surface> {
        if self.surface.is_none() {
            let properties = D2D1_RENDER_TARGET_PROPERTIES {
                // Drawing with the processor needs no graphics driver, which would take longer to start and more
                // memory than the rest of the program.
                r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
                pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_IGNORE },
                ..Default::default()
            };
            let black = Color::solid(0).raw();
            // SAFETY: the structures are complete, and the colour is readable.
            let (target, brush, mark) = unsafe {
                let target = self.factory.CreateDCRenderTarget(&properties)?;
                let (brush, mark) = (target.CreateSolidColorBrush(&black, None)?, target.CreateSolidColorBrush(&black, None)?);
                (target, brush, mark)
            };
            self.surface = Some(Surface { target, brush, mark, bitmaps: HashMap::new() });
        }
        Ok(self.surface.as_mut().expect("just made"))
    }

    /// Draws the whole window, but only in memory. [`Renderer::show`] makes it visible.
    ///
    /// Direct2D could also draw into the window without this detour. But if that is all it is told, it draws nothing
    /// while no monitor is switched on, without saying so, and whoever uses the PC from somewhere else looks
    /// through the window. And if it is given the window's context, it first fetches what is in the window already.
    /// When that has just been opened, the graphics card keeps it waiting: usually for 15 milliseconds, but for half
    /// a second if other programs keep the card busy.
    pub(crate) fn paint(&mut self, size: (u32, u32), scale: f32, action: impl FnOnce(&mut Canvas)) -> Result<()> {
        if self.memory.as_ref().is_none_or(|memory| memory.size != size) {
            self.memory = Some(Memory::blank(size)?);
        }
        let context = self.memory.as_ref().expect("just made").context;
        let place = RECT { left: 0, top: 0, right: size.0 as i32, bottom: size.1 as i32 };
        let result = self.surface().and_then(|surface| {
            // SAFETY: the context exists as long as the memory, and EndDraw follows below.
            unsafe {
                surface.target.BindDC(context, &place)?;
                surface.target.SetDpi(96.0 * scale, 96.0 * scale);
                surface.target.BeginDraw();
            }
            Ok(())
        });
        let result = result.and_then(|()| {
            action(&mut Canvas { renderer: self });
            let surface = self.surface.as_ref().expect("only removed below");
            // SAFETY: follows BeginDraw.
            unsafe { surface.target.EndDraw(None, None) }
        });
        // Whatever has happened to it, a new one has better chances.
        if result.is_err() {
            self.surface = None;
        }
        result
    }

    /// Puts what has been drawn into the window.
    pub(crate) fn show(&self) {
        if let Some(memory) = &self.memory {
            memory.show_in(self.window);
        }
    }

    fn format(&mut self, font: Font) -> Result<IDWriteTextFormat> {
        let key = ((font.size * 8.0) as u32, font.weight, font.align, font.shorten, font.is_symbols);
        if let Some(format) = self.formats.get(&key) {
            return Ok(format.clone());
        }
        let align = match font.align {
            Align::Left => DWRITE_TEXT_ALIGNMENT_LEADING,
            Align::Center => DWRITE_TEXT_ALIGNMENT_CENTER,
            Align::Right => DWRITE_TEXT_ALIGNMENT_TRAILING,
        };
        let family = if font.is_symbols { &self.symbols } else { &self.family };
        let weight = DWRITE_FONT_WEIGHT(font.weight.into());
        // SAFETY: all texts end with a null, and all structures live until the calls return.
        let format = unsafe {
            let (style, stretch) = (DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL);
            let format = self.write.CreateTextFormat(family, None, weight, style, stretch, font.size, w!("en-us"))?;
            format.SetTextAlignment(align)?;
            if font.shorten == Shorten::Wrap {
                format.SetWordWrapping(DWRITE_WORD_WRAPPING_WRAP)?;
            } else {
                format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
                format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
                // Everything from the last one on stays.
                let (delimiter, count) = match font.shorten {
                    Shorten::Path => ('\\' as u32, 1),
                    Shorten::Name => ('.' as u32, 1),
                    Shorten::End | Shorten::Wrap => (0, 0),
                };
                let trimming = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter, delimiterCount: count };
                let sign = self.write.CreateEllipsisTrimmingSign(&format)?;
                format.SetTrimming(&trimming, &sign)?;
            }
            format
        };
        self.formats.insert(key, format.clone());
        Ok(format)
    }

    fn layout(&mut self, text: &[u16], font: Font, width: f32, height: f32) -> Result<IDWriteTextLayout> {
        let format = self.format(font)?;
        // SAFETY: the text and the format are valid, and the layout keeps its own copy.
        unsafe { self.write.CreateTextLayout(text, &format, width.max(0.0), height.max(0.0)) }
    }
}

/// Whether this part of a text can have another weight than the rest. Windows puts each weight together for itself.
/// But Arabic letters are joined, and in many scripts there are signs around the letter before them, or two letters
/// become one. All of that would be torn apart where the weight changes.
fn can_be_bold(text: &str, part: &Range<usize>) -> bool {
    let stands_alone = |c: &char| {
        matches!(c,
            // Latin, Greek, Cyrillic, Armenian and Hebrew without signs that belong to the letter before them,
            '\0'..='\u{2FF}' | '\u{370}'..='\u{482}' | '\u{48A}'..='\u{590}' | '\u{5D0}'..='\u{5EA}' | '\u{1E00}'..='\u{1FFF}'
            // punctuation and symbols without joiners,
            | '\u{2010}'..='\u{2027}' | '\u{2030}'..='\u{205F}' | '\u{2070}'..='\u{20CF}' | '\u{2100}'..='\u{218F}'
            // Chinese, Japanese and Korean.
            | '\u{2E80}'..='\u{3029}' | '\u{3030}'..='\u{3098}' | '\u{309B}'..='\u{A4CF}' | '\u{AC00}'..='\u{D7A3}'
            | '\u{F900}'..='\u{FAFF}' | '\u{FF00}'..='\u{FF9D}' | '\u{FFA0}'..='\u{FFEF}')
    };
    let is_free = |at: usize| {
        let (before, after) = text.split_at_checked(at).unwrap_or_default();
        before.chars().next_back().iter().chain(after.chars().next().iter()).all(stands_alone)
    };
    is_free(part.start) && is_free(part.end)
}

/// What can be drawn on. Whatever fails is left out of the picture; there is nothing better to do.
pub struct Canvas<'a> {
    renderer: &'a mut Renderer,
}

impl Canvas<'_> {
    fn surface(&mut self) -> &mut Surface {
        self.renderer.surface.as_mut().expect("there is one while painting")
    }

    pub fn clear(&mut self, color: Color) {
        // SAFETY: the colour is readable, and this is between BeginDraw and EndDraw, as everything below.
        unsafe { self.surface().target.Clear(Some(&color.raw())) };
    }

    pub fn fill(&mut self, rect: Rect, radius: f32, color: Color) {
        let surface = self.surface();
        let rounded = D2D1_ROUNDED_RECT { rect: rect.raw(), radiusX: radius, radiusY: radius };
        // SAFETY: the brush belongs to the same target, and the rectangle is readable.
        unsafe {
            surface.brush.SetColor(&color.raw());
            if radius > 0.0 {
                surface.target.FillRoundedRectangle(&rounded, &surface.brush);
            } else {
                surface.target.FillRectangle(&rounded.rect, &surface.brush);
            }
        }
    }

    /// Draws the edge of a rectangle. The line is inside of it.
    pub fn outline(&mut self, rect: Rect, radius: f32, width: f32, color: Color) {
        let surface = self.surface();
        let half = width / 2.0;
        let rounded = D2D1_ROUNDED_RECT { rect: rect.inset(half, half).raw(), radiusX: radius - half, radiusY: radius - half };
        // SAFETY: as in `fill`.
        unsafe {
            surface.brush.SetColor(&color.raw());
            surface.target.DrawRoundedRectangle(&rounded, &surface.brush, width, None);
        }
    }

    pub fn line(&mut self, from: (f32, f32), to: (f32, f32), width: f32, color: Color) {
        let surface = self.surface();
        let point = |(x, y): (f32, f32)| Vector2 { X: x, Y: y };
        // SAFETY: as in `fill`.
        unsafe {
            surface.brush.SetColor(&color.raw());
            surface.target.DrawLine(point(from), point(to), &surface.brush, width, None);
        }
    }

    /// Draws text and returns how wide it is.
    pub fn text(&mut self, text: &str, rect: Rect, font: Font, color: Color) -> f32 {
        self.marked_text(text, &[], rect, font, color, color)
    }

    /// Draws text in which some parts, given by their positions in bytes, have another colour.
    pub fn marked_text(&mut self, text: &str, marks: &[Range<usize>], rect: Rect, font: Font, color: Color, mark: Color) -> f32 {
        if text.is_empty() {
            return 0.0;
        }
        let units: Vec<u16> = text.encode_utf16().collect();
        let Ok(layout) = self.renderer.layout(&units, font, rect.width, rect.height) else { return 0.0 };
        let surface = self.surface();
        let count = |text: &str| text.encode_utf16().count() as u32;
        let mut metrics = DWRITE_TEXT_METRICS::default();
        // SAFETY: the brushes belong to the target, and the ranges are inside the text because `get` has
        // checked them. The metrics are writable.
        unsafe {
            surface.brush.SetColor(&color.raw());
            surface.mark.SetColor(&mark.raw());
            for range in marks {
                let (Some(before), Some(marked)) = (text.get(..range.start), text.get(range.clone())) else { continue };
                let place = DWRITE_TEXT_RANGE { startPosition: count(before), length: count(marked) };
                // Without this the text only looks a little different.
                let _ = layout.SetDrawingEffect(&surface.mark, place);
                if can_be_bold(text, range) {
                    let _ = layout.SetFontWeight(DWRITE_FONT_WEIGHT_SEMI_BOLD, place);
                }
            }
            let options = D2D1_DRAW_TEXT_OPTIONS_CLIP | D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT;
            surface.target.DrawTextLayout(Vector2 { X: rect.x, Y: rect.y }, &layout, &surface.brush, options);
            let _ = layout.GetMetrics(&mut metrics);
        }
        metrics.widthIncludingTrailingWhitespace.min(rect.width)
    }

    /// How wide text would be in one line.
    pub fn measure(&mut self, text: &str, font: Font) -> f32 {
        let units: Vec<u16> = text.encode_utf16().collect();
        let Ok(layout) = self.renderer.layout(&units, font, 10_000.0, 100.0) else { return 0.0 };
        let mut metrics = DWRITE_TEXT_METRICS::default();
        // SAFETY: the metrics are writable.
        let _ = unsafe { layout.GetMetrics(&mut metrics) };
        metrics.widthIncludingTrailingWhitespace
    }

    /// Draws a picture. The same number has to mean the same picture every time.
    pub fn picture(&mut self, number: u64, picture: &Picture, rect: Rect) {
        let surface = self.surface();
        if !surface.bitmaps.contains_key(&number) {
            if surface.bitmaps.len() >= MOST_BITMAPS {
                surface.bitmaps.clear();
            }
            if picture.pixels.len() < picture.width as usize * picture.height as usize * 4 {
                return;
            }
            let properties = D2D1_BITMAP_PROPERTIES {
                pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
                dpiX: 96.0,
                dpiY: 96.0,
            };
            let size = D2D_SIZE_U { width: picture.width, height: picture.height };
            // SAFETY: there are enough pixels, as checked above, and they are copied.
            let made = unsafe { surface.target.CreateBitmap(size, Some(picture.pixels.as_ptr().cast()), picture.width * 4, &properties) };
            let Ok(bitmap) = made else { return };
            surface.bitmaps.insert(number, bitmap);
        }
        let bitmap = &surface.bitmaps[&number];
        // SAFETY: the bitmap belongs to the target, and the rectangle is readable.
        unsafe { surface.target.DrawBitmap(bitmap, Some(&rect.raw()), 1.0, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, None) };
    }

    /// Draws only inside a rectangle.
    pub fn clipped(&mut self, rect: Rect, action: impl FnOnce(&mut Self)) {
        // SAFETY: the rectangle is readable, and Pop follows.
        unsafe { self.surface().target.PushAxisAlignedClip(&rect.raw(), D2D1_ANTIALIAS_MODE_PER_PRIMITIVE) };
        action(self);
        // SAFETY: follows Push.
        unsafe { self.surface().target.PopAxisAlignedClip() };
    }
}

#[cfg(test)]
mod tests {
    use super::can_be_bold;

    #[test]
    fn letters_that_belong_together_keep_one_weight() {
        let part_of = |text: &str, part: &str| {
            let at = text.find(part).unwrap();
            can_be_bold(text, &(at..at + part.len()))
        };
        for (text, part) in
            [("report.pdf", "port"), ("Отчёт", "чёт"), ("年度報告", "度報"), ("דוח שנתי", "שנ"), ("보고서", "고"), ("a", "a")]
        {
            assert!(part_of(text, part), "{text}");
        }
        for (text, part) in
            [("تقرير", "قرير"), ("रिपोर्ट", "रिप"), ("resume\u{301}", "resume"), ("\u{1100}\u{1161}", "\u{1100}"), ("👩\u{200D}👧", "👩")]
        {
            assert!(!part_of(text, part), "{text}");
        }
        // Whatever the numbers are, nothing goes wrong.
        assert!(can_be_bold("é", &(1..9)));
    }
}
