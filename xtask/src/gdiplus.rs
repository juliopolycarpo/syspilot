//! The part of GDI+ the icon and the captures are drawn with.

use std::marker::PhantomData;
use std::ptr;

use windows::Win32::Graphics::Gdi::HDC;
use windows::Win32::Graphics::GdiPlus::{
    FillModeAlternate, GdipAddPathArc, GdipBitmapGetPixel, GdipClosePathFigure,
    GdipCreateBitmapFromScan0, GdipCreateLineBrushFromRectWithAngle, GdipCreatePath,
    GdipCreatePen1, GdipCreateSolidFill, GdipDeleteBrush, GdipDeleteGraphics, GdipDeletePath,
    GdipDeletePen, GdipDisposeImage, GdipDrawArc, GdipDrawLine, GdipFillEllipse, GdipFillPath,
    GdipGetDC, GdipGetImageGraphicsContext, GdipGraphicsClear, GdipReleaseDC,
    GdipSaveImageToStream, GdipSetPenEndCap, GdipSetPenStartCap, GdipSetPixelOffsetMode,
    GdipSetSmoothingMode, GdiplusShutdown, GdiplusStartup, GdiplusStartupInput, GpBitmap, GpBrush,
    GpGraphics, GpLineGradient, GpPath, GpPen, GpSolidFill, LineCapRound,
    PixelOffsetModeHighQuality, RectF, SmoothingModeAntiAlias, Status, UnitWorld, WrapModeTile,
};
use windows::Win32::System::Com::{STREAM_SEEK_END, STREAM_SEEK_SET};
use windows::Win32::UI::Shell::SHCreateMemStream;
use windows::core::GUID;

/// `PixelFormat32bppARGB`, a macro in the header.
const FORMAT_32BPP_ARGB: i32 = 0x0026_200A;

/// The class of the PNG encoder GDI+ brings.
const PNG_ENCODER: GUID = GUID::from_u128(0x557cf406_1a04_11d3_9a73_0000f81ef32e);

/// A colour as `0xAARRGGBB`.
pub type Argb = u32;

fn check(what: &str, status: Status) -> Result<(), String> {
    if status.0 == 0 {
        Ok(())
    } else {
        Err(format!("(GDI+): expected {what} to succeed | received: status {}", status.0))
    }
}

/// GDI+ started for this process, shut down on drop.
pub struct GdiPlus(usize);

impl GdiPlus {
    /// Starts it.
    pub fn start() -> Result<Self, String> {
        let input = GdiplusStartupInput { GdiplusVersion: 1, ..Default::default() };
        let mut token = 0;
        // SAFETY: `token` and `input` are valid; no output is asked for,
        // which is allowed while the background thread isn't suppressed.
        let status = unsafe { GdiplusStartup(&mut token, &input, ptr::null_mut()) };
        check("the start", status)?;
        Ok(Self(token))
    }
}

impl Drop for GdiPlus {
    fn drop(&mut self) {
        // SAFETY: the token is from `GdiplusStartup`, and everything drawn
        // with borrows this value, so it is gone.
        unsafe { GdiplusShutdown(self.0) };
    }
}

/// A 32-bit picture with an alpha channel.
pub struct Bitmap<'a> {
    raw: *mut GpBitmap,
    session: PhantomData<&'a GdiPlus>,
}

impl<'a> Bitmap<'a> {
    /// A transparent picture.
    pub fn new(_session: &'a GdiPlus, width: i32, height: i32) -> Result<Self, String> {
        let mut raw = ptr::null_mut();
        // SAFETY: GDI+ is started; it allocates the pixels itself, so there
        // are none to pass; `raw` is a valid out-pointer.
        let status = unsafe {
            GdipCreateBitmapFromScan0(width, height, 0, FORMAT_32BPP_ARGB, None, &mut raw)
        };
        check("a new bitmap", status)?;
        Ok(Self { raw, session: PhantomData })
    }

    /// What draws on this picture.
    pub fn canvas(&self) -> Result<Canvas<'_>, String> {
        let mut raw = ptr::null_mut();
        // SAFETY: the bitmap is alive; `raw` is a valid out-pointer.
        let status = unsafe { GdipGetImageGraphicsContext(self.raw.cast(), &mut raw) };
        check("a graphics context", status)?;
        Ok(Canvas { raw, bitmap: PhantomData })
    }

    /// The colour of one pixel.
    pub fn pixel(&self, x: i32, y: i32) -> Result<Argb, String> {
        let mut colour = 0;
        // SAFETY: the bitmap is alive; a place outside it is an error GDI+
        // returns; `colour` is a valid out-pointer.
        check("a pixel", unsafe { GdipBitmapGetPixel(self.raw, x, y, &mut colour) })?;
        Ok(colour)
    }

    /// The picture as a PNG file's bytes.
    pub fn png(&self) -> Result<Vec<u8>, String> {
        let failed = |error: windows::core::Error| format!("(PNG): cannot read it back: {error}");
        // SAFETY: no initial data.
        let stream = unsafe { SHCreateMemStream(None) }
            .ok_or("(PNG): expected a memory stream | received: none")?;
        // SAFETY: the bitmap and the stream are alive, and the encoder takes
        // no parameters.
        let status =
            unsafe { GdipSaveImageToStream(self.raw.cast(), &stream, &PNG_ENCODER, ptr::null()) };
        check("the PNG encoder", status)?;
        let mut length = 0;
        // SAFETY: `length` is a valid out-pointer.
        unsafe { stream.Seek(0, STREAM_SEEK_END, Some(&mut length)) }.map_err(failed)?;
        // SAFETY: no position is asked for.
        unsafe { stream.Seek(0, STREAM_SEEK_SET, None) }.map_err(failed)?;
        let mut bytes = vec![0u8; length as usize];
        let mut read = 0;
        // SAFETY: `bytes` is writable for the length passed.
        unsafe { stream.Read(bytes.as_mut_ptr().cast(), bytes.len() as u32, Some(&mut read)) }
            .ok()
            .map_err(failed)?;
        bytes.truncate(read as usize);
        Ok(bytes)
    }
}

