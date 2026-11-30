// Box drawing (U+2500-257F), block elements (U+2580-259F) and braille
// (U+2800-28FF) drawn from geometry instead of the font, as xterm.js (the
// old app) does: lines join across cells with no gaps and every font gets
// the same shapes. Shapes, line positions and widths follow xterm.js's
// CustomGlyphDefinitions and CustomGlyphRasterizer (MIT): light lines are
// 1 CSS px wide, heavy 3, centred on half pixels, antialiased like canvas.

pub fn is_custom(cp: u32) -> bool {
    (0x2500..=0x259F).contains(&cp) || (0x2800..=0x28FF).contains(&cp)
}

/// The shades (░▒▓) are pixel patterns that must line up across cells, so
/// their masks depend on the cell's pixel parity (`variant`).
pub fn is_shade(cp: u32) -> bool {
    (0x2591..=0x2593).contains(&cp)
}

#[derive(Clone, Copy)]
enum Cmd {
    M(f32, f32),
    L(f32, f32),
    C(f32, f32, f32, f32, f32, f32),
}
use Cmd::*;

enum Shape {
    // A stroked segment from a to b: a rectangle around it, extended by
    // `ext_a`/`ext_b` past its ends (half the width at a join, 0 at a free
    // end, as canvas's butt caps and miter joins give).
    Seg { a: (f32, f32), u: (f32, f32), len: f32, half: f32, ext_a: f32, ext_b: f32 },
    Rect(f32, f32, f32, f32),
    Circle(f32, f32, f32),
}

impl Shape {
    fn contains(&self, x: f32, y: f32) -> bool {
        match *self {
            Shape::Seg { a, u, len, half, ext_a, ext_b } => {
                let (vx, vy) = (x - a.0, y - a.1);
                let t = vx * u.0 + vy * u.1;
                let n = (vx * u.1 - vy * u.0).abs();
                t >= -ext_a && t <= len + ext_b && n <= half
            }
            Shape::Rect(x0, y0, x1, y1) => x >= x0 && x < x1 && y >= y0 && y < y1,
            Shape::Circle(cx, cy, r) => (x - cx) * (x - cx) + (y - cy) * (y - cy) <= r * r,
        }
    }
}

struct Canvas {
    w: f32,
    h: f32,
    scale: f32,
    shapes: Vec<Shape>,
}

impl Canvas {
    // xterm.js translateArgs: cell fraction to pixels, rounded to the
    // nearest half pixel (crisp 1px lines at 100%), clamped to the cell.
    fn snap(v: f32, size: f32) -> f32 {
        let r = v * size;
        if r == 0.0 { 0.0 } else { ((r + 1.0).floor() - 0.5).clamp(0.0, size) }
    }

    /// Stroke a path given in cell fractions, `weight` CSS px wide.
    fn stroke(&mut self, path: &[Cmd], weight: f32) {
        let half = self.scale * weight / 2.0;
        let p = |x: f32, y: f32| (Self::snap(x, self.w), Self::snap(y, self.h));
        let mut subpaths: Vec<Vec<(f32, f32)>> = Vec::new();
        for &cmd in path {
            match cmd {
                M(x, y) => subpaths.push(vec![p(x, y)]),
                L(x, y) => subpaths.last_mut().unwrap().push(p(x, y)),
                C(x1, y1, x2, y2, x, y) => {
                    let sp = subpaths.last_mut().unwrap();
                    let p0 = *sp.last().unwrap();
                    let (p1, p2, p3) = (p(x1, y1), p(x2, y2), p(x, y));
                    for i in 1..=16 {
                        let t = i as f32 / 16.0;
                        let mt = 1.0 - t;
                        let b = |a: f32, b: f32, c: f32, d: f32| mt * mt * mt * a + 3.0 * mt * mt * t * b + 3.0 * mt * t * t * c + t * t * t * d;
                        sp.push((b(p0.0, p1.0, p2.0, p3.0), b(p0.1, p1.1, p2.1, p3.1)));
                    }
                }
            }
        }
        for sp in subpaths {
            let n = sp.len();
            for i in 1..n {
                let (a, b) = (sp[i - 1], sp[i]);
                let (dx, dy) = (b.0 - a.0, b.1 - a.1);
                let len = (dx * dx + dy * dy).sqrt();
                if len < 1e-4 {
                    continue;
                }
                let ext_a = if i > 1 { half } else { 0.0 };
                let ext_b = if i < n - 1 { half } else { 0.0 };
                self.shapes.push(Shape::Seg { a, u: (dx / len, dy / len), len, half, ext_a, ext_b });
            }
        }
    }

