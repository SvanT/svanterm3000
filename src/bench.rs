// Render pipeline benchmarks, in bench builds only:
//   cargo build --release --features bench
//   target\release\svanterm3000.exe --bench-render [results.txt]
//   target\release\svanterm3000.exe --bench-present [results.txt]
// Opens a maximized window (no SSH) and times each stage of a frame for a
// few typical and worst-case screens: parsing the output, snapshotting the
// terminal, reading cells and filling backgrounds, drawing text, and the
// copy to the window.
use crate::{font, ghostty, render};
use std::fmt::Write as _;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

const WORDS: &[&str] = &[
    "fn", "let", "mut", "self", "render", "draw", "if", "else", "return", "match", "Some", "None", "unsafe", "pub", "struct", "impl", "for",
    "in", "0x2500", "cell_w", "=>", "{", "}", "(", ")", "&mut", "->", "u32", "Vec<u8>", "// comment", "\"a string\"",
];
const COLORS: [u8; 8] = [31, 32, 33, 34, 35, 36, 37, 39];

// Source-code-like: indented, 10-75% of the width, colored words.
fn code_line(r: &mut Rng, cols: usize) -> String {
    let indent = r.below(6) * 4;
    let target = (8 + r.below(cols * 3 / 4)).min(cols - 1);
    let mut s = " ".repeat(indent);
    let mut used = indent;
    loop {
        let w = WORDS[r.below(WORDS.len())];
        if used + w.len() + 1 > target {
            break;
        }
        let _ = write!(s, "\x1b[{}m{w}\x1b[0m ", COLORS[r.below(8)]);
        used += w.len() + 1;
    }
    s
}

// Every cell filled, a color per word: the worst case.
fn dense_line(r: &mut Rng, cols: usize) -> String {
    let mut s = String::new();
    let mut used = 0;
    while used < cols {
        let w = WORDS[r.below(WORDS.len())];
        let w = &w[..w.len().min(cols - used)];
        let _ = write!(s, "\x1b[{}m{w}", COLORS[r.below(8)]);
        used += w.len();
        if used < cols {
            s.push('_');
            used += 1;
        }
    }
    s.push_str("\x1b[0m");
    s
}

struct Scenario {
    name: &'static str,
    setup: Vec<u8>,
    frames: Vec<Vec<u8>>,
}

fn scenarios(cols: usize, rows: usize, n: usize) -> Vec<Scenario> {
    let mut r = Rng(0x9E3779B97F4A7C15);
    let reset = "\x1b[r\x1b[0m\x1b[2J\x1b[H";
    let fill = |r: &mut Rng, rows: usize| -> String {
        let mut s = reset.to_string();
        for y in 0..rows {
            let _ = write!(s, "\x1b[{};1H{}", y + 1, code_line(r, cols));
        }
        s
    };
    let full = |r: &mut Rng, line: fn(&mut Rng, usize) -> String| -> Vec<Vec<u8>> {
        (0..n)
            .map(|_| {
                let mut s = String::new();
                for y in 0..rows {
                    let _ = write!(s, "\x1b[{};1H\x1b[2K{}", y + 1, line(r, cols));
                }
                s.into_bytes()
            })
            .collect()
    };
    let half = rows / 2;
    vec![
        Scenario { name: "full screen, dense", setup: reset.into(), frames: full(&mut r, dense_line) },
        Scenario { name: "full screen, code", setup: reset.into(), frames: full(&mut r, code_line) },
        Scenario {
            name: "scroll 1 line, code",
            setup: format!("{}\x1b[{rows};1H", fill(&mut r, rows)).into_bytes(),
            frames: (0..n).map(|_| format!("\r\n{}", code_line(&mut r, cols)).into_bytes()).collect(),
        },
        Scenario {
            name: "tmux top pane scroll",
            setup: format!("{}\x1b[1;{half}r\x1b[{half};1H", fill(&mut r, rows)).into_bytes(),
            frames: (0..n).map(|_| format!("\r\n{}", code_line(&mut r, cols)).into_bytes()).collect(),
        },
        Scenario {
            name: "typing",
            setup: format!("{}\x1b[{rows};1H\x1b[2K$ ", fill(&mut r, rows)).into_bytes(),
            frames: (0..n).map(|i| if i % 60 == 59 { b"\r\x1b[2K$ ".to_vec() } else { vec![b'a' + (i % 26) as u8] }).collect(),
        },
    ]
}

