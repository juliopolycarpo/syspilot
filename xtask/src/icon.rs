//! Draws the SysPilot icon and writes it as a multi-size .ico file.
//!
//! The icon is a gauge: a dial with a needle, on a rounded blue tile. It is
//! drawn as vectors at each size (no scaling of a bitmap). Run the task again
//! after changing the drawing; the result is committed.

use std::f64::consts::PI;
use std::fs;
use std::path::Path;

use windows::Win32::Graphics::GdiPlus::RectF;

use crate::gdiplus::{self, Argb, Bitmap, Brush, GdiPlus, Pen};

/// The sides of the pictures in the file.
const SIZES: [u16; 8] = [16, 20, 24, 32, 40, 48, 64, 256];

const TILE_TOP: Argb = 0xFF00_78D4;
const TILE_BOTTOM: Argb = 0xFF00_4596;
const WHITE: Argb = 0xFFFF_FFFF;

/// Draws the icon with the side `size`.
fn draw(session: &GdiPlus, size: u16) -> Result<Bitmap<'_>, String> {
    let side = f64::from(size);
    let square = |x: f64, y: f64, side: f64| RectF {
        X: x as f32,
        Y: y as f32,
        Width: side as f32,
        Height: side as f32,
    };
    // The dial and the needle are on whole pixels, which keeps them sharp at
    // the small sizes; a half goes to the even neighbour.
    let whole = f64::round_ties_even;
    let bitmap = Bitmap::new(session, i32::from(size), i32::from(size))?;
    let canvas = bitmap.canvas()?;
    canvas.smooth()?;
    canvas.clear(0)?;

    let tile = gdiplus::Path::rounded_square(session, side as f32, (side * 0.22) as f32)?;
    let fill = Brush::downwards(session, square(0.0, 0.0, side), TILE_TOP, TILE_BOTTOM)?;
    canvas.fill_path(&fill, &tile)?;

    // The dial: three quarters of a circle, open at the bottom.
    let pen = Pen::round(session, WHITE, (side * 0.085).max(1.6) as f32)?;
    let inset = side * 0.2;
    let extent = side - 2.0 * inset;
    canvas.draw_arc(
        &pen,
        square(whole(inset), whole(inset + side * 0.04), whole(extent)),
        135.0,
        270.0,
    )?;

    // The needle, pointing up and to the right, and its hub.
    let centre = side / 2.0;
    let hub_y = centre + side * 0.04;
    let angle = -50.0 * PI / 180.0;
    let length = extent * 0.36;
    canvas.draw_line(
        &pen,
        (whole(centre) as f32, whole(hub_y) as f32),
        (whole(centre + length * angle.cos()) as f32, whole(hub_y + length * angle.sin()) as f32),
    )?;
    let hub = (side * 0.075).max(1.5);
    let white = Brush::solid(session, WHITE)?;
    canvas.fill_ellipse(&white, square(centre - hub, hub_y - hub, 2.0 * hub))?;
    drop(canvas);
    Ok(bitmap)
}

/// The picture `bitmap` as an .ico file stores it: a PNG from 256 pixels on.
/// Smaller sizes are stored the classic way, which every reader of .ico files
/// understands: a `BITMAPINFOHEADER` whose height counts the colour rows and
/// the mask rows, bottom-up BGRA pixels, then a one-bit mask (all zero: the
/// alpha channel decides).
fn encode(bitmap: &Bitmap, size: u16) -> Result<Vec<u8>, String> {
    if size >= 256 {
        return bitmap.png();
    }
    let mut bytes = Vec::new();
    bytes.extend(40u32.to_le_bytes());
    bytes.extend(u32::from(size).to_le_bytes());
    bytes.extend((2 * u32::from(size)).to_le_bytes());
    bytes.extend(1u16.to_le_bytes());
    bytes.extend(32u16.to_le_bytes());
    // Uncompressed, and nothing said about sizes and palettes.
    bytes.extend([0; 6 * 4]);
    for y in (0..i32::from(size)).rev() {
        for x in 0..i32::from(size) {
            bytes.extend(bitmap.pixel(x, y)?.to_le_bytes());
        }
    }
    let mask_row = usize::from(size).div_ceil(32) * 4;
    bytes.resize(bytes.len() + mask_row * usize::from(size), 0);
    Ok(bytes)
}