    /// Fill rectangles given in eighths of the cell.
    fn eighths(&mut self, rects: &[(u8, u8, u8, u8)]) {
        for &(x, y, w, h) in rects {
            let (ex, ey) = (self.w / 8.0, self.h / 8.0);
            self.shapes.push(Shape::Rect(x as f32 * ex, y as f32 * ey, (x + w) as f32 * ex, (y + h) as f32 * ey));
        }
    }

    // Coverage from 8x8 samples per pixel: exact for the half-pixel line
    // edges and the eighths used here, close for arcs and dots.
    fn rasterize(&self) -> Vec<u8> {
        let (w, h) = (self.w as usize, self.h as usize);
        let mut mask = vec![0u8; w * h];
        for py in 0..h {
            for px in 0..w {
                let mut hits = 0u32;
                for sy in 0..8 {
                    for sx in 0..8 {
                        let (x, y) = (px as f32 + (sx as f32 + 0.5) / 8.0, py as f32 + (sy as f32 + 0.5) / 8.0);
                        if self.shapes.iter().any(|s| s.contains(x, y)) {
                            hits += 1;
                        }
                    }
                }
                mask[py * w + px] = ((hits * 255 + 32) / 64) as u8;
            }
        }
        mask
    }
}

// Arms of the light/heavy box components (up, right, down, left):
// 0 none, 1 light, 2 heavy.
fn arms(cp: u32) -> Option<[u8; 4]> {
    const BOX: [[u8; 4]; 0x4C - 0x0C] = [
        [0, 1, 1, 0], [0, 2, 1, 0], [0, 1, 2, 0], [0, 2, 2, 0], // ┌┍┎┏
        [0, 0, 1, 1], [0, 0, 1, 2], [0, 0, 2, 1], [0, 0, 2, 2], // ┐┑┒┓
        [1, 1, 0, 0], [1, 2, 0, 0], [2, 1, 0, 0], [2, 2, 0, 0], // └┕┖┗
        [1, 0, 0, 1], [1, 0, 0, 2], [2, 0, 0, 1], [2, 0, 0, 2], // ┘┙┚┛
        [1, 1, 1, 0], [1, 2, 1, 0], [2, 1, 1, 0], [1, 1, 2, 0], // ├┝┞┟
        [2, 1, 2, 0], [2, 2, 1, 0], [1, 2, 2, 0], [2, 2, 2, 0], // ┠┡┢┣
        [1, 0, 1, 1], [1, 0, 1, 2], [2, 0, 1, 1], [1, 0, 2, 1], // ┤┥┦┧
        [2, 0, 2, 1], [2, 0, 1, 2], [1, 0, 2, 2], [2, 0, 2, 2], // ┨┩┪┫
        [0, 1, 1, 1], [0, 1, 1, 2], [0, 2, 1, 1], [0, 2, 1, 2], // ┬┭┮┯
        [0, 1, 2, 1], [0, 1, 2, 2], [0, 2, 2, 1], [0, 2, 2, 2], // ┰┱┲┳
        [1, 1, 0, 1], [1, 1, 0, 2], [1, 2, 0, 1], [1, 2, 0, 2], // ┴┵┶┷
        [2, 1, 0, 1], [2, 1, 0, 2], [2, 2, 0, 1], [2, 2, 0, 2], // ┸┹┺┻
        [1, 1, 1, 1], [1, 1, 1, 2], [1, 2, 1, 1], [1, 2, 1, 2], // ┼┽┾┿
        [2, 1, 1, 1], [1, 1, 2, 1], [2, 1, 2, 1], [2, 1, 1, 2], // ╀╁╂╃
        [2, 2, 1, 1], [1, 1, 2, 2], [1, 2, 2, 1], [2, 2, 1, 2], // ╄╅╆╇
        [1, 2, 2, 2], [2, 1, 2, 2], [2, 2, 2, 1], [2, 2, 2, 2], // ╈╉╊╋
    ];
    Some(match cp {
        0x2500 => [0, 1, 0, 1],
        0x2501 => [0, 2, 0, 2],
        0x2502 => [1, 0, 1, 0],
        0x2503 => [2, 0, 2, 0],
        0x250C..=0x254B => BOX[(cp - 0x250C) as usize],
        0x2574 => [0, 0, 0, 1],
        0x2575 => [1, 0, 0, 0],
        0x2576 => [0, 1, 0, 0],
        0x2577 => [0, 0, 1, 0],
        0x2578 => [0, 0, 0, 2],
        0x2579 => [2, 0, 0, 0],
        0x257A => [0, 2, 0, 0],
        0x257B => [0, 0, 2, 0],
        0x257C => [0, 2, 0, 1],
        0x257D => [1, 0, 2, 0],
        0x257E => [0, 1, 0, 2],
        0x257F => [2, 0, 1, 0],
        _ => return None,
    })
}