fn pump() {
    unsafe {
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).into() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

fn pct(v: &mut [Duration], p: usize) -> u128 {
    v.sort();
    v[(v.len() * p / 100).min(v.len() - 1)].as_micros()
}

pub fn run(out: &str) {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let hinst: HINSTANCE = GetModuleHandleW(None).unwrap().into();
        extern "system" fn proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
            unsafe { DefWindowProcW(h, m, w, l) }
        }
        RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(proc), hInstance: hinst, lpszClassName: w!("svbench"), ..Default::default() });
        let hwnd = crate::create_window(w!("svbench"), w!("SVTEST-bench"), hinst).unwrap();
        pump();
        let mut fonts = font::Fonts::new(GetDpiForWindow(hwnd), None).unwrap();
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        let (cols, rows) = ((rc.right / fonts.cell_w) as u16, (rc.bottom / fonts.cell_h) as u16);
        let mut term = ghostty::Terminal::new(
            cols,
            rows,
            ghostty::Effects { reply: Box::new(|_| {}), clipboard_write: Box::new(|_| {}), clipboard_read: Box::new(|| None), render_hold: Box::new(|_| {}), title_changed: Box::new(|| {}) },
        );
        let mut rs = ghostty::RenderState::new();
        let mut renderer = render::Renderer::new(hwnd);
        renderer.wait_gpu();
        renderer.resize(rc.right, rc.bottom);
        // The CPU renderer drawing into memory: what every renderer must match.
        let mut reference = render::Renderer::in_memory();
        reference.resize(rc.right, rc.bottom);

        let (warmup, n) = (30, 300);
        let mut report = format!(
            "{}x{} px, {cols}x{rows} cells of {}x{} px, {} frames each (after {warmup} warm-up), microseconds p50 / p90\n\n",
            rc.right, rc.bottom, fonts.cell_w, fonts.cell_h, n
        );
        let _ = writeln!(report, "{:<24} {:>5} {:>5} {:>11} {:>11} {:>11} {:>11} {:>11} {:>11} {:>11}", "scenario", "drawn", "moved", "parse", "update", "cells", "moves", "text", "blit", "draw total");
        let mut checks = String::new();
        for s in scenarios(cols as usize, rows as usize, warmup + n) {
            term.write(&s.setup);
            renderer.draw(&term, &mut rs, &mut fonts, None, true);
            let mut cols_t: [Vec<Duration>; 7] = Default::default();
            let (mut rows_drawn, mut rows_moved) = (0, 0);
            for (i, frame) in s.frames.iter().enumerate() {
                // Keep what the last frame really presented, for the check.
                renderer.capture(i + 1 == s.frames.len());
                // SVBENCHGAP=<ms>: wait between frames, so a swap chain that
                // flips straight to the screen (overlays, independent flip)
                // has a free buffer and the time below isn't a vsync wait.
                if let Some(ms) = std::env::var("SVBENCHGAP").ok().and_then(|v| v.parse::<f64>().ok()) {
                    let until = Instant::now() + Duration::from_secs_f64(ms / 1000.0);
                    while Instant::now() < until {}
                }
                let t = Instant::now();
                term.write(frame);
                let parse = t.elapsed();
                renderer.stats = render::Stats::default();
                let t = Instant::now();
                renderer.draw(&term, &mut rs, &mut fonts, None, false);
                renderer.sync();
                let total = t.elapsed();
                pump();
                if i >= warmup {
                    let st = renderer.stats;
                    for (v, d) in cols_t.iter_mut().zip([parse, st.update, st.cells, st.moves, st.text, st.blit, total]) {
                        v.push(d);
                    }
                    rows_drawn += st.rows as usize;
                    rows_moved += st.moved as usize;
                }
            }
            // Correctness: the window must show exactly what a full redraw
            // of the final state draws.
            let window = renderer.read_presented().unwrap_or_else(|| read_window(hwnd, rc.right, rc.bottom));
            renderer.capture(false);
            renderer.draw(&term, &mut rs, &mut fonts, None, true);
            let fresh = renderer.read().unwrap_or_else(|| read_window(hwnd, rc.right, rc.bottom));
            let diff = |a: &[u32]| a.iter().zip(&fresh).filter(|(x, y)| (*x & 0xffffff) != (**y & 0xffffff)).count();
            let _ = writeln!(checks, "{:<24} window vs full redraw: {} px differ", s.name, diff(&window));
            reference.draw(&term, &mut rs, &mut fonts, None, true);
            let cpu = reference.read().unwrap();
            let _ = writeln!(checks, "{:<24} full redraw vs CPU renderer: {} px differ", s.name, diff(&cpu));
            let mut line = format!("{:<24} {:>5} {:>5}", s.name, rows_drawn / n, rows_moved / n);
            for v in cols_t.iter_mut() {
                let _ = write!(line, " {:>5}/{:<5}", pct(v, 50), pct(v, 90));
            }
            let _ = writeln!(report, "{line}");
        }
        let _ = DestroyWindow(hwnd);
        let _ = std::fs::write(out, report + "
" + &checks);
    }
}

