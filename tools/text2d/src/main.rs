// text2d <lib> [gap ms]: how fast a 2D library draws a terminal's screen.
//
// Every library draws the same thing: a 3840x2100 screen of 295x75 cells of
// syntax-coloured code (this repo's src/render.rs, a colour per word) in
// Cascadia Mono at the app's 4K size (13x28 cells, 22.5 px em), with the
// same glyph IDs (from DirectWrite) at the same positions. Times, until the
// GPU has finished (one frame in flight, like the app):
//   full  the whole screen
//   row   one row (a typed key): only that row redrawn
// with <gap> ms of nothing between frames (default 9: the GPU idles as it
// does between keys; 0: back to back). Saves a crop of the frame as
// <lib>.bmp to compare how the text looks.
//   lib: d2d | skia | vello | vello-vk; add "dense" after the gap for rows
//   filled to the last column instead of code lines.
mod d2d;
mod skia_lib;
mod vello_lib;

use std::time::{Duration, Instant};

pub const W: u32 = 3840;
pub const COLS: usize = 295;
pub const ROWS: usize = 75;
pub const CW: f32 = 13.0;
pub const CH: f32 = 28.0;
pub const H: u32 = ROWS as u32 * CH as u32;
pub const EM: f32 = 22.5;
pub const FONT: &str = r"C:\Windows\Fonts\CascadiaMono.ttf";
pub const BG: u32 = 0x1a1a1a;
pub const FG: [u32; 4] = [0xd4d4d4, 0x569cd6, 0xce9178, 0x6a9955];
pub const CROP: (u32, u32) = (900, 280);

/// A run of glyphs in one colour, starting at a column.
pub struct Run {
    pub col: usize,
    pub color: usize,
    pub glyphs: Vec<u16>,
}

pub struct Screen {
    pub rows: Vec<Vec<Run>>,
    /// Baseline below a row's top, px.
    pub baseline: f32,
}

/// What to draw this frame: every row, or one.
#[derive(Clone, Copy)]
pub enum Draw {
    Full,
    Row(usize),
}

pub trait Lib {
    fn draw(&mut self, screen: &Screen, what: Draw);
    /// Wait until the GPU has finished everything drawn.
    fn wait(&mut self);
    /// The top-left CROP of the screen, BGRA.
    fn crop(&mut self) -> Vec<u8>;
}

fn screen(glyph: &dyn Fn(char) -> u16, baseline: f32, dense: bool) -> Screen {
    let src = include_str!("../../../src/render.rs");
    let mut lines = src.lines().map(|l| l.replace('\t', "    ")).filter(|l| !l.trim().is_empty()).cycle();
    let rows = (0..ROWS)
        .map(|_| {
            let mut line = lines.next().unwrap();
            // Dense: lines joined until the row is full (every cell drawn).
            while dense && line.chars().count() < COLS {
                line = line + " " + lines.next().unwrap().trim();
            }
            let line: String = line.chars().take(COLS).collect();
            let mut runs = Vec::new();
            let mut col = 0;
            for (i, word) in line.split(' ').enumerate() {
                if !word.is_empty() {
                    runs.push(Run { col, color: i % FG.len(), glyphs: word.chars().map(glyph).collect() });
                }
                col += word.chars().count() + 1;
            }
            runs
        })
        .collect();
    Screen { rows, baseline }
}

fn stats(mut v: Vec<f64>) -> String {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let p = |q: f64| v[((v.len() - 1) as f64 * q) as usize];
    format!("p50 {:>6.0} p90 {:>6.0} µs", p(0.5) * 1000.0, p(0.9) * 1000.0)
}

fn save_bmp(path: &str, bgra: &[u8], w: u32, h: u32) {
    let mut f = Vec::new();
    let size = 54 + bgra.len() as u32;
    f.extend_from_slice(b"BM");
    f.extend_from_slice(&size.to_le_bytes());
    f.extend_from_slice(&[0; 4]);
    f.extend_from_slice(&54u32.to_le_bytes());
    f.extend_from_slice(&40u32.to_le_bytes());
    f.extend_from_slice(&(w as i32).to_le_bytes());
    f.extend_from_slice(&(-(h as i32)).to_le_bytes());
    f.extend_from_slice(&1u16.to_le_bytes());
    f.extend_from_slice(&32u16.to_le_bytes());
    f.extend_from_slice(&[0; 24]);
    f.extend_from_slice(bgra);
    std::fs::write(path, f).unwrap();
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let lib = args.first().map_or("d2d", |s| s.as_str());
    let gap: f64 = args.get(1).map_or(9.0, |s| s.parse().unwrap());
    let dense = args.get(2).is_some_and(|s| s == "dense");
    let fonts = d2d::Fonts::new();
    let screen = screen(&|c| fonts.glyph(c), fonts.baseline(), dense);
    let t = Instant::now();
    let mut l: Box<dyn Lib> = match lib {
        "d2d" => Box::new(d2d::D2d::new(&fonts)),
        "skia" => Box::new(skia_lib::Skia::new()),
        "vello" => Box::new(vello_lib::Vello::new(false)),
        "vello-vk" => Box::new(vello_lib::Vello::new(true)),
        other => panic!("unknown lib {other}"),
    };
    let setup = t.elapsed();
    let mut out = format!("{lib:<9} {} gap {gap} ms, setup {:.0} ms:", if dense { "dense" } else { "code " }, setup.as_secs_f64() * 1000.0);
    for (name, what) in [("full", Draw::Full), ("row", Draw::Row(ROWS / 2))] {
        let mut times = Vec::new();
        for i in 0..230 {
            let until = Instant::now() + Duration::from_secs_f64(gap / 1000.0);
            while Instant::now() < until {}
            let t = Instant::now();
            l.draw(&screen, what);
            l.wait();
            if i >= 30 {
                times.push(t.elapsed().as_secs_f64() * 1000.0);
            }
        }
        out += &format!("  {name} {}", stats(times));
    }
    println!("{out}");
    l.draw(&screen, Draw::Full);
    l.wait();
    let crop = l.crop();
    save_bmp(&format!("{lib}.bmp"), &crop, CROP.0, CROP.1);
}