// The arms of one weight as xterm.js draws them: a straight line for each
// opposite pair, a corner polyline (mitred) for two perpendicular arms, and
// a line from the centre for a lone arm.
fn arms_path(arms: [u8; 4], weight: u8) -> Vec<Cmd> {
    const END: [(f32, f32); 4] = [(0.5, 0.0), (1.0, 0.5), (0.5, 1.0), (0.0, 0.5)];
    let has = |i: usize| arms[i] == weight;
    let mut path = Vec::new();
    let mut rest = Vec::new();
    for (a, b) in [(0, 2), (1, 3)] {
        if has(a) && has(b) {
            path.extend([M(END[a].0, END[a].1), L(END[b].0, END[b].1)]);
        } else {
            rest.extend([a, b].into_iter().filter(|&i| has(i)));
        }
    }
    if rest.len() == 2 && path.is_empty() {
        let (a, b) = (END[rest[0]], END[rest[1]]);
        path.extend([M(a.0, a.1), L(0.5, 0.5), L(b.0, b.1)]);
    } else {
        for i in rest {
            path.extend([M(0.5, 0.5), L(END[i].0, END[i].1)]);
        }
    }
    path
}

fn dashes(n: usize, vertical: bool) -> Vec<Cmd> {
    // xterm.js's dash layouts: (start, length) of each dash along the cell.
    let spans: &[(f32, f32)] = match n {
        2 => &[(0.1, 0.3), (0.6, 0.3)],
        3 => &[(0.0667, 0.2), (0.4, 0.2), (0.7333, 0.2)],
        _ => &[(0.05, 0.15), (0.3, 0.15), (0.55, 0.15), (0.8, 0.15)],
    };
    let mut path = Vec::new();
    for &(s, l) in spans {
        if vertical {
            path.extend([M(0.5, s), L(0.5, s + l)]);
        } else {
            path.extend([M(s, 0.5), L(s + l, 0.5)]);
        }
    }
    path
}