// The window's current pixels, as DWM holds them.
fn read_window(hwnd: HWND, w: i32, h: i32) -> Vec<u32> {
    use windows::Win32::Graphics::Gdi::*;
    unsafe {
        let dc = GetDC(Some(hwnd));
        let mem = CreateCompatibleDC(Some(dc));
        let bmi = BITMAPINFO { bmiHeader: BITMAPINFOHEADER { biSize: 40, biWidth: w, biHeight: -h, biPlanes: 1, biBitCount: 32, ..Default::default() }, ..Default::default() };
        let mut bits = std::ptr::null_mut();
        let bmp = CreateDIBSection(Some(mem), &bmi, DIB_RGB_COLORS, &mut bits, None, 0).unwrap();
        let old = SelectObject(mem, bmp.into());
        let _ = BitBlt(mem, 0, 0, w, h, Some(dc), 0, 0, SRCCOPY);
        let _ = GdiFlush();
        let v = std::slice::from_raw_parts(bits as *const u32, (w * h) as usize).to_vec();
        SelectObject(mem, old);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem);
        ReleaseDC(Some(hwnd), dc);
        v
    }
}

// The building blocks of showing a frame, at full window size: copying it
// to the window (one thread and several), scrolling the window's surface,
// and moving or filling the DIB. --bench-present [results.txt]
pub fn present(out: &str) {
    use windows::Win32::Graphics::Gdi::*;
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let hinst: HINSTANCE = GetModuleHandleW(None).unwrap().into();
        extern "system" fn proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
            unsafe { DefWindowProcW(h, m, w, l) }
        }
        RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(proc), hInstance: hinst, lpszClassName: w!("svprobe"), ..Default::default() });
        let hwnd = crate::create_window(w!("svprobe"), w!("SVTEST-present"), hinst).unwrap();
        pump();
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        let (w, h) = (rc.right, rc.bottom);
        let dc = GetDC(Some(hwnd));
        let mem = CreateCompatibleDC(Some(dc));
        let bmi = BITMAPINFO { bmiHeader: BITMAPINFOHEADER { biSize: 40, biWidth: w, biHeight: -h, biPlanes: 1, biBitCount: 32, ..Default::default() }, ..Default::default() };
        let mut bits = std::ptr::null_mut();
        let bmp = CreateDIBSection(Some(mem), &bmi, DIB_RGB_COLORS, &mut bits, None, 0).unwrap();
        SelectObject(mem, bmp.into());
        let px = std::slice::from_raw_parts_mut(bits as *mut u32, (w * h) as usize);
        for (i, p) in px.iter_mut().enumerate() {
            *p = (i as u32).wrapping_mul(2654435761) & 0x3f3f3f;
        }
        let row_h = 27;
        let mut report = format!("{w}x{h} window, {} MB frame; microseconds p50 / p90 over 200\n", w * h * 4 / 1_000_000);
        let mut time = |name: &str, f: &mut dyn FnMut(usize)| {
            let mut v = Vec::new();
            for i in 0..230 {
                let t = Instant::now();
                f(i);
                let d = t.elapsed();
                pump();
                if i >= 30 {
                    v.push(d);
                }
            }
            let _ = writeln!(report, "{:<52} {:>6} / {:<6}", name, pct(&mut v, 50), pct(&mut v, 90));
        };
        time("BitBlt full frame (cached DC)", &mut |_| {
            let _ = BitBlt(dc, 0, 0, w, h, Some(mem), 0, 0, SRCCOPY);
        });
        time("GetDC + BitBlt full + ReleaseDC", &mut |_| {
            let d = GetDC(Some(hwnd));
            let _ = BitBlt(d, 0, 0, w, h, Some(mem), 0, 0, SRCCOPY);
            ReleaseDC(Some(hwnd), d);
        });
        time("SetDIBitsToDevice full frame", &mut |_| {
            SetDIBitsToDevice(dc, 0, 0, w as u32, h as u32, 0, 0, 0, h as u32, bits, &bmi, DIB_RGB_COLORS);
        });
        for threads in [2usize, 4, 8] {
            let (hw, memh) = (hwnd.0 as isize, mem.0 as isize);
            let _ = (hw, memh);
            time(&format!("BitBlt full frame in {threads} bands, {threads} threads"), &mut |_| {
                let band = (h + threads as i32 - 1) / threads as i32;
                std::thread::scope(|sc| {
                    for t in 0..threads as i32 {
                        let bits_addr = bits as usize;
                        let bmi = bmi;
                        sc.spawn(move || {
                            let hwnd = HWND(hw as *mut _);
                            let d = GetDC(Some(hwnd));
                            let top = t * band;
                            let hh = band.min(h - top);
                            // Each thread copies its band straight from the DIB bits.
                            SetDIBitsToDevice(d, 0, top, w as u32, hh as u32, 0, 0, top as u32, hh as u32, bits_addr as *const std::ffi::c_void, &bmi, DIB_RGB_COLORS);
                            ReleaseDC(Some(hwnd), d);
                        });
                    }
                });
            });
        }
        time("thread::scope spawn+join 8 empty threads", &mut |_| {
            std::thread::scope(|sc| {
                for _ in 0..8 {
                    sc.spawn(|| {});
                }
            });
        });
        time("BitBlt half frame", &mut |_| {
            let _ = BitBlt(dc, 0, 0, w, h / 2, Some(mem), 0, 0, SRCCOPY);
        });
        time("BitBlt one row", &mut |_| {
            let _ = BitBlt(dc, 0, h - row_h, w, row_h, Some(mem), 0, h - row_h, SRCCOPY);
        });
        time("BitBlt full + GdiFlush", &mut |_| {
            let _ = BitBlt(dc, 0, 0, w, h, Some(mem), 0, 0, SRCCOPY);
            let _ = GdiFlush();
        });
        time("memmove DIB up one row (all rows)", &mut |_| {
            let n = (w * (h - row_h)) as usize;
            std::ptr::copy(px.as_ptr().add((w * row_h) as usize), px.as_mut_ptr(), n);
        });
        time("memmove DIB up one row (top half)", &mut |_| {
            let n = (w * (h / 2 - row_h)) as usize;
            std::ptr::copy(px.as_ptr().add((w * row_h) as usize), px.as_mut_ptr(), n);
        });
        time("ScrollDC window up one row (full)", &mut |_| {
            let r = RECT { left: 0, top: 0, right: w, bottom: h };
            let _ = ScrollDC(dc, 0, -row_h, Some(&r), Some(&r), None, None);
        });
        time("ScrollDC + BitBlt new row", &mut |_| {
            let r = RECT { left: 0, top: 0, right: w, bottom: h };
            let _ = ScrollDC(dc, 0, -row_h, Some(&r), Some(&r), None, None);
            let _ = BitBlt(dc, 0, h - row_h, w, row_h, Some(mem), 0, h - row_h, SRCCOPY);
        });
        time("BitBlt window-to-window up one row (full)", &mut |_| {
            let _ = BitBlt(dc, 0, 0, w, h - row_h, Some(dc), 0, row_h, SRCCOPY);
        });
        time("ScrollWindowEx up one row (full)", &mut |_| {
            let _ = ScrollWindowEx(hwnd, 0, -row_h, None, None, None, None, SCROLL_WINDOW_FLAGS(0));
            let _ = ValidateRect(Some(hwnd), None);
        });
        time("fill full frame (memset)", &mut |i| {
            px.fill(i as u32 & 0x3f);
        });
        ReleaseDC(Some(hwnd), dc);
        let _ = DestroyWindow(hwnd);
        let _ = std::fs::write(out, report);
    }
}

