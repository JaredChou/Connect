//! Thin, retained-per-paint GDI+ drawing helpers. No browser engine or GPU loop.
use anyhow::{Result, ensure};
use std::{cell::RefCell, collections::HashMap, ptr::null_mut};
use windows_sys::Win32::Graphics::{
    Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleDC, CreateDIBSection,
        DIB_RGB_COLORS, DeleteDC, DeleteObject, HBITMAP, HDC, HGDIOBJ, SRCCOPY, SelectObject,
    },
    GdiPlus::*,
};

pub const INK: u32 = 0xff171b28;
pub const MUTED: u32 = 0xff60687c;
pub const FADE: u32 = 0xff777f92;
pub const SOFT: u32 = 0xffeff1f6;
pub const BG: u32 = 0xfff6f7fb;
pub const WHITE: u32 = 0xffffffff;
pub const LINE: u32 = 0xffe3e6ef;
pub const DARK: u32 = 0xff202644;
pub const ACCENT: u32 = 0xff4156ee;
pub const MINT: u32 = 0xffc5d5ff;
pub const TINT: u32 = 0xffeef1ff;
pub const RED: u32 = 0xffbd3047;
pub const CORAL: u32 = 0xffffeef0;
pub const AMBER: u32 = 0xffac6315;
pub const SUCCESS: u32 = 0xff1cb77a;
pub fn mix(a: u32, b: u32, t: f32) -> u32 {
    let v = (t.clamp(0., 1.) * 256.).round() as u32;
    let pair = |x: u32, y: u32| ((x & 0xff00ff) * (256 - v) + (y & 0xff00ff) * v) >> 8 & 0xff00ff;
    pair(a, b) | (pair(a >> 8, b >> 8) << 8)
}

pub struct Library(usize);
impl Library {
    pub fn init() -> Result<Self> {
        unsafe {
            let mut token = 0;
            let init = GdiplusStartupInput {
                GdiplusVersion: 1,
                SuppressExternalCodecs: 1,
                ..Default::default()
            };
            ensure!(
                GdiplusStartup(&mut token, &init, null_mut()) == 0,
                "界面初始化失败"
            );
            Result::Ok(Self(token))
        }
    }
}
impl Drop for Library {
    fn drop(&mut self) {
        unsafe { GdiplusShutdown(self.0) }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Default)]