// Double-line components (U+2550-256C), xterm.js's paths: the two lines sit
// xp of the cell's width either side of the centre (yp is the same distance
// vertically, in fractions of the height).
fn double(cp: u32, xp: f32, yp: f32) -> Vec<Cmd> {
    let (l, r, t, b) = (0.5 - xp, 0.5 + xp, 0.5 - yp, 0.5 + yp);
    match cp {
        0x2550 => vec![M(0.0, t), L(1.0, t), M(0.0, b), L(1.0, b)],
        0x2551 => vec![M(l, 0.0), L(l, 1.0), M(r, 0.0), L(r, 1.0)],
        0x2552 => vec![M(0.5, 1.0), L(0.5, t), L(1.0, t), M(0.5, b), L(1.0, b)],
        0x2553 => vec![M(l, 1.0), L(l, 0.5), L(1.0, 0.5), M(r, 0.5), L(r, 1.0)],
        0x2554 => vec![M(1.0, t), L(l, t), L(l, 1.0), M(1.0, b), L(r, b), L(r, 1.0)],
        0x2555 => vec![M(0.0, t), L(0.5, t), L(0.5, 1.0), M(0.0, b), L(0.5, b)],
        0x2556 => vec![M(r, 1.0), L(r, 0.5), L(0.0, 0.5), M(l, 0.5), L(l, 1.0)],
        0x2557 => vec![M(0.0, b), L(l, b), L(l, 1.0), M(0.0, t), L(r, t), L(r, 1.0)],
        0x2558 => vec![M(0.5, 0.0), L(0.5, b), L(1.0, b), M(0.5, t), L(1.0, t)],
        0x2559 => vec![M(1.0, 0.5), L(l, 0.5), L(l, 0.0), M(r, 0.5), L(r, 0.0)],
        0x255A => vec![M(1.0, t), L(r, t), L(r, 0.0), M(1.0, b), L(l, b), L(l, 0.0)],
        0x255B => vec![M(0.0, b), L(0.5, b), L(0.5, 0.0), M(0.0, t), L(0.5, t)],
        0x255C => vec![M(0.0, 0.5), L(r, 0.5), L(r, 0.0), M(l, 0.5), L(l, 0.0)],
        0x255D => vec![M(0.0, t), L(l, t), L(l, 0.0), M(0.0, b), L(r, b), L(r, 0.0)],
        0x255E => vec![M(0.5, 0.0), L(0.5, 1.0), M(0.5, t), L(1.0, t), M(0.5, b), L(1.0, b)],
        0x255F => vec![M(l, 0.0), L(l, 1.0), M(r, 0.0), L(r, 1.0), M(r, 0.5), L(1.0, 0.5)],
        0x2560 => vec![M(l, 0.0), L(l, 1.0), M(1.0, b), L(r, b), L(r, 1.0), M(1.0, t), L(r, t), L(r, 0.0)],
        0x2561 => vec![M(0.5, 0.0), L(0.5, 1.0), M(0.0, t), L(0.5, t), M(0.0, b), L(0.5, b)],
        0x2562 => vec![M(0.0, 0.5), L(l, 0.5), M(l, 0.0), L(l, 1.0), M(r, 0.0), L(r, 1.0)],
        0x2563 => vec![M(r, 0.0), L(r, 1.0), M(0.0, b), L(l, b), L(l, 1.0), M(0.0, t), L(l, t), L(l, 0.0)],
        0x2564 => vec![M(0.0, t), L(1.0, t), M(0.0, b), L(1.0, b), M(0.5, b), L(0.5, 1.0)],
        0x2565 => vec![M(0.0, 0.5), L(1.0, 0.5), M(l, 0.5), L(l, 1.0), M(r, 0.5), L(r, 1.0)],
        0x2566 => vec![M(0.0, t), L(1.0, t), M(0.0, b), L(l, b), L(l, 1.0), M(1.0, b), L(r, b), L(r, 1.0)],
        0x2567 => vec![M(0.5, 0.0), L(0.5, t), M(0.0, t), L(1.0, t), M(0.0, b), L(1.0, b)],
        0x2568 => vec![M(0.0, 0.5), L(1.0, 0.5), M(l, 0.5), L(l, 0.0), M(r, 0.5), L(r, 0.0)],
        0x2569 => vec![M(0.0, b), L(1.0, b), M(0.0, t), L(l, t), L(l, 0.0), M(1.0, t), L(r, t), L(r, 0.0)],
        0x256A => vec![M(0.5, 0.0), L(0.5, 1.0), M(0.0, t), L(1.0, t), M(0.0, b), L(1.0, b)],
        0x256B => vec![M(0.0, 0.5), L(1.0, 0.5), M(l, 0.0), L(l, 1.0), M(r, 0.0), L(r, 1.0)],
        _ => vec![
            M(0.0, b), L(l, b), L(l, 1.0), M(1.0, b), L(r, b), L(r, 1.0),
            M(0.0, t), L(l, t), L(l, 0.0), M(1.0, t), L(r, t), L(r, 0.0),
        ], // ╬
    }
}

