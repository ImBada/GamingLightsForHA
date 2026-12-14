//! Tray icons drawn at runtime: a disc in the color currently sent to the light, or a ring
//! when idle.

use std::mem::size_of;

use windows::core::BOOL;
use windows::Win32::Graphics::Gdi::{
    CreateBitmap, CreateDIBSection, DeleteObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
};
use windows::Win32::UI::WindowsAndMessaging::{CreateIconIndirect, HICON, ICONINFO};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IconStyle {
    /// Syncing: filled with the current light color.
    Active([u8; 3]),
    /// Enabled, waiting for a game.
    Waiting,
    /// Paused because the light was switched off elsewhere.
    Paused,
    /// Sync switched off by the user.
    Disabled,
    /// Not connected / misconfigured.
    Problem,
}

/// Straight-alpha ARGB pixels, row-major, `size × size`.
fn draw(style: IconStyle, size: usize) -> Vec<u32> {
    let mut px = vec![0u32; size * size];
    let s = size as f32;
    let center = s / 2.0;
    let radius = s / 2.0 - s / 16.0;
    let ring = (s / 7.0).max(1.6);
    let cover = |edge: f32| edge.clamp(0.0, 1.0);

    for y in 0..size {
        for x in 0..size {
            let d = ((x as f32 + 0.5 - center).powi(2) + (y as f32 + 0.5 - center).powi(2)).sqrt();
            let outer = cover(radius - d + 0.5);
            if outer <= 0.0 {
                continue;
            }
            let ring_mask = outer * cover(d - (radius - ring) + 0.5);
            let dot = cover(s / 6.0 - d + 0.5);
            let (rgb, alpha) = match style {
                IconStyle::Active(c) => {
                    // Thin darker rim keeps light colors visible on a light taskbar.
                    let rim = outer * cover(d - (radius - 1.0) + 0.5);
                    let shade = |v: u8| (v as f32 * (1.0 - 0.45 * rim)) as u8;
                    ([shade(c[0]), shade(c[1]), shade(c[2])], outer)
                }
                IconStyle::Waiting => ([170, 170, 170], ring_mask),
                IconStyle::Disabled => ([128, 128, 128], ring_mask * 0.55),
                IconStyle::Paused => ([170, 170, 170], ring_mask.max(dot)),
                IconStyle::Problem => ([235, 120, 40], ring_mask.max(dot)),
            };
            let a = (alpha * 255.0).round() as u32;
            px[y * size + x] = (a << 24) | ((rgb[0] as u32) << 16) | ((rgb[1] as u32) << 8) | rgb[2] as u32;
        }
    }
    px
}

pub fn create(style: IconStyle, size: i32) -> Option<HICON> {
    let size = size.clamp(16, 256);
    let pixels = draw(style, size as usize);
    unsafe {
        let header = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: size,
            biHeight: -size, // top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        };
        let info = BITMAPINFO { bmiHeader: header, ..Default::default() };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let color = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
        std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits.cast::<u32>(), pixels.len());
        let mask_bits = vec![0u8; (size as usize).div_ceil(16) * 2 * size as usize];
        let mask = CreateBitmap(size, size, 1, 1, Some(mask_bits.as_ptr().cast()));
        let icon = CreateIconIndirect(&ICONINFO {
            fIcon: BOOL::from(true),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask,
            hbmColor: color,
        });
        let _ = DeleteObject(color.into());
        let _ = DeleteObject(mask.into());
        icon.ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_icon_is_filled_and_transparent_outside() {
        let px = draw(IconStyle::Active([255, 0, 0]), 32);
        assert_eq!(px[0] >> 24, 0, "corner is transparent");
        let center = px[16 * 32 + 16];
        assert_eq!(center >> 24, 255);
        assert_eq!((center >> 16) & 0xff, 255);
        let ring = draw(IconStyle::Waiting, 32);
        assert_eq!(ring[16 * 32 + 16] >> 24, 0, "waiting icon is hollow");
    }
}
