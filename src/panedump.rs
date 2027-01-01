#![allow(non_upper_case_globals)]
// Bench builds: every shown pane's screen as JSON, for tools/ctlcheck to
// compare with tmux's own copy of it (capture-pane). Written when the
// window gets WM_APP_DUMP_PANES, to the file SVPANEDUMP names (through a
// temporary file, so a reader never sees half of one).
use crate::ghostty::bindings::*;
use serde_json::{Value, json};
use std::ffi::c_void;

pub fn write(app: &crate::App, path: &str) {
    let panes = app.panes.as_ref();
    let out = panes.shown().into_iter().filter_map(|id| {
        let place = panes.pane_rect(id)?;
        let mut p = pane(id, panes.term(id)?);
        p["title"] = json!(panes.pane_title(id));
        p["shape"] = json!(panes.cursor_shape(id));
        p["first_link"] = json!(panes.term(id)?.link_at(0, 0, place.w));
        p["active"] = json!(panes.active_pane() == Some(id));
        if panes.active_pane() == Some(id) && let Some(status) = panes.status_line() {
            p["status"] = json!(status);
        }
        p["copy"] = json!(panes.in_copy(id));
        p["selection"] = json!(panes.term(id)?.selection_text());
        p["scrolled"] = json!(panes.term(id)?.scrolled().0);
        p["left"] = json!(place.x);
        p["top"] = json!(place.y);
        p["grid"] = json!([app.cols, app.rows]);
        p["cell"] = json!([app.fonts.cell_w, app.fonts.cell_h]);
        p["display"] = json!([app.renderer.w, app.renderer.h, app.fonts.dpi, app.frame.as_secs_f64().recip().round() as u32]);
        p["view"] = json!([place.view.x, place.view.y, place.view.w, place.view.h]);
        Some(p)
    }).collect();
    let tmp = format!("{path}.tmp");
    if std::fs::write(&tmp, Value::Array(out).to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

/// --bench-vt <input> <cols>x<rows> <out>: a file's bytes into a pane's
/// terminal (made as control mode makes them), its screen to <out> as
/// above (pane 0). For tools/ctlcheck --bisect: tmux and libghostty-vt
/// given the same bytes, no window or connection in between.
pub fn replay(input: &str, size: &str, out: &str) {
    let data = std::fs::read(input).unwrap_or_default();
    let (cols, rows) = size.split_once('x').map(|(c, r)| (c.parse().unwrap_or(80), r.parse().unwrap_or(24))).unwrap_or((80, 24));
    let mut t = crate::ghostty::Terminal::new(
        cols,
        rows,
        crate::ghostty::Effects {
            reply: Box::new(|_| {}),
            clipboard_write: Box::new(|_| {}),
            clipboard_read: Box::new(|| None),
            render_hold: Box::new(|_| {}),
            title_changed: Box::new(|| {}),
        },
    );
    t.write(&data);
    let _ = std::fs::write(out, Value::Array(vec![pane(0, &t)]).to_string());
}

fn pane(id: u32, t: &crate::ghostty::Terminal) -> Value {
    let (w, h) = t.size();
    let (cx, cy) = t.cursor();
    let rows: Vec<Value> = (0..h).map(|y| Value::Array((0..w).map(|x| cell(t.raw(), x, y)).collect())).collect();
    let modes: Vec<_> = [1, 6, 7, 25, 1000, 1002, 1003, 1004, 1005, 1006, 1015, 1016, 2004]
        .into_iter().filter(|&m| t.mode(m)).collect();
    let colors = [GhosttyTerminalData_GHOSTTY_TERMINAL_DATA_COLOR_FOREGROUND,
                  GhosttyTerminalData_GHOSTTY_TERMINAL_DATA_COLOR_BACKGROUND,
                  GhosttyTerminalData_GHOSTTY_TERMINAL_DATA_COLOR_CURSOR].map(|key| {
        let mut c = GhosttyColorRgb { r: 0, g: 0, b: 0 };
        let result = unsafe { ghostty_terminal_get(t.raw(), key, &mut c as *mut _ as *mut c_void) };
        (result == GhosttyResult_GHOSTTY_SUCCESS).then(|| format!("#{:02x}{:02x}{:02x}", c.r, c.g, c.b))
    });
    json!({ "id": id, "w": w, "h": h, "cursor": [cx, cy], "alt": t.alt_screen(), "modes": modes, "colors": colors, "rows": rows })
}

/// [text, style]: text "" for the right half of a wide character and for
/// the last column left over when one didn't fit there (tmux leaves that
/// cell empty; libghostty-vt gives it the pen of the time); style "" for
/// the default, else tmux-like words (see style()).
fn cell(term: GhosttyTerminal, x: u16, y: u16) -> Value {
    unsafe {
        let point = GhosttyPoint { tag: GhosttyPointTag_GHOSTTY_POINT_TAG_ACTIVE, value: GhosttyPointValue { coordinate: GhosttyPointCoordinate { x, y: y as u32 } } };
        let mut r: GhosttyGridRef = std::mem::zeroed();
        if ghostty_terminal_grid_ref(term, point, &mut r) != GhosttyResult_GHOSTTY_SUCCESS {
            return json!(["?", ""]);
        }
        let mut cell: GhosttyCell = 0;
        ghostty_grid_ref_cell(&r, &mut cell);
        let get = |what: GhosttyCellData, out: *mut c_void| ghostty_cell_get(cell, what, out);
        let mut wide: GhosttyCellWide = 0;
        get(GhosttyCellData_GHOSTTY_CELL_DATA_WIDE, &mut wide as *mut _ as *mut c_void);
        let mut tag: GhosttyCellContentTag = 0;
        get(GhosttyCellData_GHOSTTY_CELL_DATA_CONTENT_TAG, &mut tag as *mut _ as *mut c_void);
        let mut st: GhosttyStyle = std::mem::zeroed();
        ghostty_style_default(&mut st);
        ghostty_grid_ref_style(&r, &mut st);
        let mut bg_only = None;
        let text = if wide == GhosttyCellWide_GHOSTTY_CELL_WIDE_SPACER_TAIL || wide == GhosttyCellWide_GHOSTTY_CELL_WIDE_SPACER_HEAD {
            String::new()
        } else if tag == GhosttyCellContentTag_GHOSTTY_CELL_CONTENT_CODEPOINT_GRAPHEME {
            let mut text = String::new();
            crate::ghostty::read_grapheme(&r, &mut text);
            text
        } else if tag == GhosttyCellContentTag_GHOSTTY_CELL_CONTENT_BG_COLOR_PALETTE {
            let mut p: GhosttyColorPaletteIndex = 0;
            get(GhosttyCellData_GHOSTTY_CELL_DATA_COLOR_PALETTE, &mut p as *mut _ as *mut c_void);
            bg_only = Some(format!("p{p}"));
            " ".into()
        } else if tag == GhosttyCellContentTag_GHOSTTY_CELL_CONTENT_BG_COLOR_RGB {
            let mut c: GhosttyColorRgb = std::mem::zeroed();
            get(GhosttyCellData_GHOSTTY_CELL_DATA_COLOR_RGB, &mut c as *mut _ as *mut c_void);
            bg_only = Some(format!("#{:02x}{:02x}{:02x}", c.r, c.g, c.b));
            " ".into()
        } else {
            let mut cp: u32 = 0;
            get(GhosttyCellData_GHOSTTY_CELL_DATA_CODEPOINT, &mut cp as *mut _ as *mut c_void);
            char::from_u32(cp).filter(|&c| c != '\0').unwrap_or(' ').to_string()
        };
        json!([text, style(&st, bg_only)])
    }
}

fn color(c: &GhosttyStyleColor) -> Option<String> {
    unsafe {
        match c.tag as i32 {
            GhosttyStyleColorTag_GHOSTTY_STYLE_COLOR_PALETTE => Some(format!("p{}", c.value.palette)),
            GhosttyStyleColorTag_GHOSTTY_STYLE_COLOR_RGB => Some(format!("#{:02x}{:02x}{:02x}", c.value.rgb.r, c.value.rgb.g, c.value.rgb.b)),
            _ => None,
        }
    }
}

/// "fg=p1 bg=#102030 bold italic dim blink reverse hidden strike overline
/// us=N uc=p4", only what's set, in that order.
fn style(st: &GhosttyStyle, bg_only: Option<String>) -> String {
    let mut w: Vec<String> = Vec::new();
    if let Some(c) = color(&st.fg_color) {
        w.push(format!("fg={c}"));
    }
    if let Some(c) = bg_only.or_else(|| color(&st.bg_color)) {
        w.push(format!("bg={c}"));
    }
    for (bit, name) in [(0, "bold"), (1, "italic"), (2, "dim"), (3, "blink"), (4, "reverse"), (5, "hidden"), (6, "strike"), (7, "overline")] {
        if st.flags & (1 << bit) != 0 {
            w.push(name.into());
        }
    }
    let us = (st.flags >> 8) & 7;
    if us != 0 {
        w.push(format!("us={us}"));
    }
    if let Some(c) = color(&st.underline_color) {
        w.push(format!("uc={c}"));
    }
    w.join(" ")
}
