//! Adaptive SSH receive windows and pacing for bulk uploads.
use super::Handle;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// The channels' window: how much the server may send before the app grants
/// more. Output beyond what the link holds waits in a queue (sshd, the
/// network) that a keystroke's echo waits behind, so the right window is
/// the link's: its bandwidth times its round trip, plus a little.
///
/// Fixed windows were right for one link only. At home (~60 MB/s, ~4 ms)
/// control mode's echoes beside a flood took up to 360-625 ms with 2 MB and
/// never over 23 ms with 512 KB; on a 12 MB/s link 512 KB gave p50 137 ms
/// and 128 KB 24 ms; at 40 ms round trip 512 KB caps output at ~13 MB/s.
/// Normal mode needs headroom: below 2 MB at home tmux fell behind and
/// dropped output (echo p50 60-127 ms with 512 KB).
///
/// So the window adapts (`tune`): while output flows the app pings the
/// server (its reply queues behind the output already sent, so its round
/// trip is the base one plus the queue an echo would wait in) and counts
/// what arrives meanwhile. Over TARGET_QUEUE of queue: the window becomes
/// bandwidth (the most of the last FLOW_SAMPLES) × (base round trip +
/// TARGET_QUEUE). Under half that, with the window used up: it doubles;
/// with tmux's output late instead (OUTPUT_AGE), it grows up to 1.5 times
/// that. Bounded by the mode's floor and MAX_WINDOW.
///
/// Measured 2026-12-06, control mode, echo beside a base64 flood (p50 /
/// p90 ms, the flood's MB/s), against the old fixed 512 KB, links made
/// with tools/latency/shaper.ps1: home 12 / 17-21, 55-59 MB/s (512 KB:
/// 12 / 13-17, 48); +40 ms 54 / 62, 65-69 MB/s (512 KB: 72-80 / 133-183,
/// 6.3); 12 MB/s 38 / 79 (512 KB: 46-83 / 112-125). A 10 ms target had
/// a worse tail at home (p90 up to 54 ms); 5 ms gives about the best fixed
/// window found for each link (512 KB at home, 128 KB at 12 MB/s).
pub(super) struct Flow {
    window: std::sync::atomic::AtomicU32,
    // Channel data received, every channel.
    bytes: std::sync::atomic::AtomicU64,
    // Bench builds with SVWINDOW: measured (SVFLOWLOG) but kept.
    fixed: bool,
}

impl Flow {
    pub(super) fn new(control: bool) -> Self {
        let start = if control { WINDOW_CONTROL } else { WINDOW };
        // Bench builds: SVWINDOW=<bytes> fixes the window there.
        #[cfg(feature = "bench")]
        let fixed: Option<u32> = std::env::var("SVWINDOW").ok().and_then(|v| v.parse().ok());
        #[cfg(not(feature = "bench"))]
        let fixed: Option<u32> = None;
        Self { window: fixed.unwrap_or(start).into(), bytes: 0.into(), fixed: fixed.is_some() }
    }

    pub(super) fn window(&self) -> u32 {
        self.window.load(Relaxed)
    }

    // Wake the tuner on bulk output, even when it arrives in many small
    // packets. One pending wake is enough. Never block the SSH reader.
    pub(super) fn received(&self, len: usize, activity: &mpsc::Sender<()>) {
        let n = len as u64;
        let before = self.bytes.fetch_add(n, Relaxed);
        if before / PROBE_BYTES != (before + n) / PROBE_BYTES {
            let _ = activity.try_send(());
        }
    }
}

#[test]
fn bulk_output_wakes_tuner_once_across_packets() {
    let flow = Flow::new(true);
    let (tx, mut rx) = mpsc::channel(1);
    let step = PROBE_BYTES as usize;
    flow.received(step - 1, &tx);
    assert!(rx.try_recv().is_err());
    flow.received(1, &tx);
    assert_eq!(rx.try_recv(), Ok(()));
    flow.received(step, &tx);
    flow.received(2 * step, &tx);
    assert_eq!(rx.try_recv(), Ok(()));
    assert!(rx.try_recv().is_err());
    assert_eq!(flow.bytes.load(Relaxed), 4 * step as u64);
    flow.received(step, &tx);
    assert_eq!(rx.try_recv(), Ok(()));
}

/// Normal mode: the starting window and the floor.
const WINDOW: u32 = 2 * 1024 * 1024;
/// Control mode's starting window, and its floor.
const WINDOW_CONTROL: u32 = 256 * 1024;
const MIN_WINDOW: u32 = 64 * 1024;
// Start measuring within half a window, even at the smallest setting.
const PROBE_BYTES: u64 = MIN_WINDOW as u64 / 2;
const MAX_WINDOW: u32 = 16 * 1024 * 1024;
const TARGET_QUEUE: f64 = 0.005;
/// Control mode: the latest output's age in tmux (ms, %extended-output),
/// the most since tune last looked; output this late grows the window.
pub static OUTPUT_AGE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
const GROW_AGE_MS: u32 = 20;
const FLOW_SAMPLES: usize = 16;