pub struct Box2(pub i32, pub i32, pub i32, pub i32);
impl Box2 {
    pub fn hit(self, x: i32, y: i32) -> bool {
        x >= self.0 && x < self.0 + self.2 && y >= self.1 && y < self.1 + self.3
    }
    pub fn rect(self) -> RectF {
        RectF {
            X: self.0 as f32,
            Y: self.1 as f32,
            Width: self.2 as f32,
            Height: self.3 as f32,
        }
    }
    pub fn inset(self, n: i32) -> Self {
        Self(self.0 + n, self.1 + n, self.2 - 2 * n, self.3 - 2 * n)
    }
    pub fn offset(self, x: i32, y: i32) -> Self {
        Self(self.0 + x, self.1 + y, self.2, self.3)
    }
}
pub fn utf16(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}
pub struct Canvas {
    pub scale: f32,
    tone: std::cell::Cell<f32>,
    g: *mut GpGraphics,
    chinese: *mut GpFontFamily,
    latin: *mut GpFontFamily,
    fonts: RefCell<HashMap<(i32, bool, bool), *mut GpFont>>,
    brushes: RefCell<HashMap<u32, *mut GpBrush>>,
    pens: RefCell<HashMap<(u32, u32), *mut GpPen>>,
    text: *mut GpStringFormat,
}
impl Canvas {
    pub fn new(dc: HDC, scale: f32) -> Option<Self> {
        unsafe {
            let mut g = null_mut();
            if GdipCreateFromHDC(dc, &mut g) != 0 {
                return None;
            }
            GdipSetSmoothingMode(g, SmoothingModeAntiAlias8x8);
            GdipSetPageUnit(g, UnitPixel);
            GdipSetTextRenderingHint(g, TextRenderingHintAntiAliasGridFit);
            GdipScaleWorldTransform(g, scale, scale, MatrixOrderAppend);
            let family = |name: &str| {
                let mut f = null_mut();
                if GdipCreateFontFamilyFromName(utf16(name).as_ptr(), null_mut(), &mut f) != 0 {
                    GdipGetGenericFontFamilySansSerif(&mut f);
                }
                f
            };
            let mut text = null_mut();
            GdipCreateStringFormat(StringFormatFlagsNoWrap, 0, &mut text);
            GdipSetStringFormatTrimming(text, StringTrimmingEllipsisCharacter);
            GdipSetStringFormatLineAlign(text, StringAlignmentCenter);
            Some(Self {
                g,
                scale,
                tone: Default::default(),
                chinese: family("Microsoft YaHei UI"),
                latin: family("Segoe UI"),
                fonts: Default::default(),
                brushes: Default::default(),
                pens: Default::default(),
                text,
            })
        }
    }
    fn font(&self, size: i32, bold: bool, latin: bool) -> *mut GpFont {
        *self
            .fonts
            .borrow_mut()
            .entry((size, bold, latin))
            .or_insert_with(|| unsafe {
                let mut f = null_mut();
                let family = if latin { self.latin } else { self.chinese };
                GdipCreateFont(
                    family,
                    size as f32,
                    if bold {
                        FontStyleBold
                    } else {
                        FontStyleRegular
                    },
                    UnitPixel,
                    &mut f,
                );
                f
            })
    }
    pub fn set_tone(&self, level: f32) {
        if self.tone.replace(level) == level {
            return;
        }
        // Keep fonts and the DIB, but never retain a brush per shade.
        unsafe {
            for (_, brush) in self.brushes.borrow_mut().drain() {
                GdipDeleteBrush(brush);
            }
            for (_, pen) in self.pens.borrow_mut().drain() {
                GdipDeletePen(pen);
            }
        }
    }
    fn paint(&self, color: u32) -> u32 {
        super::theme::color(color, self.tone.get())
    }
    fn brush(&self, color: u32) -> *mut GpBrush {
        self.literal(self.paint(color))
    }
    fn literal(&self, color: u32) -> *mut GpBrush {
        *self
            .brushes
            .borrow_mut()
            .entry(color)
            .or_insert_with(|| unsafe {
                let mut b = null_mut();
                GdipCreateSolidFill(color, &mut b);
                b.cast()
            })
    }
    fn pen(&self, color: u32, width: f32) -> *mut GpPen {
        let color = self.paint(color);
        *self
            .pens
            .borrow_mut()
            .entry((color, width.to_bits()))
            .or_insert_with(|| unsafe {
                let mut pen = null_mut();
                GdipCreatePen1(color, width, UnitPixel, &mut pen);
                GdipSetPenLineCap197819(pen, LineCapRound, LineCapRound, DashCapRound);
                GdipSetPenLineJoin(pen, LineJoinRound);
                pen
            })
    }
    fn path(&self, r: Box2, radius: i32) -> *mut GpPath {
        let RectF {
            X: x,
            Y: y,
            Width: w,
            Height: h,
        } = r.rect();
        let d = (radius * 2) as f32;
        let d = d.min(w).min(h).max(0.1);
        unsafe {
            let mut p = null_mut();
            GdipCreatePath(FillModeAlternate, &mut p);
            for (i, (px, py)) in [
                (x, y),
                (x + w - d, y),
                (x + w - d, y + h - d),
                (x, y + h - d),
            ]
            .into_iter()
            .enumerate()
            {
                GdipAddPathArc(p, px, py, d, d, 180. + i as f32 * 90., 90.);
            }
            GdipClosePathFigure(p);
            p
        }
    }
    pub fn rect(&self, r: Box2, color: u32) {
        let a = r.rect();
        unsafe {
            GdipFillRectangle(self.g, self.brush(color), a.X, a.Y, a.Width, a.Height);
        }
    }
    pub fn round(&self, r: Box2, radius: i32, color: u32) {
        self.round_rgb(r, radius, self.paint(color));
    }
    pub fn round_blend(&self, r: Box2, radius: i32, a: u32, b: u32, t: f32) {
        let fill = |v| super::theme::fill(v, self.tone.get());
        self.round_rgb(r, radius, mix(fill(a), fill(b), t));
    }
    fn round_rgb(&self, r: Box2, radius: i32, color: u32) {
        let p = self.path(r, radius);
        unsafe {
            GdipFillPath(self.g, self.literal(color), p);
            GdipDeletePath(p);
        }
    }
    pub fn gradient(&self, r: Box2, radius: i32, a: u32, b: u32) {
        let p = self.path(r, radius);
        unsafe {
            let mut gradient = null_mut();
            GdipCreateLineBrushFromRect(
                &r.inset(-2).rect(),
                self.paint(a),
                self.paint(b),
                LinearGradientModeForwardDiagonal,
                WrapModeTileFlipXY,
                &mut gradient,
            );
            GdipFillPath(self.g, gradient.cast(), p);
            GdipDeletePath(p);
            GdipDeleteBrush(gradient.cast());
        }
    }
    pub fn border(&self, r: Box2, radius: i32, color: u32, thickness: f32) {
        let p = self.path(r, radius);
        unsafe {
            GdipDrawPath(self.g, self.pen(color, thickness), p);
            GdipDeletePath(p);
        }
    }
    pub fn circle(&self, x: i32, y: i32, radius: i32, color: u32) {
        self.circle_rgb(x, y, radius, self.paint(color));
    }
    pub fn circle_rgb(&self, x: i32, y: i32, radius: i32, color: u32) {
        let d = (radius * 2) as f32;
        unsafe {
            GdipFillEllipse(
                self.g,
                self.literal(color),
                (x - radius) as f32,
                (y - radius) as f32,
                d,
                d,
            );
        }
    }
    pub fn arc(&self, r: Box2, a: f32, b: f32, color: u32, width: f32) {
        let rect = r.rect();
        unsafe {
            GdipDrawArc(
                self.g,
                self.pen(color, width),
                rect.X,
                rect.Y,
                rect.Width,
                rect.Height,
                a,
                b,
            );
        }
    }
    pub fn line(&self, x1: i32, y1: i32, x2: i32, y2: i32, color: u32, width: f32) {
        unsafe {
            GdipDrawLine(
                self.g,
                self.pen(color, width),
                x1 as f32,
                y1 as f32,
                x2 as f32,
                y2 as f32,
            );
        }
    }
    pub fn curve(&self, p: [i32; 8], color: u32, width: f32) {
        let [x, y, a, b, c, d, e, f] = p.map(|v| v as f32);
        unsafe {
            GdipDrawBezier(self.g, self.pen(color, width), x, y, a, b, c, d, e, f);
        }
    }
    pub fn clip(&self, r: Box2) {
        let a = r.rect();
        unsafe {
            GdipSetClipRect(self.g, a.X, a.Y, a.Width, a.Height, CombineModeReplace);
        }
    }
    pub fn translate(&self, x: i32, y: i32) {
        unsafe {
            GdipTranslateWorldTransform(self.g, x as f32, y as f32, MatrixOrderPrepend);
        }
    }
    pub fn reset(&self) {
        unsafe {
            GdipResetClip(self.g);
        }
    }
    fn label(&self, r: Box2, s: &str, size: i32, bold: bool, color: u32, align: i32, wrap: bool) {
        if s.is_empty() {
            return;
        }
        let utf = utf16(s);
        let font = self.font(size, bold, s.is_ascii());
        unsafe {
            GdipSetStringFormatAlign(self.text, align);
            GdipSetStringFormatFlags(self.text, if wrap { 0 } else { StringFormatFlagsNoWrap });
            GdipDrawString(
                self.g,
                utf.as_ptr(),
                utf.len() as i32 - 1,
                font,
                &r.rect(),
                self.text,
                if color == WHITE {
                    self.literal(WHITE)
                } else {
                    self.brush(color)
                },
            );
        }
    }
    pub fn text(&self, r: Box2, s: &str, size: i32, bold: bool, color: u32) {
        self.label(r, s, size, bold, color, StringAlignmentNear, false);
    }
    pub fn center(&self, r: Box2, s: &str, size: i32, bold: bool, color: u32) {
        self.label(r, s, size, bold, color, StringAlignmentCenter, false);
    }
    pub fn right(&self, r: Box2, s: &str, size: i32, bold: bool, color: u32) {
        self.label(r, s, size, bold, color, StringAlignmentFar, false);
    }
    pub fn wrapped(&self, r: Box2, s: &str, size: i32, color: u32) {
        self.label(r, s, size, false, color, StringAlignmentNear, true);
    }
    pub fn measure(&self, s: &str, size: i32, width: i32) -> (i32, i32) {
        let utf = utf16(s);
        let mut bounds = RectF::default();
        let rc = Box2(0, 0, width, 8000).rect();
        unsafe {
            GdipSetStringFormatFlags(self.text, 0);
            GdipSetStringFormatAlign(self.text, StringAlignmentNear);
            GdipMeasureString(
                self.g,
                utf.as_ptr(),
                utf.len() as i32 - 1,
                self.font(size, false, s.is_ascii()),
                &rc,
                self.text,
                &mut bounds,
                null_mut(),
                null_mut(),
            );
        }
        (bounds.Width.ceil() as i32, bounds.Height.ceil() as i32)
    }
}
impl Drop for Canvas {
    fn drop(&mut self) {
        unsafe {
            for &f in self.fonts.get_mut().values() {
                GdipDeleteFont(f);
            }
            for &b in self.brushes.get_mut().values() {
                GdipDeleteBrush(b);
            }
            for &p in self.pens.get_mut().values() {
                GdipDeletePen(p);
            }
            GdipDeleteStringFormat(self.text);
            GdipDeleteFontFamily(self.chinese);
            GdipDeleteFontFamily(self.latin);
            GdipDeleteGraphics(self.g);
        }
    }
}