// Block elements as rectangles in eighths: (x, y, w, h).
fn blocks(cp: u32) -> &'static [(u8, u8, u8, u8)] {
    match cp {
        0x2580 => &[(0, 0, 8, 4)],
        0x2581 => &[(0, 7, 8, 1)],
        0x2582 => &[(0, 6, 8, 2)],
        0x2583 => &[(0, 5, 8, 3)],
        0x2584 => &[(0, 4, 8, 4)],
        0x2585 => &[(0, 3, 8, 5)],
        0x2586 => &[(0, 2, 8, 6)],
        0x2587 => &[(0, 1, 8, 7)],
        0x2588 => &[(0, 0, 8, 8)],
        0x2589 => &[(0, 0, 7, 8)],
        0x258A => &[(0, 0, 6, 8)],
        0x258B => &[(0, 0, 5, 8)],
        0x258C => &[(0, 0, 4, 8)],
        0x258D => &[(0, 0, 3, 8)],
        0x258E => &[(0, 0, 2, 8)],
        0x258F => &[(0, 0, 1, 8)],
        0x2590 => &[(4, 0, 4, 8)],
        0x2594 => &[(0, 0, 8, 1)],
        0x2595 => &[(7, 0, 1, 8)],
        0x2596 => &[(0, 4, 4, 4)],
        0x2597 => &[(4, 4, 4, 4)],
        0x2598 => &[(0, 0, 4, 4)],
        0x2599 => &[(0, 0, 4, 8), (0, 4, 8, 4)],
        0x259A => &[(0, 0, 4, 4), (4, 4, 4, 4)],
        0x259B => &[(0, 0, 4, 8), (4, 0, 4, 4)],
        0x259C => &[(0, 0, 8, 4), (4, 0, 4, 8)],
        0x259D => &[(4, 0, 4, 4)],
        0x259E => &[(4, 0, 4, 4), (0, 4, 4, 4)],
        0x259F => &[(4, 0, 4, 8), (0, 4, 8, 4)],
        _ => &[],
    }
}