fn record_sample<T>(samples: &mut VecDeque<T>, value: T) {
    if samples.len() == FLOW_SAMPLES {
        samples.pop_front();
    }
    samples.push_back(value);
}

// On a slower link a single queued ping can take hundreds of milliseconds.
// Don't keep sizing the window for the old link for 16 such pings.
fn bandwidth(rates: &mut VecDeque<(Instant, f64)>, control: bool, now: Instant, rtt: f64, bytes: u64) -> f64 {
    if control {
        while rates.front().is_some_and(|(at, _)| now.duration_since(*at) >= Duration::from_secs(1)) {
            rates.pop_front();
        }
    }
    if bytes > 0 {
        record_sample(rates, (now, bytes as f64 / rtt));
    }
    rates.iter().map(|&(_, rate)| rate).fold(0.0, f64::max)
}

#[test]
fn control_bandwidth_expires_old_peaks_even_with_few_probes() {
    let mut rates = VecDeque::new();
    let start = Instant::now();
    assert_eq!(bandwidth(&mut rates, true, start, 0.125, 1000), 8000.0);
    assert_eq!(bandwidth(&mut rates, true, start + Duration::from_millis(500), 0.25, 100), 8000.0);
    assert_eq!(bandwidth(&mut rates, true, start + Duration::from_secs(1), 0.25, 0), 400.0);
}

// Keeping the fastest ping forever makes a slower route look permanently
// congested. In control mode the window can shrink enough to drain the queue.
// Direct mode's 2 MiB floor can keep every ping queued on a slow link.
fn base_rtt(recent: &mut VecDeque<f64>, control: bool, base: f64, rtt: f64) -> f64 {
    if !control {
        return base.min(rtt);
    }
    record_sample(recent, rtt);
    recent.iter().copied().fold(rtt, f64::min)
}

#[test]
fn control_rtt_follows_route_changes_but_ignores_short_queues() {
    for control in [true, false] {
        let mut recent = Default::default();
        let mut base = base_rtt(&mut recent, control, f64::INFINITY, 0.004);
        for _ in 1..FLOW_SAMPLES {
            base = base_rtt(&mut recent, control, base, 0.044);
            assert_eq!(base, 0.004);
        }
        base = base_rtt(&mut recent, control, base, 0.060);
        assert_eq!(base, if control { 0.044 } else { 0.004 });
        assert_eq!(base_rtt(&mut recent, control, base, 0.003), 0.003);
    }
}

// Adapt the connection's window while it lasts (see Flow).
pub(super) async fn tune(h: Arc<Handle>, flow: Arc<Flow>, control: bool, mut activity: mpsc::Receiver<()>, up: Arc<Upstream>) {
    let floor = if control { MIN_WINDOW } else { WINDOW };
    let mut base = f64::INFINITY;
    let mut rtts = VecDeque::new();
    let mut rates = VecDeque::new();
    #[cfg(feature = "bench")]
    let log = std::env::var("SVFLOWLOG").ok();
    #[cfg(feature = "bench")]
    let t_start = Instant::now();
    while !h.is_closed() {
        let b0 = flow.bytes.load(Relaxed);
        let t0 = Instant::now();
        if !matches!(tokio::time::timeout(Duration::from_secs(3), h.send_ping()).await, Ok(Ok(()))) {
            tokio::time::sleep(Duration::from_secs(1)).await;
            continue;
        }
        let now = Instant::now();
        let rtt = now.duration_since(t0).as_secs_f64();
        let got = flow.bytes.load(Relaxed) - b0;
        let first = base.is_infinite();
        base = base_rtt(&mut rtts, control, base, rtt);
        up.base_us.store((base * 1e6) as u32, Relaxed);
        let queue = rtt - base;
        let w = flow.window.load(Relaxed);
        let age = OUTPUT_AGE.swap(0, Relaxed);
        // A paused pane or a lull can underestimate the available bandwidth.
        let bandwidth = bandwidth(&mut rates, control, now, rtt, got);
        // The link's worth: full, plus TARGET_QUEUE queued.
        let fits = (bandwidth * (base + TARGET_QUEUE)) as u32;
        let mut next = w;
        if queue > TARGET_QUEUE && got >= w as u64 / 4 {
            next = fits;
        } else if queue < TARGET_QUEUE / 2.0 && got >= w as u64 / 2 {
            // The window is the limit: it was used up.
            next = w.saturating_mul(2);
        } else if queue < TARGET_QUEUE / 2.0 && age >= GROW_AGE_MS {
            // Output waits in tmux while the network holds no queue: maybe
            // the window (a pane paused for being late sends little, so it
            // isn't used up), maybe tmux itself. Grow, but no further than
            // half again what the link has shown it carries (while the
            // window is the limit that's well over twice it).
            next = w.saturating_mul(2).min(fits + fits / 2).max(w);
        }
        let next = if flow.fixed { w } else { next.clamp(floor, MAX_WINDOW) };
        flow.window.store(next, Relaxed);
        #[cfg(feature = "bench")]
        if let Some(path) = &log {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
                let _ = writeln!(f, "{:.3} rtt {:.1} base {:.1} got {} rate {:.1} MB/s age {} window {} -> {}", t_start.elapsed().as_secs_f64(), rtt * 1e3, base * 1e3, got, got as f64 / rtt / 1e6, age, w, next);
            }
        }
        // The first ping can include session setup. Get a second baseline,
        // then let russh handle idle keepalives. Dropping Handler closes
        // the channel, so an idle tuner exits with its connection.
        tokio::time::sleep(Duration::from_millis(20)).await;
        if !first && activity.recv().await.is_none() {
            break;
        }
    }
}