// Per-monitor text settings and the cost of building fonts:
// --bench-fonts [results.txt]
pub fn fonts(out: &str) {
    use windows::Win32::Graphics::DirectWrite::*;
    use windows::Win32::Graphics::Gdi::*;
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let mut monitors: Vec<HMONITOR> = Vec::new();
        unsafe extern "system" fn each(m: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
            unsafe { (*(data.0 as *mut Vec<HMONITOR>)).push(m) };
            BOOL(1)
        }
        let _ = EnumDisplayMonitors(None, None, Some(each), LPARAM(&mut monitors as *mut _ as isize));
        let factory: IDWriteFactory2 = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).unwrap();
        let mut report = String::new();
        for m in &monitors {
            let mut info = MONITORINFOEXW::default();
            info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
            let _ = GetMonitorInfoW(*m, &mut info.monitorInfo as *mut MONITORINFO);
            let (mut dx, mut dy) = (0, 0);
            let _ = GetDpiForMonitor(*m, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
            let p = factory.CreateMonitorRenderingParams(*m).unwrap();
            let r = info.monitorInfo.rcMonitor;
            let _ = writeln!(
                report,
                "{} {}x{} dpi {}: gamma {:.2}, contrast {:.2}, cleartype level {:.2}, geometry {}",
                String::from_utf16_lossy(&info.szDevice).trim_end_matches('\0'),
                r.right - r.left,
                r.bottom - r.top,
                dx,
                p.GetGamma(),
                p.GetEnhancedContrast(),
                p.GetClearTypeLevel(),
                p.GetPixelGeometry().0
            );
        }
        let mut v: Vec<Duration> = Vec::new();
        for _ in 0..30 {
            let t = Instant::now();
            let _ = font::Fonts::new(144, monitors.first().copied()).unwrap();
            v.push(t.elapsed());
        }
        let _ = writeln!(report, "Fonts::new: p50 {} us, p90 {} us", pct(&mut v, 50), pct(&mut v, 90));
        let _ = std::fs::write(out, report);
    }
}

