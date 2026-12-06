// The Windows clipboard, as Unicode text.
use windows::Win32::Foundation::*;
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::Memory::*;
use windows::Win32::System::Ole::CF_UNICODETEXT;

// Another program can hold the clipboard open for a moment; retry briefly.
fn open(hwnd: HWND) -> bool {
    for _ in 0..10 {
        if unsafe { OpenClipboard(Some(hwnd)) }.is_ok() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    false
}

// Bench builds: with SVNOCLIPBOARD (test scripts) the clipboard is left
// alone. Copies are appended to the file SVCLIPLOG names, a paste gets
// SVCLIPTEXT, and there are no files or images.
#[cfg(feature = "bench")]
fn fake() -> bool {
    std::env::var_os("SVNOCLIPBOARD").is_some()
}
#[cfg(not(feature = "bench"))]
fn fake() -> bool {
    false
}

pub fn set_text(hwnd: HWND, text: &str) {
    if fake() {
        if let Some(path) = std::env::var_os("SVCLIPLOG") {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
                let _ = writeln!(f, "{text:?}");
            }
        }
        return;
    }
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    if !open(hwnd) {
        return;
    }
    unsafe {
        let _ = EmptyClipboard();
        if let Ok(mem) = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2) {
            let p = GlobalLock(mem) as *mut u16;
            if !p.is_null() {
                std::ptr::copy_nonoverlapping(wide.as_ptr(), p, wide.len());
                let _ = GlobalUnlock(mem);
                // On success the clipboard owns the memory.
                if SetClipboardData(CF_UNICODETEXT.0 as u32, Some(HANDLE(mem.0))).is_err() {
                    let _ = GlobalFree(Some(mem));
                }
            }
        }
        let _ = CloseClipboard();
    }
}

pub fn get_text(hwnd: HWND) -> Option<String> {
    if fake() {
        return std::env::var("SVCLIPTEXT").ok();
    }
    if !open(hwnd) {
        return None;
    }
    let text = unsafe {
        GetClipboardData(CF_UNICODETEXT.0 as u32).ok().and_then(|h| {
            let p = GlobalLock(HGLOBAL(h.0)) as *const u16;
            if p.is_null() {
                return None;
            }
            let mut len = 0;
            while *p.add(len) != 0 {
                len += 1;
            }
            let s = String::from_utf16_lossy(std::slice::from_raw_parts(p, len));
            let _ = GlobalUnlock(HGLOBAL(h.0));
            Some(s)
        })
    };
    unsafe {
        let _ = CloseClipboard();
    }
    text
}

/// Files copied in Explorer (CF_HDROP).
pub fn get_files(hwnd: HWND) -> Vec<std::path::PathBuf> {
    use windows::Win32::System::Ole::CF_HDROP;
    use windows::Win32::UI::Shell::HDROP;
    if fake() || !unsafe { IsClipboardFormatAvailable(CF_HDROP.0 as u32) }.is_ok() || !open(hwnd) {
        return Vec::new();
    }
    let mut files = Vec::new();
    unsafe {
        if let Ok(h) = GetClipboardData(CF_HDROP.0 as u32) {
            files = dropped_files(HDROP(h.0));
        }
        let _ = CloseClipboard();
    }
    files
}

/// The paths in a drop handle (clipboard CF_HDROP or WM_DROPFILES).
pub fn dropped_files(drop: windows::Win32::UI::Shell::HDROP) -> Vec<std::path::PathBuf> {
    use windows::Win32::UI::Shell::DragQueryFileW;
    let mut out = Vec::new();
    unsafe {
        let n = DragQueryFileW(drop, u32::MAX, None);
        for i in 0..n {
            let len = DragQueryFileW(drop, i, None) as usize;
            let mut buf = vec![0u16; len + 1];
            DragQueryFileW(drop, i, Some(&mut buf));
            out.push(std::path::PathBuf::from(String::from_utf16_lossy(&buf[..len])));
        }
    }
    out
}

