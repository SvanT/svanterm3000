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
    longest_batch: Duration,
    biggest_batch: usize,
    batch_bytes: usize,
    max_waiting: usize,
    span: Option<(Instant, Instant)>,
    draw: Duration,
    stages: Option<crate::render::Stats>,
    // Wall-clock (Unix ms) timeline for connection tests: each chunk with a
    // ',' and each reconnect message, to line up with a test script's times.
    marks: Vec<(u128, String)>,
}

fn unix_ms() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0)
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

// Something the drop tests time (control mode's connection events).
pub fn mark(what: String) {
    T.with(|t| t.borrow_mut().marks.push((unix_ms(), what)));
}

pub fn key() {
    mark(format!("input-qpc {}", crate::presentlog::now()));
    T.with(|t| t.borrow_mut().keys.push((Instant::now(), None, None)));
}

pub fn batch(waiting: usize, took: Duration) {
    T.with(|t| {
        let mut t = t.borrow_mut();
        t.longest_batch = t.longest_batch.max(took);
        t.biggest_batch = t.biggest_batch.max(t.batch_bytes);
        t.batch_bytes = 0;
        t.max_waiting = t.max_waiting.max(waiting);
    });
}

// A chunk of output: does it carry the last key's echo? A ',' that no key
// asked for (a test script printing them) is timed from its arrival. The
// app's own yellow messages (reconnecting) are marked as such instead.
pub fn output(chunk: &[u8]) {
    if let Some(i) = chunk.windows(5).position(|w| w == b"\x1b[33m") {
        let text = String::from_utf8_lossy(&chunk[i + 5..]);
        let text = text.split('\x1b').next().unwrap_or("").to_string();
        T.with(|t| t.borrow_mut().marks.push((unix_ms(), format!("message {text}"))));
        return;
    }
    tick(chunk);
}

pub fn tick(chunk: &[u8]) {
    if chunk.contains(&b',') {
        crate::presentlog::mark("arrived");
        T.with(|t| t.borrow_mut().marks.push((unix_ms(), "tick".into())));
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

#[test]
fn control_echo_only_counts_pane_output() {
    use crate::panes::Panes;
    let mut c = crate::tmux::Client::new(0, 80, 24, (8, 16), std::rc::Rc::new(|_| {}));
    key();
    c.feed(b"%begin 1 1 0\ntext,with,commas\n%end 1 1 0\n%extended-output %1 0 : ,");
    T.with(|t| assert!(t.borrow().keys.last().unwrap().1.is_none()));
    c.feed(b"\n");
    T.with(|t| assert!(t.borrow().keys.last().unwrap().1.is_some()));
}

pub fn parsed(bytes: usize, took: Duration) {
    let now = Instant::now();
    T.with(|t| {
        let mut t = t.borrow_mut();
        t.bytes += bytes as u64;
        t.batch_bytes += bytes;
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
        out.push_str(&format!("# max waiting at dispatch {} events, largest batch {} bytes, longest batch {} us\n",
            t.max_waiting, t.biggest_batch, t.longest_batch.as_micros()));
        if let Some(s) = t.stages {
            out.push_str(&format!("# render stages since start: {s:?}\n"));
        }
        for (ms, what) in &t.marks {
            out.push_str(&format!("# mark {ms} {what}\n"));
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