impl Drop for Bitmap<'_> {
    fn drop(&mut self) {
        // SAFETY: the bitmap is alive, and its canvases borrow it.
        unsafe { GdipDisposeImage(self.raw.cast()) };
    }
}

/// Draws on a [`Bitmap`].
pub struct Canvas<'a> {
    raw: *mut GpGraphics,
    bitmap: PhantomData<&'a ()>,
}

impl Canvas<'_> {
    /// Smooth edges, and pixels addressed at their centres.
    pub fn smooth(&self) -> Result<(), String> {
        // SAFETY: the graphics context is alive.
        check("smoothing", unsafe { GdipSetSmoothingMode(self.raw, SmoothingModeAntiAlias) })?;
        // SAFETY: as above.
        let status = unsafe { GdipSetPixelOffsetMode(self.raw, PixelOffsetModeHighQuality) };
        check("the pixel offset", status)
    }

    /// Fills everything with `colour`.
    pub fn clear(&self, colour: Argb) -> Result<(), String> {
        // SAFETY: the graphics context is alive.
        check("clearing", unsafe { GdipGraphicsClear(self.raw, colour) })
    }

    /// Fills `path` with `brush`.
    pub fn fill_path(&self, brush: &Brush, path: &Path) -> Result<(), String> {
        // SAFETY: the three objects are alive.
        check("a filled path", unsafe { GdipFillPath(self.raw, brush.0, path.0) })
    }

    /// Fills the ellipse inside `area`.
    pub fn fill_ellipse(&self, brush: &Brush, area: RectF) -> Result<(), String> {
        // SAFETY: the two objects are alive.
        let status =
            unsafe { GdipFillEllipse(self.raw, brush.0, area.X, area.Y, area.Width, area.Height) };
        check("a filled ellipse", status)
    }

    /// Draws a part of the ellipse inside `area`, in degrees clockwise from
    /// the right.
    pub fn draw_arc(&self, pen: &Pen, area: RectF, start: f32, sweep: f32) -> Result<(), String> {
        // SAFETY: the two objects are alive.
        let status = unsafe {
            GdipDrawArc(self.raw, pen.0, area.X, area.Y, area.Width, area.Height, start, sweep)
        };
        check("an arc", status)
    }

    /// Draws a line.
    pub fn draw_line(&self, pen: &Pen, from: (f32, f32), to: (f32, f32)) -> Result<(), String> {
        // SAFETY: the two objects are alive.
        check("a line", unsafe { GdipDrawLine(self.raw, pen.0, from.0, from.1, to.0, to.1) })
    }

    /// Hands `draw` a GDI device context that draws on the picture.
    pub fn with_device_context<T>(&self, draw: impl FnOnce(HDC) -> T) -> Result<T, String> {
        let mut context = HDC::default();
        // SAFETY: the graphics context is alive; `context` is a valid
        // out-pointer.
        check("a device context", unsafe { GdipGetDC(self.raw, &mut context) })?;
        let result = draw(context);
        // SAFETY: `context` came from this graphics context.
        check("its release", unsafe { GdipReleaseDC(self.raw, context) })?;
        Ok(result)
    }
}

impl Drop for Canvas<'_> {
    fn drop(&mut self) {
        // SAFETY: the graphics context is alive and not used again.
        unsafe { GdipDeleteGraphics(self.raw) };
    }
}

/// What an area is filled with.
pub struct Brush(*mut GpBrush);

impl Brush {
    /// One colour.
    pub fn solid(_session: &GdiPlus, colour: Argb) -> Result<Self, String> {
        let mut raw: *mut GpSolidFill = ptr::null_mut();
        // SAFETY: GDI+ is started; `raw` is a valid out-pointer.
        check("a solid brush", unsafe { GdipCreateSolidFill(colour, &mut raw) })?;
        Ok(Self(raw.cast()))
    }

