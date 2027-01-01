// The Windows clipboard. Read all paste formats under one lock.
use windows::Win32::Foundation::*;
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::Memory::*;
use windows::Win32::System::Ole::CF_UNICODETEXT;
use windows::Win32::UI::WindowsAndMessaging::{KillTimer, SetTimer};

struct Open;

impl Drop for Open {
    fn drop(&mut self) {
        if !fake() {
            unsafe { let _ = CloseClipboard(); }
        }
    }
}

fn open(hwnd: HWND) -> Option<Open> {
    #[cfg(feature = "bench")]
    if fake() {
        let busy = std::env::var_os("SVCLIPBUSY").is_some_and(|p| std::path::Path::new(&p).exists());
        return (!busy).then_some(Open);
    }
    unsafe { OpenClipboard(Some(hwnd)).ok()? };
    Some(Open)
}

// Bench builds: with SVNOCLIPBOARD (test scripts) the clipboard is left
// alone. Copies are appended to the file SVCLIPLOG names, a paste gets
// SVCLIPTEXT or SVCLIPTEXTFILE, files in SVCLIPFILES or a bitmap from
// SVCLIPDIB. While the SVCLIPBUSY file exists, opening the clipboard fails.
#[cfg(feature = "bench")]
fn fake() -> bool {
    std::env::var_os("SVNOCLIPBOARD").is_some()
}
#[cfg(not(feature = "bench"))]
fn fake() -> bool {
    false
}

// A busy clipboard used to sleep on the UI thread for 50 ms. Retry on
// window timers for the same interval, never across a clipboard change.
pub struct Retry {
    start: std::time::Instant,
    sequence: u32,
}

impl Retry {
    fn sequence() -> u32 {
        if fake() { 0 } else { unsafe { GetClipboardSequenceNumber() } }
    }

    pub fn new() -> Self {
        Self { start: std::time::Instant::now(), sequence: Self::sequence() }
    }

    pub fn valid(&self) -> bool {
        self.start.elapsed().as_millis() < 50 && self.sequence == Self::sequence()
    }
}

// All windows share one clipboard. Only the newest copy can still apply.
thread_local! {
    static COPY: std::cell::Cell<Option<(HWND, Retry, String)>> = const { std::cell::Cell::new(None) };
}

pub fn set_text(hwnd: HWND, text: &str) {
    if let Some((old, ..)) = COPY.take() {
        unsafe { let _ = KillTimer(Some(old), crate::CLIP_COPY_TIMER); }
    }
    let retry = Retry::new();
    if let Some(_open) = open(hwnd) {
        write_text(text);
    } else if unsafe { SetTimer(Some(hwnd), crate::CLIP_COPY_TIMER, 10, None) } != 0 {
        COPY.set(Some((hwnd, retry, text.to_owned())));
    }
}

pub fn retry_copy(hwnd: HWND, closing: bool) {
    let Some((owner, retry, text)) = COPY.take() else { return };
    if owner != hwnd {
        COPY.set(Some((owner, retry, text)));
        return;
    }
    if !closing && retry.valid() {
        if let Some(_open) = open(hwnd) {
            if retry.valid() {
                write_text(&text);
            }
        } else {
            COPY.set(Some((owner, retry, text)));
            return;
        }
    }
    unsafe { let _ = KillTimer(Some(hwnd), crate::CLIP_COPY_TIMER); }
}

fn write_text(text: &str) {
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
    unsafe {
        if let Ok(mem) = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2) {
            let p = GlobalLock(mem) as *mut u16;
            if !p.is_null() {
                std::ptr::copy_nonoverlapping(wide.as_ptr(), p, wide.len());
                let _ = GlobalUnlock(mem);
                // On success the clipboard owns the memory.
                if EmptyClipboard().is_ok() && SetClipboardData(CF_UNICODETEXT.0 as u32, Some(HANDLE(mem.0))).is_ok() {
                    return;
                }
            }
            let _ = GlobalFree(Some(mem));
        }
    }
}

pub fn get_text(hwnd: HWND) -> Option<String> {
    // Terminal clipboard queries need an immediate reply.
    let _open = open(hwnd)?;
    read_text()
}

pub(crate) fn decode_text(buf: &[u16]) -> String {
    let len = buf.iter().position(|&ch| ch == 0).unwrap_or(buf.len());
    let text = &buf[..len];
    if text.iter().all(|&c| c < 128) {
        return String::from_utf8(text.iter().map(|&c| c as u8).collect()).unwrap();
    }
    String::from_utf16_lossy(text)
}

fn read_text() -> Option<String> {
    if fake() {
        if let Some(path) = std::env::var_os("SVCLIPTEXTFILE") {
            return std::fs::read_to_string(path).ok();
        }
        return std::env::var("SVCLIPTEXT").ok();
    }
    unsafe {
        GetClipboardData(CF_UNICODETEXT.0 as u32).ok().and_then(|h| {
            let p = GlobalLock(HGLOBAL(h.0)) as *const u16;
            if p.is_null() {
                return None;
            }
            let buf = std::slice::from_raw_parts(p, GlobalSize(HGLOBAL(h.0)) / 2);
            let s = decode_text(buf);
            let _ = GlobalUnlock(HGLOBAL(h.0));
            Some(s)
        })
    }
}

pub enum Paste {
    Busy,
    Empty,
    Files(Vec<std::path::PathBuf>),
    Image(Image),
    Text(String),
}

pub fn paste(hwnd: HWND) -> Paste {
    let Some(_open) = open(hwnd) else { return Paste::Busy };
    let files = get_files();
    if !files.is_empty() {
        Paste::Files(files)
    } else if let Some(image) = get_image() {
        Paste::Image(image)
    } else {
        read_text().map_or(Paste::Empty, Paste::Text)
    }
}