// How far libghostty moves the cursor for strings whose width terminals
// disagree on, with grapheme clustering (mode 2027) off and on, to compare
// with tmux's. --bench-widths [results.txt]
pub fn widths(out: &str) {
    use crate::ghostty::bindings::*;
    const CASES: &[(&str, &[u32])] = &[
        ("ascii a", &[0x61]),
        ("e acute precomposed", &[0xE9]),
        ("e + combining acute", &[0x65, 0x301]),
        ("CJK", &[0x4E2D]),
        ("thumbs up", &[0x1F44D]),
        ("grinning", &[0x1F600]),
        ("heart (text)", &[0x2764]),
        ("heart + VS16", &[0x2764, 0xFE0F]),
        ("check + VS16", &[0x2714, 0xFE0F]),
        ("smile + VS16", &[0x263A, 0xFE0F]),
        ("heart + VS15", &[0x2764, 0xFE0E]),
        ("skin tone", &[0x1F44D, 0x1F3FD]),
        ("ZWJ family", &[0x1F468, 0x200D, 0x1F469, 0x200D, 0x1F467]),
        ("rainbow flag", &[0x1F3F3, 0xFE0F, 0x200D, 0x1F308]),
        ("flag SE", &[0x1F1F8, 0x1F1EA]),
        ("record (Claude Code)", &[0x23FA]),
        ("asterisk (Claude Code)", &[0x273B]),
        ("corner (Claude Code)", &[0x23BF]),
        ("check box", &[0x2705]),
        ("zap", &[0x26A1]),
    ];
    // "default" is a fresh terminal as svanterm makes it; "after RIS" checks
    // the default survives a full reset (ESC c).
    let mut report = format!("{:<24} {:>10} {:>10} {:>10} {:>10}\n", "case", "2027 off", "2027 on", "default", "after RIS");
    for (name, cps) in CASES {
        let s: String = cps.iter().filter_map(|&c| char::from_u32(c)).collect();
        let mut xs = Vec::new();
        for mode in ["\x1b[?2027l", "\x1b[?2027h", "", "\x1bc"] {
            let mut term = ghostty::Terminal::new(80, 5, ghostty::Effects { reply: Box::new(|_| {}), clipboard_write: Box::new(|_| {}), clipboard_read: Box::new(|| None), render_hold: Box::new(|_| {}), title_changed: Box::new(|| {}) });
            term.write(format!("{mode}\x1b[H{s}").as_bytes());
            let rs = ghostty::RenderState::new();
            unsafe {
                ghostty_render_state_update(rs.raw, term.raw());
                let mut cursor: GhosttyRenderStateCursor = std::mem::zeroed();
                cursor.size = std::mem::size_of::<GhosttyRenderStateCursor>();
                rs.get(GhosttyRenderStateData_GHOSTTY_RENDER_STATE_DATA_CURSOR, &mut cursor);
                xs.push(cursor.viewport_x);
            }
        }
        let _ = writeln!(report, "{:<24} {:>10} {:>10} {:>10} {:>10}", name, xs[0], xs[1], xs[2], xs[3]);
    }
    let _ = std::fs::write(out, report);
}