    /// From `top` to `bottom` over `area`.
    pub fn downwards(
        _session: &GdiPlus,
        area: RectF,
        top: Argb,
        bottom: Argb,
    ) -> Result<Self, String> {
        let mut raw: *mut GpLineGradient = ptr::null_mut();
        // SAFETY: GDI+ is started; `area` is read during the call; `raw` is
        // a valid out-pointer.
        let status = unsafe {
            GdipCreateLineBrushFromRectWithAngle(
                &area,
                top,
                bottom,
                90.0,
                false,
                WrapModeTile,
                &mut raw,
            )
        };
        check("a gradient brush", status)?;
        Ok(Self(raw.cast()))
    }
}

impl Drop for Brush {
    fn drop(&mut self) {
        // SAFETY: the brush is alive and not used again.
        unsafe { GdipDeleteBrush(self.0) };
    }
}

/// What a line is drawn with.
pub struct Pen(*mut GpPen);

impl Pen {
    /// A pen with round ends.
    pub fn round(_session: &GdiPlus, colour: Argb, width: f32) -> Result<Self, String> {
        let mut raw = ptr::null_mut();
        // SAFETY: GDI+ is started; `raw` is a valid out-pointer.
        check("a pen", unsafe { GdipCreatePen1(colour, width, UnitWorld, &mut raw) })?;
        let pen = Self(raw);
        // SAFETY: the pen is alive.
        check("the pen's start", unsafe { GdipSetPenStartCap(pen.0, LineCapRound) })?;
        // SAFETY: the pen is alive.
        check("the pen's end", unsafe { GdipSetPenEndCap(pen.0, LineCapRound) })?;
        Ok(pen)
    }
}

impl Drop for Pen {
    fn drop(&mut self) {
        // SAFETY: the pen is alive and not used again.
        unsafe { GdipDeletePen(self.0) };
    }
}

/// An outline.
pub struct Path(*mut GpPath);

impl Path {
    /// A square of side `size` whose corners have the radius `radius`, all
    /// but the bottom right one on whole pixels.
    ///
    /// The committed icon was first drawn by a PowerShell script, which picked
    /// GDI+'s integer calls for three of the corners. Drawing it the same way
    /// keeps the icon as it is.
    pub fn rounded_square(_session: &GdiPlus, size: f32, radius: f32) -> Result<Self, String> {
        let mut raw = ptr::null_mut();
        // SAFETY: GDI+ is started; `raw` is a valid out-pointer.
        check("a path", unsafe { GdipCreatePath(FillModeAlternate, &mut raw) })?;
        let path = Self(raw);
        let diameter = 2.0 * radius;
        let far = size - diameter;
        let whole = f32::round_ties_even;
        for (x, y, side, start) in [
            (0.0, 0.0, whole(diameter), 180.0),
            (whole(far), 0.0, whole(diameter), 270.0),
            (far, far, diameter, 0.0),
            (0.0, whole(far), whole(diameter), 90.0),
        ] {
            // SAFETY: the path is alive.
            let status = unsafe { GdipAddPathArc(path.0, x, y, side, side, start, 90.0) };
            check("a corner", status)?;
        }
        // SAFETY: the path is alive.
        check("the outline's end", unsafe { GdipClosePathFigure(path.0) })?;
        Ok(path)
    }
}

impl Drop for Path {
    fn drop(&mut self) {
        // SAFETY: the path is alive and not used again.
        unsafe { GdipDeletePath(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RED: Argb = 0xFFFF_0000;

    #[test]
    fn what_is_drawn_is_in_the_pixels_and_the_png() {
        let session = GdiPlus::start().unwrap();
        let bitmap = Bitmap::new(&session, 8, 4).unwrap();
        assert_eq!(bitmap.pixel(0, 0), Ok(0), "a new bitmap is transparent");
        bitmap.canvas().unwrap().clear(RED).unwrap();
        assert_eq!(bitmap.pixel(7, 3), Ok(RED));
        let png = bitmap.png().unwrap();
        assert_eq!(png[..8], *b"\x89PNG\r\n\x1a\n");
        assert_eq!(png[png.len() - 8..png.len() - 4], *b"IEND");
    }

    #[test]
    fn shapes_cover_their_area_and_no_more() {
        let session = GdiPlus::start().unwrap();
        let bitmap = Bitmap::new(&session, 32, 32).unwrap();
        let canvas = bitmap.canvas().unwrap();
        canvas.smooth().unwrap();
        let brush = Brush::solid(&session, RED).unwrap();
        canvas.fill_path(&brush, &Path::rounded_square(&session, 32.0, 12.0).unwrap()).unwrap();
        assert_eq!(bitmap.pixel(16, 16), Ok(RED));
        assert_eq!(bitmap.pixel(0, 0), Ok(0), "the corner is round");
    }

    #[test]
    fn a_failure_names_the_call_and_the_status() {
        let session = GdiPlus::start().unwrap();
        let bitmap = Bitmap::new(&session, 1, 1).unwrap();
        assert_eq!(
            bitmap.pixel(5, 5).unwrap_err(),
            "(GDI+): expected a pixel to succeed | received: status 2"
        );
    }
}