/// Files copied in Explorer (CF_HDROP).
fn get_files() -> Vec<std::path::PathBuf> {
    use windows::Win32::System::Ole::CF_HDROP;
    use windows::Win32::UI::Shell::HDROP;
    #[cfg(feature = "bench")]
    if fake() {
        return std::env::var_os("SVCLIPFILES").map(|s| std::env::split_paths(&s).collect()).unwrap_or_default();
    }
    if !unsafe { IsClipboardFormatAvailable(CF_HDROP.0 as u32) }.is_ok() {
        return Vec::new();
    }
    let mut files = Vec::new();
    unsafe {
        if let Ok(h) = GetClipboardData(CF_HDROP.0 as u32) {
            files = dropped_files(HDROP(h.0));
        }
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

pub enum Image {
    Png(Vec<u8>),
    Dib(Vec<u8>),
}

// Only copy the bytes while the clipboard is locked. The upload worker
// encodes a Windows bitmap if the source didn't provide PNG directly.
fn get_image() -> Option<Image> {
    use windows::Win32::System::Ole::CF_DIB;
    #[cfg(feature = "bench")]
    if fake() {
        return std::fs::read(std::env::var_os("SVCLIPDIB")?).ok().map(Image::Dib);
    }
    let png_format = unsafe { RegisterClipboardFormatW(windows::core::w!("PNG")) };
    let has_png = png_format != 0 && unsafe { IsClipboardFormatAvailable(png_format) }.is_ok();
    let has_dib = unsafe { IsClipboardFormatAvailable(CF_DIB.0 as u32) }.is_ok();
    if !(has_png || has_dib) {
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
    let png = if has_png { read(png_format) } else { None };
    png.map(Image::Png).or_else(|| read(CF_DIB.0 as u32).map(Image::Dib))
}

// A packed DIB (BITMAPINFOHEADER + optional masks + pixels), 24 or 32 bpp.
pub fn dib_to_png(dib: &[u8]) -> Option<Vec<u8>> {
    use std::io::Write;
    let rd32 = |o: usize| dib.get(o..o + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    let header = rd32(0)? as usize;
    let w = rd32(4)? as i32;
    let h = rd32(8)? as i32;
    let bpp = u16::from_le_bytes([*dib.get(14)?, *dib.get(15)?]) as usize;
    let compression = rd32(16)?;
    if header < 40 || w <= 0 || h == 0 || !(bpp == 24 || bpp == 32) || !(compression == 0 || compression == 3) {
        return None;
    }
    let masks = if compression == 3 && header == 40 { 12 } else { 0 };
    let (w, top_down, h) = (w as usize, h < 0, h.unsigned_abs() as usize);
    let stride = (w * (bpp / 8) + 3) & !3;
    let pixels = dib.get(header + masks..)?.get(..stride.checked_mul(h)?)?;
    // Most Windows 32-bit bitmaps leave every alpha byte zero (opaque).
    let alpha = bpp == 32 && pixels.chunks_exact(4).any(|p| p[3] != 0);
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, w as u32, h as u32);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().ok()?;
        let mut stream = writer.stream_writer().ok()?;
        let mut row = Vec::with_capacity(w * 4);
        for y in 0..h {
            let start = (if top_down { y } else { h - 1 - y }) * stride;
            row.clear();
            for px in pixels[start..start + w * (bpp / 8)].chunks_exact(bpp / 8) {
                row.extend_from_slice(&[px[2], px[1], px[0], if alpha { px[3] } else { 255 }]);
            }
            stream.write_all(&row).ok()?;
        }
        stream.finish().ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::dib_to_png;

    #[test]
    fn clipboard_text_stops_at_nul_and_replaces_unpaired_surrogates() {
        assert_eq!(super::decode_text(&[65, 66, 0, 67]), "AB");
        assert_eq!(super::decode_text(&[0xD800, 65, 0xD83C, 0xDF0D]), "�A🌍");
    }

    #[test]
    #[ignore = "timing a synthetic 4K clipboard bitmap"]
    fn screenshot_cost() {
        let mut dib = vec![0u8; 40 + 3840 * 2160 * 4];
        dib[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib[4..8].copy_from_slice(&3840i32.to_le_bytes());
        dib[8..12].copy_from_slice(&2160i32.to_le_bytes());
        dib[14..16].copy_from_slice(&32u16.to_le_bytes());
        for (i, pixel) in dib[40..].chunks_exact_mut(4).enumerate() {
            let v = ((i / 3840 / 16) ^ (i % 3840 / 8)) as u8;
            pixel.copy_from_slice(&[v, v / 2, v, 0]);
        }
        for _ in 0..3 {
            let start = std::time::Instant::now();
            let copy = dib.clone();
            let copied = start.elapsed();
            let png = dib_to_png(&copy).unwrap();
            println!("copy {copied:?}, encode {:?}, PNG {} bytes", start.elapsed() - copied, png.len());
        }
    }

    // A 2x2 bottom-up 32 bpp DIB with alpha left at 0 (opaque): rows come
    // out top first, BGR becomes RGB, alpha 255.
    #[test]
    fn invalid_bitmap_sizes_are_rejected_before_allocation() {
        let mut dib = [0u8; 40];
        dib[4..8].copy_from_slice(&i32::MAX.to_le_bytes());
        dib[8..12].copy_from_slice(&i32::MIN.to_le_bytes());
        dib[14..16].copy_from_slice(&32u16.to_le_bytes());
        for header in [40u32, 0, u32::MAX] {
            dib[..4].copy_from_slice(&header.to_le_bytes());
            assert!(dib_to_png(&dib).is_none());
        }
    }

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