/// A copied image (a screenshot) as PNG bytes: the PNG format if the
/// copying app provided one, else the bitmap (CF_DIB) encoded as PNG.
pub fn get_image_png(hwnd: HWND) -> Option<Vec<u8>> {
    use windows::Win32::System::Ole::CF_DIB;
    if fake() {
        return None;
    }
    let png_format = unsafe { RegisterClipboardFormatW(windows::core::w!("PNG")) };
    let has_png = png_format != 0 && unsafe { IsClipboardFormatAvailable(png_format) }.is_ok();
    let has_dib = unsafe { IsClipboardFormatAvailable(CF_DIB.0 as u32) }.is_ok();
    if !(has_png || has_dib) || !open(hwnd) {
        return None;
    }
    let read = |format: u32| -> Option<Vec<u8>> {
        unsafe {
            let h = GetClipboardData(format).ok()?;
            let g = HGLOBAL(h.0);
            let p = GlobalLock(g) as *const u8;
            if p.is_null() {
                return None;
            }
            let bytes = std::slice::from_raw_parts(p, GlobalSize(g)).to_vec();
            let _ = GlobalUnlock(g);
            Some(bytes)
        }
    };
    let result = if has_png { read(png_format) } else { read(CF_DIB.0 as u32).and_then(|dib| dib_to_png(&dib)) };
    unsafe {
        let _ = CloseClipboard();
    }
    result
}

// A packed DIB (BITMAPINFOHEADER + optional masks + pixels), 24 or 32 bpp.
fn dib_to_png(dib: &[u8]) -> Option<Vec<u8>> {
    let rd32 = |o: usize| dib.get(o..o + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    let header = rd32(0)? as usize;
    let w = rd32(4)? as i32;
    let h = rd32(8)? as i32;
    let bpp = u16::from_le_bytes([*dib.get(14)?, *dib.get(15)?]) as usize;
    let compression = rd32(16)?;
    if w <= 0 || h == 0 || !(bpp == 24 || bpp == 32) || !(compression == 0 || compression == 3) {
        return None;
    }
    let masks = if compression == 3 && header == 40 { 12 } else { 0 };
    let pixels = &dib[header + masks..];
    let (w, top_down, h) = (w as usize, h < 0, h.unsigned_abs() as usize);
    let stride = (w * bpp / 8 + 3) & !3;
    let mut rgba = Vec::with_capacity(w * h * 4);
    let mut any_alpha = false;
    for y in 0..h {
        let src_y = if top_down { y } else { h - 1 - y };
        let row = pixels.get(src_y * stride..src_y * stride + w * bpp / 8)?;
        for px in row.chunks(bpp / 8) {
            let a = if bpp == 32 { px[3] } else { 255 };
            any_alpha |= a != 0;
            rgba.extend_from_slice(&[px[2], px[1], px[0], a]);
        }
    }
    if !any_alpha {
        // 32-bit bitmaps often leave alpha at 0, meaning opaque.
        rgba.chunks_mut(4).for_each(|p| p[3] = 255);
    }
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, w as u32, h as u32);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.write_header().ok()?.write_image_data(&rgba).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::dib_to_png;

    // A 2x2 bottom-up 32 bpp DIB with alpha left at 0 (opaque): rows come
    // out top first, BGR becomes RGB, alpha 255.
    #[test]
    fn dib_to_png_round_trip() {
        let mut dib = vec![0u8; 40];
        dib[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib[4..8].copy_from_slice(&2i32.to_le_bytes());
        dib[8..12].copy_from_slice(&2i32.to_le_bytes());
        dib[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib[14..16].copy_from_slice(&32u16.to_le_bytes());
        // Bottom row first: blue, green; then the top row: red, white (BGRA).
        dib.extend_from_slice(&[255, 0, 0, 0, 0, 255, 0, 0, 0, 0, 255, 0, 255, 255, 255, 0]);
        let png = dib_to_png(&dib).unwrap();
        let mut reader = png::Decoder::new(std::io::Cursor::new(png)).read_info().unwrap();
        let mut buf = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut buf).unwrap();
        assert_eq!((info.width, info.height, info.color_type), (2, 2, png::ColorType::Rgba));
        assert_eq!(&buf[..16], &[255, 0, 0, 255, 255, 255, 255, 255, 0, 0, 255, 255, 0, 255, 0, 255]);
    }
}