// A DIB lets GDI+ rasterize directly into CPU-addressable pixels. Keep it
// between animation frames, then drop the bitmap and all paint resources.
pub(super) struct Buffer {
    dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    canvas: Option<Canvas>,
    w: i32,
    h: i32,
}
impl Buffer {
    pub fn new(screen: HDC, w: i32, h: i32, scale: f32) -> Option<Self> {
        if w <= 0 || h <= 0 || (w as u64) * (h as u64) > 32_000_000 {
            return None;
        }
        unsafe {
            let dc = CreateCompatibleDC(screen);
            if dc.is_null() {
                return None;
            }
            let mut info = BITMAPINFO::default();
            info.bmiHeader = BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biBitCount: 32,
                biPlanes: 1,
                biCompression: BI_RGB,
                ..Default::default()
            };
            let mut bits = null_mut();
            let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            if bitmap.is_null() {
                DeleteDC(dc);
                return None;
            }
            let old = SelectObject(dc, bitmap);
            let frame = Self {
                dc,
                bitmap,
                old,
                canvas: Canvas::new(dc, scale),
                w,
                h,
            };
            frame.canvas.is_some().then_some(frame)
        }
    }
    pub fn matches(&self, w: i32, h: i32, scale: f32) -> bool {
        self.w == w && self.h == h && self.canvas().scale == scale
    }
    pub fn canvas(&self) -> &Canvas {
        self.canvas.as_ref().unwrap()
    }
    #[cfg(test)]
    pub(super) fn background_sample(&self) -> u32 {
        // This DC always belongs to our own in-memory DIB.
        unsafe { windows_sys::Win32::Graphics::Gdi::GetPixel(self.dc, 6, 6) }
    }
    pub fn show(&self, to: HDC) {
        unsafe {
            GdipFlush(self.canvas().g, FlushIntentionSync);
            BitBlt(to, 0, 0, self.w, self.h, self.dc, 0, 0, SRCCOPY);
        }
    }
}
impl Drop for Buffer {
    fn drop(&mut self) {
        drop(self.canvas.take());
        unsafe {
            SelectObject(self.dc, self.old);
            DeleteObject(self.bitmap);
            DeleteDC(self.dc);
        }
    }
}