/// The whole .ico file.
fn icon_file() -> Result<Vec<u8>, String> {
    let session = GdiPlus::start()?;
    let images: Vec<Vec<u8>> = SIZES
        .iter()
        .map(|size| encode(&draw(&session, *size)?, *size))
        .collect::<Result<_, String>>()?;
    // ICONDIR, then one ICONDIRENTRY per image, then the images.
    let mut file = Vec::new();
    file.extend(0u16.to_le_bytes());
    file.extend(1u16.to_le_bytes());
    file.extend((SIZES.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * SIZES.len();
    for (size, image) in SIZES.iter().zip(&images) {
        // A width or height byte of 0 means 256.
        let side = (size % 256) as u8;
        file.extend([side, side, 0, 0]);
        file.extend(1u16.to_le_bytes());
        file.extend(32u16.to_le_bytes());
        file.extend((image.len() as u32).to_le_bytes());
        file.extend((offset as u32).to_le_bytes());
        offset += image.len();
    }
    file.extend(images.concat());
    Ok(file)
}

/// Draws the icon into the file `path`.
pub fn make_icon(path: &Path) -> Result<(), String> {
    // Drawn before the file is touched: a failure leaves the old one.
    let icon = icon_file()?;
    path.parent()
        .map_or(Ok(()), fs::create_dir_all)
        .and_then(|()| fs::write(path, &icon))
        .map_err(|error| format!("(make-icon): cannot write {}: {error}", path.display()))?;
    println!("{} ({} bytes, {} sizes)", path.display(), icon.len(), SIZES.len());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repository_root;
    use crate::scratch::ScratchDir;

    /// The directory entries of an .ico file: side, length and offset.
    fn entries(file: &[u8]) -> Vec<(u8, usize, usize)> {
        let number = |at: usize| u32::from_le_bytes(file[at..at + 4].try_into().unwrap()) as usize;
        let count = usize::from(u16::from_le_bytes([file[4], file[5]]));
        (0..count)
            .map(|index| 6 + 16 * index)
            .map(|at| (file[at], number(at + 8), number(at + 12)))
            .collect()
    }

    #[test]
    fn the_file_has_every_size_back_to_back() {
        let scratch = ScratchDir::create("icon-test").unwrap();
        let path = scratch.path().join("icons [1]").join("new.ico");
        make_icon(&path).unwrap();
        let file = fs::read(&path).unwrap();
        assert_eq!(file[..6], [0, 0, 1, 0, 8, 0]);
        let entries = entries(&file);
        let sides: Vec<u8> = entries.iter().map(|entry| entry.0).collect();
        assert_eq!(sides, [16, 20, 24, 32, 40, 48, 64, 0]);
        let mut next = 6 + 16 * 8;
        for (side, length, offset) in entries {
            assert_eq!(offset, next, "offset of the size {side}");
            next += length;
        }
        assert_eq!(next, file.len());
    }

    /// The committed icon is what the task draws. Another Windows build may
    /// smooth an edge a little differently or compress the PNG otherwise, so
    /// the uncompressed pictures are compared, with some room.
    #[test]
    fn the_committed_icon_is_this_drawing() {
        let committed = fs::read(repository_root().join("crates/ui/assets/syspilot.ico")).unwrap();
        let drawn = icon_file().unwrap();
        for index in 0..7 {
            let (side, length, offset) = entries(&committed)[index];
            assert_eq!(entries(&drawn)[index], (side, length, offset));
            let picture = offset..offset + length;
            let furthest = committed[picture.clone()]
                .iter()
                .zip(&drawn[picture])
                .map(|(old, new)| old.abs_diff(*new))
                .max();
            assert!(
                furthest <= Some(16),
                "(icon of {side} pixels): expected every channel within 16 of the committed one | received: {furthest:?} away"
            );
        }
    }
}
