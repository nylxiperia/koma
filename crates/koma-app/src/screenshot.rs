//! Capture the last presented smoke frame on the window thread.
use anyhow::{Result, anyhow, ensure};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::{
    Foundation::{HWND, RECT},
    Graphics::Gdi::{
        BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
        DeleteDC, DeleteObject, GdiFlush, SelectObject,
    },
    Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow},
    UI::WindowsAndMessaging::{GetWindowRect, PW_RENDERFULLCONTENT},
};

#[allow(unsafe_code)]
pub fn save(window: &gpui::Window, path: &std::path::Path) -> Result<()> {
    let handle = HasWindowHandle::window_handle(window).map_err(|e| anyhow!("{e}"))?;
    let RawWindowHandle::Win32(raw) = handle.as_raw() else {
        anyhow::bail!("Expected a Win32 window");
    };
    let hwnd = HWND(raw.hwnd.get() as *mut _);
    let mut rect = RECT::default();
    // SAFETY: The borrowed window owns this HWND and rect is writable for the call.
    unsafe { GetWindowRect(hwnd, &raw mut rect)? };
    let (width, height) = (rect.right - rect.left, rect.bottom - rect.top);
    ensure!(width > 0 && height > 0, "Empty window");
    let len = usize::try_from(i64::from(width) * i64::from(height) * 4)?;
    ensure!(isize::try_from(len).is_ok(), "Window too large");
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: u32::try_from(size_of::<BITMAPINFOHEADER>())?,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits = std::ptr::null_mut();
    // SAFETY: A successful top-down 32-bit DIB owns exactly width*height*4
    // contiguous bytes. Initialize it before printing, flush GDI before reading,
    // and restore the old selection before releasing either GDI object.
    let mut pixels = unsafe {
        let bitmap = CreateDIBSection(
            None,
            &raw const info,
            DIB_RGB_COLORS,
            &raw mut bits,
            None,
            0,
        )?;
        let dc = CreateCompatibleDC(None);
        let mut result = None;
        if !dc.is_invalid() {
            let old = SelectObject(dc, bitmap.into());
            if !old.is_invalid() {
                if !bits.is_null() {
                    let data = bits.cast::<u8>();
                    data.write_bytes(0, len);
                    if PrintWindow(hwnd, dc, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT)).as_bool()
                        && GdiFlush().as_bool()
                    {
                        result = Some(std::slice::from_raw_parts(data, len).to_vec());
                    }
                }
                SelectObject(dc, old);
            }
            let _ = DeleteDC(dc);
        }
        let _ = DeleteObject(bitmap.into());
        result.ok_or_else(|| anyhow!("PrintWindow capture failed"))?
    };
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
        pixel[3] = 255;
    }
    ensure!(
        has_content(&pixels, usize::try_from(width)?),
        "Blank screenshot at {}",
        path.display()
    );
    image::save_buffer(
        path,
        &pixels,
        width.try_into()?,
        height.try_into()?,
        image::ColorType::Rgba8,
    )?;
    Ok(())
}

// Exclude the non-client border, which can be visible even on a black frame.
fn has_content(pixels: &[u8], width: usize) -> bool {
    const MARGIN: usize = 24;
    let (pixels, _) = pixels.as_chunks::<4>();
    if width <= MARGIN * 2 {
        return false;
    }
    let rows = pixels.chunks_exact(width);
    let height = rows.len();
    rows.skip(MARGIN)
        .take(height.saturating_sub(MARGIN * 2))
        .any(|row| {
            row[MARGIN..width - MARGIN]
                .iter()
                .any(|pixel| pixel != &row[MARGIN])
        })
}

#[cfg(test)]
mod tests {
    #[test]
    fn window_border_alone_is_not_a_rendered_frame() {
        let mut frame = vec![0; 100 * 100 * 4];
        frame[..100 * 4].fill(255);
        assert!(!super::has_content(&frame, 100));
        frame[(100 * 50 + 50) * 4] = 255;
        assert!(super::has_content(&frame, 100));
    }
}