// Each forwarded channel can queue a full SSH window ahead of the next
// keystroke. Share one byte budget across forwards and SFTP, never shells.
// A ping behind a batch tells us when that batch has reached the server.
// Keep several batches in flight so we don't stop for a round trip each time.
pub(super) struct Upstream {
    handle: std::sync::OnceLock<std::sync::Weak<Handle>>,
    permits: tokio::sync::Semaphore,
    pending: AtomicU32,
    window: AtomicU32,
    base_us: AtomicU32,
}

impl Upstream {
    pub(super) fn new() -> Self {
        Self {
            handle: Default::default(),
            permits: tokio::sync::Semaphore::new(WINDOW_CONTROL as usize),
            pending: 0.into(),
            window: WINDOW_CONTROL.into(),
            base_us: 0.into(),
        }
    }

    pub(super) fn attach(&self, handle: &Arc<Handle>) {
        let _ = self.handle.set(Arc::downgrade(handle));
    }

    pub(super) async fn sent(self: &Arc<Self>, n: u32) {
        // Charge after writing. A stalled destination mustn't hold credits
        // while waiting for its own SSH channel to become writable.
        self.permits.acquire_many(n).await.unwrap().forget();
        let w = self.window.load(Relaxed);
        if self.pending.fetch_add(n, Relaxed) + n < (w / 8).clamp(16 * 1024, 128 * 1024) {
            return;
        }
        let bytes = self.pending.swap(0, Relaxed);
        let up = self.clone();
        let start = Instant::now();
        tokio::spawn(async move {
            let rtt = if let Some(h) = up.handle.get().and_then(|h| h.upgrade())
                && matches!(tokio::time::timeout(Duration::from_secs(3), h.send_ping()).await, Ok(Ok(())))
            {
                Some(start.elapsed().as_micros() as u32)
            } else {
                None
            };
            up.release(w, bytes, rtt);
        });
        // Let the ping enter the SSH queue before the next batch.
        tokio::task::yield_now().await;
    }

    fn release(&self, w: u32, bytes: u32, rtt_us: Option<u32>) {
        let base = self.base_us.load(Relaxed);
        let mut next = w;
        if let Some(rtt) = rtt_us && base != 0 {
            // Allow one batch's transmission time plus the same queue
            // target as the receive window. Grow only when limited.
            let delay = rtt.saturating_sub(base + base / 8);
            let target = (TARGET_QUEUE * 1e6) as u32;
            if delay > 2 * target {
                next = (w - bytes).max(MIN_WINDOW);
            } else if delay < target && self.permits.available_permits() < bytes as usize {
                next = (w + w / 4).min(WINDOW + WINDOW_CONTROL);
            }
        }
        // Only one reply adjusts a given window. Even a failed probe must
        // return its credits, or the next transfer could wait forever.
        let grant = if self.window.compare_exchange(w, next, Relaxed, Relaxed).is_ok() { bytes + next - w } else { bytes };
        self.permits.add_permits(grant as usize);
    }
}

#[test]
fn upload_credits_survive_late_and_failed_probes() {
    let up = Upstream::new();
    up.base_us.store(20_000, Relaxed);
    let w = WINDOW_CONTROL;
    let batch = w / 8;
    up.permits.try_acquire_many(w).unwrap().forget();
    up.release(w, batch, Some(80_000));
    assert_eq!(up.window.load(Relaxed), w - batch);
    up.release(w, batch, Some(80_000)); // same old window
    up.release(w, w - 2 * batch, None);
    assert_eq!(up.permits.available_permits(), (w - batch) as usize);
    up.permits.try_acquire_many(w - batch).unwrap().forget();
    up.release(w - batch, batch, Some(20_000));
    let grown = up.window.load(Relaxed);
    assert!(grown > w - batch);
    up.release(w - batch, w - 2 * batch, None);
    assert_eq!(up.permits.available_permits(), grown as usize);
}
