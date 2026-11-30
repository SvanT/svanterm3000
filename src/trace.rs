// Echo timing for latency work, in bench builds only: for each ',' typed
// (the latency probe's key; never in base64, so a flood can't fake it), when
// its echo arrived from the server and when the first draw after that
// happened, plus counts of how draws came about. Written into the folder
// named by SVTRACE when the window closes. Echo times are only right when
// the echo pane spans the window: beside another pane, tmux redraws whole
// rows, old ','s included. Also where the UI thread's time goes: output
// parsed and its parse time, draw time and the renderer's stages.
use std::cell::RefCell;
use std::time::{Duration, Instant};

#[derive(Default)]
struct Trace {
    // Per key: pressed, echo arrived, echo drawn.
    keys: Vec<(Instant, Option<Instant>, Option<Instant>)>,
    counts: [u64; 7],
    // Output parsed (bytes, time), from the first chunk to the last.
    bytes: u64,
    chunks: u64,
    parse: Duration,
    span: Option<(Instant, Instant)>,
    draw: Duration,
    stages: Option<crate::render::Stats>,
}

pub const DRAW: usize = 0;
pub const DRAW_NOW: usize = 1;
pub const DRAW_LATER: usize = 2;
pub const FIRE_HELD: usize = 3;
pub const BATCH_HELD: usize = 4;
pub const BATCH_FREE: usize = 5;
pub const ECHO: usize = 6;
const NAMES: [&str; 7] = ["draws", "drawn at once", "scheduled", "scheduled draws dropped (held)", "output batches ending held", "output batches ending free", "drawn at once as an echo"];

thread_local! {
    static T: RefCell<Trace> = RefCell::new(Trace::default());
}

pub fn count(i: usize) {
    T.with(|t| t.borrow_mut().counts[i] += 1);
}

pub fn key() {
    T.with(|t| t.borrow_mut().keys.push((Instant::now(), None, None)));
}

// A chunk of output: does it carry the last key's echo? A ',' that no key
// asked for (a test script printing them) is timed from its arrival.
pub fn output(chunk: &[u8]) {
    if chunk.contains(&b',') {
        let now = Instant::now();
        T.with(|t| {
            let keys = &mut t.borrow_mut().keys;
            match keys.last_mut() {
                Some(k) if k.1.is_none() => k.1 = Some(now),
                _ => keys.push((now, Some(now), None)),
            }
        });
    }
}

pub fn parsed(bytes: usize, took: Duration) {
    let now = Instant::now();
    T.with(|t| {
        let mut t = t.borrow_mut();
        t.bytes += bytes as u64;
        t.chunks += 1;
        t.parse += took;
        let start = t.span.map_or(now - took, |s| s.0);
        t.span = Some((start, now));
    });
}

pub fn drew(took: Duration, stages: crate::render::Stats) {
    T.with(|t| {
        let mut t = t.borrow_mut();
        t.draw += took;
        t.stages = Some(stages);
    });
}

pub fn drawn() {
    count(DRAW);
    T.with(|t| {
        if let Some(k) = t.borrow_mut().keys.last_mut() {
            if k.1.is_some() {
                k.2.get_or_insert_with(Instant::now);
            }
        }
    });
}

pub fn dump() {
    let Ok(path) = std::env::var("SVTRACE") else { return };
    T.with(|t| {
        let t = t.borrow();
        let mut out = String::new();
        for (i, n) in NAMES.iter().enumerate() {
            out.push_str(&format!("# {n}: {}\n", t.counts[i]));
        }
        if let Some((a, b)) = t.span {
            let secs = b.duration_since(a).as_secs_f64().max(1e-9);
            out.push_str(&format!(
                "# output: {:.1} MB in {} chunks in {:.1} s = {:.1} MB/s; parse {:.0} ms ({:.0}% of the span, {:.0} MB/s while parsing); draw {:.0} ms ({:.0}%)\n",
                t.bytes as f64 / 1e6,
                t.chunks,
                secs,
                t.bytes as f64 / 1e6 / secs,
                t.parse.as_secs_f64() * 1000.0,
                t.parse.as_secs_f64() / secs * 100.0,
                t.bytes as f64 / 1e6 / t.parse.as_secs_f64().max(1e-9),
                t.draw.as_secs_f64() * 1000.0,
                t.draw.as_secs_f64() / secs * 100.0,
            ));
        }
        if let Some(s) = t.stages {
            out.push_str(&format!("# render stages since start: {s:?}\n"));
        }
        out.push_str("# key_to_arrive_ms arrive_to_draw_ms\n");
        for (k, a, d) in &t.keys {
            let ms = |x: Instant, y: Instant| y.duration_since(x).as_secs_f64() * 1000.0;
            match (a, d) {
                (Some(a), Some(d)) => out.push_str(&format!("{:.2} {:.2}\n", ms(*k, *a), ms(*a, *d))),
                (Some(a), None) => out.push_str(&format!("{:.2} -\n", ms(*k, *a))),
                _ => out.push_str("- -\n"),
            }
        }
        // One file per run: <SVTRACE>\<exe's folder>-<pid>.txt.
        let folder = std::env::current_exe().ok().and_then(|e| Some(e.parent()?.file_name()?.to_string_lossy().into_owned())).unwrap_or_default();
        let file = std::path::Path::new(&path).join(format!("{folder}-{}.txt", std::process::id()));
        let _ = std::fs::write(file, out);
    });
}
