//! Shared Win32 GDI helpers: screen device context, top-down 32-bit DIBs and BGRA→RGBA
//! conversion. Used by native window screenshots and application icon extraction.

use std::ffi::c_void;
use std::ptr;

pub type Hdc = isize;
pub type Hgdiobj = isize;
pub type Hbitmap = isize;

pub const DIB_RGB_COLORS: u32 = 0;
pub const BI_RGB: u32 = 0;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct RgbQuad {
    pub blue: u8,
    pub green: u8,
    pub red: u8,
    pub reserved: u8,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct BitmapInfoHeader {
    pub size: u32,
    pub width: i32,
    pub height: i32,
    pub planes: u16,
    pub bit_count: u16,
    pub compression: u32,
    pub size_image: u32,
    pub x_pels_per_meter: i32,
    pub y_pels_per_meter: i32,
    pub clr_used: u32,
    pub clr_important: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct BitmapInfo {
    pub header: BitmapInfoHeader,
    pub colors: [RgbQuad; 1],
}

/// Builds a top-down (negative height) 32bpp BI_RGB bitmap description.
pub fn top_down_rgba_info(width: u32, height: u32) -> BitmapInfo {
    BitmapInfo {
        header: BitmapInfoHeader {
            size: std::mem::size_of::<BitmapInfoHeader>() as u32,
            width: width as i32,
            height: -(height as i32),
            planes: 1,
            bit_count: 32,
            compression: BI_RGB,
            size_image: 0,
            x_pels_per_meter: 0,
            y_pels_per_meter: 0,
            clr_used: 0,
            clr_important: 0,
        },
        colors: [RgbQuad {
            blue: 0,
            green: 0,
            red: 0,
            reserved: 0,
        }],
    }
}

#[link(name = "user32")]
extern "system" {
    fn GetDC(hwnd: isize) -> Hdc;
    fn ReleaseDC(hwnd: isize, hdc: Hdc) -> i32;
}

#[link(name = "gdi32")]
extern "system" {
    fn CreateCompatibleDC(hdc: Hdc) -> Hdc;
    fn CreateDIBSection(
        hdc: Hdc,
        bitmap_info: *const BitmapInfo,
        usage: u32,
        bits: *mut *mut c_void,
        section: isize,
        offset: u32,
    ) -> Hbitmap;
    fn SelectObject(hdc: Hdc, object: Hgdiobj) -> Hgdiobj;
    fn DeleteObject(object: Hgdiobj) -> i32;
    fn DeleteDC(hdc: Hdc) -> i32;
}

/// Owns a screen device context for the lifetime of the capture.
pub struct ScreenDc(Hdc);

impl ScreenDc {
    pub fn new() -> Result<Self, String> {
        // SAFETY: GetDC(NULL) only reads the desktop device context.
        let dc = unsafe { GetDC(0) };
        if dc == 0 {
            Err("failed to acquire the screen device context".to_owned())
        } else {
            Ok(Self(dc))
        }
    }

    pub fn handle(&self) -> Hdc {
        self.0
    }
}

impl Drop for ScreenDc {
    fn drop(&mut self) {
        // SAFETY: the handle came from GetDC above and is released exactly once.
        unsafe {
            ReleaseDC(0, self.0);
        }
    }
}

/// Owns a memory DC with a selected top-down 32bpp RGBA bitmap.
pub struct RgbaDib {
    dc: Hdc,
    bits: *mut c_void,
    bitmap: Hbitmap,
    previous: Hgdiobj,
    width: u32,
    height: u32,
}

impl RgbaDib {
    pub fn new(screen: Hdc, width: u32, height: u32) -> Result<Self, String> {
        let info = top_down_rgba_info(width, height);
        // SAFETY: CreateCompatibleDC does not take ownership of the screen DC.
        let dc = unsafe { CreateCompatibleDC(screen) };
        if dc == 0 {
            return Err("failed to create a memory device context".to_owned());
        }
        let mut bits: *mut c_void = ptr::null_mut();
        // SAFETY: `info` is a valid BITMAPINFO for a 32bpp DIB and `bits` receives the
        // pixel buffer owned by the new bitmap.
        let bitmap = unsafe { CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, 0, 0) };
        if bitmap == 0 || bits.is_null() {
            // SAFETY: releasing the memory DC created above.
            unsafe {
                DeleteDC(dc);
            }
            return Err("failed to create a 32-bit capture bitmap".to_owned());
        }
        // SAFETY: both handles are valid GDI objects.
        let previous = unsafe { SelectObject(dc, bitmap) };
        Ok(Self {
            dc,
            bits,
            bitmap,
            previous,
            width,
            height,
        })
    }

    pub fn dc(&self) -> Hdc {
        self.dc
    }

    /// Copies the DIB pixels into a straight RGBA buffer (the DIB stores BGRA), swapping the
    /// color channels but preserving the alpha channel written by the producing API.
    pub fn to_rgba(&self) -> Vec<u8> {
        let len = self.width as usize * self.height as usize * 4;
        let mut rgba = vec![0_u8; len];
        // SAFETY: the DIB owns at least width*height*4 bytes and is alive for this copy.
        unsafe {
            ptr::copy_nonoverlapping(self.bits.cast::<u8>(), rgba.as_mut_ptr(), len);
        }
        for pixel in rgba.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
        rgba
    }
}

impl Drop for RgbaDib {
    fn drop(&mut self) {
        // SAFETY: restores the previous GDI object and releases every handle exactly once.
        unsafe {
            if self.previous != 0 {
                SelectObject(self.dc, self.previous);
            }
            DeleteObject(self.bitmap);
            DeleteDC(self.dc);
        }
    }
}

/// Forces every pixel opaque; used for window screenshots where the DIB alpha is meaningless.
pub fn force_opaque(mut rgba: Vec<u8>) -> Vec<u8> {
    for pixel in rgba.as_chunks_mut::<4>().0 {
        pixel[3] = 255;
    }
    rgba
}

/// Fills in alpha=255 for icon bitmaps that carry no alpha channel (mask-only icons).
pub fn ensure_icon_alpha(mut rgba: Vec<u8>) -> Vec<u8> {
    if rgba.as_chunks::<4>().0.iter().all(|pixel| pixel[3] == 0) {
        for pixel in rgba.as_chunks_mut::<4>().0 {
            if pixel[0] != 0 || pixel[1] != 0 || pixel[2] != 0 {
                pixel[3] = 255;
            }
        }
    }
    rgba
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitmap_info_describes_a_top_down_rgba_dib() {
        let info = top_down_rgba_info(800, 600);
        assert_eq!(
            info.header.size,
            std::mem::size_of::<BitmapInfoHeader>() as u32
        );
        assert_eq!(info.header.width, 800);
        assert_eq!(info.header.height, -600);
        assert_eq!(info.header.planes, 1);
        assert_eq!(info.header.bit_count, 32);
        assert_eq!(info.header.compression, BI_RGB);
    }

    #[test]
    fn alpha_helpers_preserve_transparent_icons_and_opaque_screenshots() {
        let screen = force_opaque(vec![1, 2, 3, 0, 4, 5, 6, 7]);
        assert_eq!(screen, vec![1, 2, 3, 255, 4, 5, 6, 255]);

        let mask_icon = ensure_icon_alpha(vec![10, 20, 30, 0, 0, 0, 0, 0]);
        assert_eq!(mask_icon, vec![10, 20, 30, 255, 0, 0, 0, 0]);

        let alpha_icon = ensure_icon_alpha(vec![10, 20, 30, 128]);
        assert_eq!(alpha_icon, vec![10, 20, 30, 128]);
    }
}