/// The coverage mask (w x h, one byte per pixel) for a custom glyph.
/// `scale` is the display's scale (1.0 at 96 DPI); `variant` is the cell's
/// pixel parity, bit 0 for x and bit 1 for y (shades only).
pub fn mask(cp: u32, w: i32, h: i32, scale: f32, variant: u8) -> Vec<u8> {
    if is_shade(cp) {
        // xterm.js's 2x2 pixel patterns, kept in phase across cells.
        let pattern: [[u8; 2]; 2] = match cp {
            0x2591 => [[1, 0], [0, 0]],
            0x2592 => [[1, 0], [0, 1]],
            _ => [[1, 1], [1, 0]],
        };
        let (dx, dy) = ((variant & 1) as usize, (variant >> 1 & 1) as usize);
        let mut mask = vec![0u8; (w * h) as usize];
        for y in 0..h as usize {
            for x in 0..w as usize {
                mask[y * w as usize + x] = pattern[(y + dy) % 2][(x + dx) % 2] * 255;
            }
        }
        return mask;
    }
    let mut c = Canvas { w: w as f32, h: h as f32, scale, shapes: Vec::new() };
    // xterm.js's spacing for double lines and arcs.
    let xp = 0.15;
    let yp = 0.15 / c.h * c.w;
    match cp {
        0x2800..=0x28FF => {
            // Dots: columns at 2/8 and 6/8 of the width, four rows in the
            // middle 80% of the height.
            const DOTS: [(f32, f32); 8] = [(1.0, 0.0), (1.0, 2.0), (1.0, 4.0), (5.0, 0.0), (5.0, 2.0), (5.0, 4.0), (1.0, 6.0), (5.0, 6.0)];
            let xe = c.w / 8.0;
            let ye = c.h * 0.8 / 8.0;
            let r = xe.min(ye);
            for (bit, &(x, y)) in DOTS.iter().enumerate() {
                if cp & (1 << bit) != 0 {
                    c.shapes.push(Shape::Circle((x + 1.0) * xe, c.h * 0.1 + (y + 1.0) * ye, r));
                }
            }
        }
        0x2580..=0x259F => c.eighths(blocks(cp)),
        0x2504..=0x250B | 0x254C..=0x254F => {
            let (n, vertical) = match cp {
                0x2504 | 0x2505 => (3, false),
                0x2506 | 0x2507 => (3, true),
                0x2508 | 0x2509 => (4, false),
                0x250A | 0x250B => (4, true),
                0x254C | 0x254D => (2, false),
                _ => (2, true),
            };
            c.stroke(&dashes(n, vertical), if cp % 2 == 0 { 1.0 } else { 3.0 });
        }
        0x2550..=0x256C => c.stroke(&double(cp, xp, yp), 1.0),
        0x256D..=0x2570 => {
            // Rounded corners: down or up from the edge, then a curve into
            // the horizontal arm.
            let k = yp / 0.15 * 0.5;
            let (ey, y0) = if cp <= 0x256E { (1.0, 0.5 + k) } else { (0.0, 0.5 - k) };
            let ex = if cp == 0x256D || cp == 0x2570 { 1.0 } else { 0.0 };
            c.stroke(&[M(0.5, ey), L(0.5, y0), C(0.5, y0, 0.5, 0.5, ex, 0.5)], 1.0);
        }
        0x2571 => c.stroke(&[M(1.0, 0.0), L(0.0, 1.0)], 1.0),
        0x2572 => c.stroke(&[M(0.0, 0.0), L(1.0, 1.0)], 1.0),
        0x2573 => c.stroke(&[M(1.0, 0.0), L(0.0, 1.0), M(0.0, 0.0), L(1.0, 1.0)], 1.0),
        _ => {
            if let Some(a) = arms(cp) {
                c.stroke(&arms_path(a, 1), 1.0);
                c.stroke(&arms_path(a, 2), 3.0);
            }
        }
    }
    c.rasterize()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(mask: &[u8], w: usize, x: usize) -> Vec<u8> {
        mask.iter().skip(x).step_by(w).copied().collect()
    }

    #[test]
    fn light_vertical_line_matches_xterm_at_150_percent() {
        // 13 px wide cell: the line is centred on x = 6.5, 1.5 px wide, so
        // it covers [5.75, 7.25]: a quarter, a full and a quarter pixel.
        let m = mask(0x2502, 13, 27, 1.5, 0);
        assert!(column(&m, 13, 5).iter().all(|&v| v == 64));
        assert!(column(&m, 13, 6).iter().all(|&v| v == 255));
        assert!(column(&m, 13, 7).iter().all(|&v| v == 64));
        assert!(column(&m, 13, 4).iter().all(|&v| v == 0));
    }

    #[test]
    fn light_line_is_one_crisp_pixel_at_100_percent() {
        let m = mask(0x2500, 9, 18, 1.0, 0);
        let row = |y: usize| &m[y * 9..y * 9 + 9];
        assert!(row(9).iter().all(|&v| v == 255));
        assert!(row(8).iter().chain(row(10)).all(|&v| v == 0));
    }

    #[test]
    fn corner_reaches_the_cell_edges() {
        // ┌: right arm to the right edge, down arm to the bottom edge, with a
        // filled (mitred) corner.
        let m = mask(0x250C, 13, 27, 1.5, 0);
        assert_eq!(m[13 * 13 + 12], 255);
        assert_eq!(m[26 * 13 + 6], 255);
        assert_eq!(m[13 * 13 + 6], 255);
        assert_eq!(m[13 * 13 + 2], 0); // no left arm
    }

    #[test]
    fn blocks_and_shades() {
        let full = mask(0x2588, 13, 27, 1.5, 0);
        assert!(full.iter().all(|&v| v == 255));
        let upper = mask(0x2580, 13, 27, 1.5, 0);
        assert_eq!(upper[0], 255);
        assert_eq!(upper[13 * 13], 128); // the half block ends mid-row 13
        assert_eq!(upper[14 * 13], 0);
        let a = mask(0x2592, 13, 27, 1.5, 0);
        let b = mask(0x2592, 13, 27, 1.5, 1);
        assert_ne!(a[0], b[0]); // shifted by one pixel for odd cells
    }
}