// --bench-features [results.txt]: every feature drawn by the GPU renderer
// (SVRENDERER) and by the CPU renderer, pixel for pixel. Each screen is
// drawn in full, then changed twice and drawn incrementally (the swap chain
// alternates two buffers, so a partial-redraw bug can show on either); after
// each, the frame the window really got is compared with a full redraw by
// the CPU renderer. Everything runs with the system's text rendering, then
// forced grayscale, ClearType RGB and ClearType BGR.
struct Feature {
    name: &'static str,
    setup: String,
    changes: [String; 2],
    // Renderer state before the full draw and before each change: hover
    // (row, first, last column), focused, selection (x0, y0, x1, y1).
    state: [(Option<(u16, u16, u16)>, bool, Option<(u16, u16, u16, u16)>); 3],
}

fn features(cols: usize) -> Vec<Feature> {
    let plain = (None, true, None);
    let same = [plain, plain, plain];
    let rows = |lines: &[&str]| -> String { lines.iter().enumerate().map(|(i, l)| format!("\x1b[{};1H{l}", i + 2)).collect() };
    let mut many_colors = String::new();
    for i in 0..1500u32 {
        let _ = write!(many_colors, "\x1b[38;2;{};{};{}m#", (i * 37) % 256, (i * 91) % 256, (i * 13) % 256);
        if i % 100 == 99 {
            many_colors.push_str("\r\n");
        }
    }
    let shade_block: String = (0..6).map(|y| format!("\x1b[{};1H{}", y + 2, "░▒▓█▀▄▌▐ ⣿⡇⠿ ─│┼═║╬╭╮╯╰ ".repeat(3))).collect();
    vec![
        Feature {
            name: "emoji and clusters",
            setup: rows(&["smile 😀 thumbs 👍🏽 family 👨‍👩‍👧 flag 🇸🇪 heart ❤️ check ✅ party 🎉 end", "e\u{301}\u{302} a\u{308} n\u{303} combining marks", "🎉🎉🎉🎉🎉🎉🎉🎉🎉🎉"]),
            changes: ["\x1b[2;7H😎".into(), "\x1b[4;1H🚀🚀🚀\x1b[K".into()],
            state: same,
        },
        Feature {
            name: "presentation and fallback",
            setup: rows(&["❤︎ ❤️ ⚡︎ ⚡️ ☕︎ ☕️ 1️⃣ 👩‍💻 🏳️‍🌈", "⏺ ✻ ⎿ \u{e0b0}\u{f07b} \u{f0004} 𝄞 漢 あ 한", "x\u{301} x\u{302} x\u{303}"]),
            changes: ["\x1b[2;1H\x1b[1m❤️ ⚡︎ ☕️\x1b[0m\x1b[K".into(), "\x1b[4;1Hx\u{308} x\u{301}\x1b[K".into()],
            state: same,
        },
        Feature {
            name: "wide CJK",
            setup: format!("{}\x1b[5;{}H漢字", rows(&["漢字テスト 한국어 中文字符 ｆｕｌｌｗｉｄｔｈ abc", "かなカナ混じりの行です 1234"]), cols - 1),
            changes: ["\x1b[2;3H\x1b[@字".into(), "\x1b[3;1H\x1b[2K行行行行".into()],
            state: same,
        },
        Feature {
            name: "box drawing and shades",
            setup: format!("\x1b[1;8r{shade_block}\x1b[8;1H"),
            // A line feed in the scroll region moves the shades to rows of
            // the other parity (their pattern follows the screen).
            changes: ["\n".into(), "\n\x1b[r".into()],
            state: same,
        },
        Feature {
            name: "styles and colors",
            setup: rows(&[
                "\x1b[1mbold\x1b[0m \x1b[3mitalic\x1b[0m \x1b[2mdim\x1b[0m \x1b[4munder\x1b[0m \x1b[4:2mdouble\x1b[0m \x1b[4:3mcurly\x1b[0m \x1b[9mstrike\x1b[0m \x1b[7minverse\x1b[0m \x1b[8mhidden\x1b[0m",
                "\x1b[38;5;208m256 orange\x1b[0m \x1b[38;2;10;200;120mtruecolor\x1b[0m \x1b[48;2;60;0;90m on purple \x1b[0m \x1b[58;2;255;0;0m\x1b[4mred underline\x1b[0m",
                "\x1b[41m\x1b[Kerased with red to the end",
                "\x1b[1;4;9;53;38;2;250;250;0;48;2;0;0;160mall at once\x1b[0m \x1b[53moverline 漢\x1b[55m off",
            ]),
            changes: ["\x1b[2;1H\x1b[0;1;31mBOLD".into(), "\x1b[4;1H\x1b[0;44m\x1b[2K\x1b[0m".into()],
            state: same,
        },
        Feature {
            name: "wide symbols overflowing",
            setup: rows(&["⚠ warning ⚡ power ☕ tea ⌛ time ★ star ⏻ ✓ ✗ → ⇒", "\u{E0B0}\u{E0B2} powerline \u{F013} \u{F07B} icons"]),
            changes: ["\x1b[2;1H★".into(), "\x1b[2;3H\x1b[K".into()],
            state: same,
        },
        Feature {
            name: "many colors (> blend tables)",
            setup: format!("\x1b[2;1H{many_colors}\x1b[0m"),
            changes: ["\x1b[2;1H\x1b[38;2;1;2;3mX".into(), "\x1b[3;5H\x1b[38;2;4;5;6mY".into()],
            state: same,
        },
        Feature { name: "cursor block", setup: format!("{}\x1b[2 q\x1b[?25h\x1b[3;10H", rows(&["cursor lines", "under here"])), changes: ["\x1b[3;12H".into(), "\x1b[4;1H".into()], state: same },
        Feature { name: "cursor underline", setup: format!("{}\x1b[4 q\x1b[?25h\x1b[3;10H", rows(&["cursor lines", "under here"])), changes: ["\x1b[3;12H".into(), "\x1b[4;1H".into()], state: same },
        Feature { name: "cursor bar", setup: format!("{}\x1b[6 q\x1b[?25h\x1b[3;10H", rows(&["cursor lines", "under here"])), changes: ["\x1b[3;12H".into(), "\x1b[4;1H".into()], state: same },
        Feature { name: "cursor changes in place", setup: "\x1b[2 q\x1b[3;10H".into(), changes: ["\x1b[6 q".into(), "\x1b[4 q".into()], state: same },
        Feature { name: "cursor color in place", setup: "\x1b[6 q\x1b[3;10H\x1b]12;#fa8500\x07".into(), changes: ["\x1b]12;#25d1f6\x07".into(), "\x1b]112\x07".into()], state: same },
        Feature { name: "cursor hidden", setup: format!("{}\x1b[?25l\x1b[3;10H", rows(&["cursor lines", "under here"])), changes: ["\x1b[?25h".into(), "\x1b[?25l".into()], state: same },
        Feature {
            name: "cursor unfocused",
            setup: format!("{}\x1b[2 q\x1b[?25h\x1b[3;5H", rows(&["cursor lines", "unfocused window"])),
            changes: [String::new(), String::new()],
            state: [(None, false, None), (None, true, None), (None, false, None)],
        },
        Feature {
            name: "separate runs of changed rows",
            setup: rows(&["one", "two", "keep this row", "four", "five", "six"]),
            changes: [
                "\x1b[2;1HONE\x1b[3;1HTWO\x1b[5;1HFOUR\x1b[6;1HFIVE".into(),
                "\x1b[3;1H\x1b[2K\x1b[6;1H\x1b[2K\x1b[7;1HSIX".into(),
            ],
            state: same,
        },
        Feature {
            name: "selection",
            setup: rows(&["select some of this line", "and all of this one", "and the start of this"]),
            changes: [String::new(), String::new()],
            state: [(None, true, Some((7, 1, 9, 3))), (None, true, Some((0, 2, 30, 2))), (None, true, None)],
        },
        Feature {
            name: "link hover",
            setup: rows(&["see https://example.com/some/path for more", "and a second line"]),
            changes: [String::new(), String::new()],
            state: [(Some((1, 4, 31)), true, None), (None, true, None), (Some((1, 4, 31)), true, None)],
        },
    ]
}

pub fn features_check(out: &str) {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let hinst: HINSTANCE = GetModuleHandleW(None).unwrap().into();
        extern "system" fn proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
            unsafe { DefWindowProcW(h, m, w, l) }
        }
        RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(proc), hInstance: hinst, lpszClassName: w!("svbench"), ..Default::default() });
        let hwnd = crate::create_window(w!("svbench"), w!("SVTEST-bench-features"), hinst).unwrap();
        pump();
        crate::presentlog::start(hwnd);
        let dpi = std::env::var("SVBENCHDPI").ok().and_then(|s| s.parse().ok()).unwrap_or_else(|| GetDpiForWindow(hwnd));
        let mut fonts = font::Fonts::new(dpi, None).unwrap();
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        let (cols, rows) = ((rc.right / fonts.cell_w) as u16, (rc.bottom / fonts.cell_h) as u16);
        let mut term = ghostty::Terminal::new(
            cols,
            rows,
            ghostty::Effects { reply: Box::new(|_| {}), clipboard_write: Box::new(|_| {}), clipboard_read: Box::new(|| None), render_hold: Box::new(|_| {}), title_changed: Box::new(|| {}) },
        );
        let mut rs = ghostty::RenderState::new();
        let mut renderer = render::Renderer::new(hwnd);
        renderer.wait_gpu();
        renderer.resize(rc.right, rc.bottom);
        let mut reference = render::Renderer::in_memory();
        reference.resize(rc.right, rc.bottom);
        let mut report = format!("{dpi} dpi, {}x{} px, {cols}x{rows} cells; px differing from the CPU renderer: full draw / after change 1 / after change 2\n\n", rc.right, rc.bottom);
        let mut bad = 0;
        for (mode, forced) in [("system", None), ("grayscale", Some(None)), ("ClearType RGB", Some(Some(false))), ("ClearType BGR", Some(Some(true)))] {
            if let Some(ct) = forced {
                fonts.force_cleartype(ct);
            }
            renderer.fonts_changed();
            reference.fonts_changed();
            let _ = writeln!(report, "== text: {mode}");
            for f in features(cols as usize) {
                let select = |term: &mut ghostty::Terminal, sel: Option<(u16, u16, u16, u16)>| {
                    let s = sel.and_then(|(x0, y0, x1, y1)| Some(ghostty::bindings::GhosttySelection { start: term.grid_ref(x0, y0)?, end: term.grid_ref(x1, y1)?, rectangle: false }));
                    term.set_selection(s.as_ref());
                };
                let apply = |r: &mut render::Renderer, reference: &mut render::Renderer, st: (Option<(u16, u16, u16)>, bool, Option<(u16, u16, u16, u16)>)| {
                    r.focused = st.1;
                    reference.focused = st.1;
                };
                term.write(b"\x1b[r\x1b[0m\x1b[2J\x1b[H\x1b[0 q\x1b[?25h");
                term.write(f.setup.as_bytes());
                apply(&mut renderer, &mut reference, f.state[0]);
                select(&mut term, f.state[0].2);
                renderer.capture(true);
                renderer.draw(&term, &mut rs, &mut fonts, f.state[0].0, true);
                renderer.sync();
                let mut diffs = Vec::new();
                let mut compare = |renderer: &mut render::Renderer, reference: &mut render::Renderer, term: &ghostty::Terminal, rs: &mut ghostty::RenderState, fonts: &mut font::Fonts, hover: Option<(u16, u16, u16)>| {
                    let shown = renderer.read_presented().unwrap_or_else(|| read_window(hwnd, rc.right, rc.bottom));
                    reference.draw(term, rs, fonts, hover, true);
                    let cpu = reference.read().unwrap();
                    diffs.push(shown.iter().zip(&cpu).filter(|(a, b)| (*a & 0xffffff) != (**b & 0xffffff)).count());
                };
                compare(&mut renderer, &mut reference, &term, &mut rs, &mut fonts, f.state[0].0);
                for (i, change) in f.changes.iter().enumerate() {
                    term.write(change.as_bytes());
                    // Exercise a CPU cache reset with glyphs already on the GPU.
                    if i == 1 && f.name == "presentation and fallback" {
                        fonts.force_cache_reset();
                    }
                    // The app draws everything again when focus changes.
                    let refocused = f.state[i + 1].1 != f.state[i].1;
                    apply(&mut renderer, &mut reference, f.state[i + 1]);
                    select(&mut term, f.state[i + 1].2);
                    renderer.capture(true);
                    renderer.draw(&term, &mut rs, &mut fonts, f.state[i + 1].0, refocused);
                    renderer.sync();
                    pump();
                    compare(&mut renderer, &mut reference, &term, &mut rs, &mut fonts, f.state[i + 1].0);
                }
                renderer.capture(false);
                bad += diffs.iter().filter(|&&d| d > 0).count();
                let _ = writeln!(report, "{:<30} {:>7} / {:>7} / {:>7}", f.name, diffs[0], diffs[1], diffs[2]);
            }
            let _ = writeln!(report);
        }
        let _ = writeln!(report, "{} comparison(s) differ", bad);
        let _ = DestroyWindow(hwnd);
        let _ = std::fs::write(out, report);
    }
}
