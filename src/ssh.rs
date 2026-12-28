// The SSH connection: russh on its own thread (single-threaded tokio
// runtime). One connection is shared by every window; each window is a shell
// channel on it, so a new window opens without a new handshake. Windows send
// `Command`s tagged with their id; each gets its output and upload results
// back as `Event`s on its own channel, plus a wake-up callback.
//
// A shell that exits reconnects only its window, 1s later; a dropped
// connection ends every shell, and each window reconnects 1s later (the
// first one re-establishes the connection, the others reuse it), like the
// old app.
use crate::known_hosts;
use base64::Engine;
use russh::client;
use russh::keys::{PrivateKeyWithHashAlg, PublicKeyOrCertificate, load_secret_key};
use russh::{Channel, ChannelMsg};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};

pub type WindowId = u64;

// A new shell must not inherit input or uploads from the previous one.
pub type Generation = u64;

pub enum Command {
    /// A new window: open a shell for it, or run `exec` instead (a tmux
    /// client). `control`: the command is a tmux control client (no pty;
    /// the terminal is on the server).
    Open { id: WindowId, size: (u16, u16), control: bool, exec: Option<String>, events: mpsc::Sender<Event>, wake: Box<dyn Fn() + Send + Sync> },
    /// Close the connection and make the next one for this mode (true:
    /// tmux control mode; see Flow): switching modes, after closing every
    /// window's shell.
    Reconnect(bool),
    Data(WindowId, Generation, Vec<u8>),
    Resize(WindowId, u16, u16),
    Upload(WindowId, UploadTarget, Upload),
    /// The window closed: end its shell.
    Close(WindowId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UploadTarget {
    pub generation: Generation,
    pub pane: u32,
}

pub enum Upload {
    Files(Vec<std::path::PathBuf>),
    Image(crate::clipboard::Image),
}

enum ShellCommand {
    Data(Generation, Vec<u8>),
    Resize(u16, u16),
    Upload(UploadTarget, Upload),
}

pub enum Event {
    Output(Vec<u8>),
    /// The shell started (output from here on is new).
    Started(Generation),
    /// The shell ended, why; it's started again 1s later.
    Ended(String),
    /// Remote paths of an upload, in order, or why it failed.
    Uploaded(UploadTarget, Result<Vec<String>, String>),
}

#[derive(Clone)]
pub struct Target {
    pub user: String,
    pub host: String,
    pub port: u16,
}

impl Target {
    // "user@host", "host" or "user@host:port".
    pub fn parse(spec: &str) -> Target {
        let (user, host_port) = match spec.rsplit_once('@') {
            Some((u, h)) => (u.to_string(), h),
            None => (std::env::var("USERNAME").unwrap_or_default(), spec),
        };
        match host_port.rsplit_once(':') {
            Some((h, p)) if p.parse::<u16>().is_ok() => Target { user, host: h.into(), port: p.parse().unwrap() },
            _ => Target { user, host: host_port.into(), port: 22 },
        }
    }
}

#[derive(Clone, Default)]
pub struct Forwards {
    /// -L port:127.0.0.1:port
    pub local: Vec<u16>,
    /// -R port:127.0.0.1:port
    pub remote: Vec<u16>,
}

type Handle = client::Handle<Handler>;
type Bulk = watch::Receiver<Arc<Upstream>>;
type Connected = (Arc<Handle>, Bulk);

pub struct Handler {
    target: Target,
    remote_ports: Vec<u16>,
    problem: Arc<Mutex<Option<String>>>,
    flow: Arc<Flow>,
    activity: mpsc::Sender<()>,
    lifetime: watch::Sender<Arc<Upstream>>,
}

impl client::Handler for Handler {
    type Error = russh::Error;

    async fn check_server_key(&mut self, key: &PublicKeyOrCertificate) -> Result<bool, Self::Error> {
        let PublicKeyOrCertificate::PublicKey { key, .. } = key else {
            *self.problem.lock().unwrap() = Some("host certificates are not supported".into());
            return Ok(false);
        };
        let blob = base64::engine::general_purpose::STANDARD.encode(key.to_bytes().unwrap_or_default());
        let keys = known_hosts::host_keys(&self.target.host, self.target.port);
        let host = &self.target.host;
        let problem = if keys.revoked.contains(&blob) {
            Some(format!("the host key of {host} is marked @revoked in known_hosts"))
        } else if keys.trusted.is_empty() {
            Some(format!("{host} is not in ~/.ssh/known_hosts; connect once with ssh to add it"))
        } else if !keys.trusted.contains(&blob) {
            Some(format!("HOST KEY MISMATCH for {host}: it doesn't match ~/.ssh/known_hosts. Refusing to connect"))
        } else {
            None
        };
        let ok = problem.is_none();
        *self.problem.lock().unwrap() = problem;
        Ok(ok)
    }

    // The window russh grants the server next (vendor/russh's fix makes it
    // count; see Flow).
    fn adjust_window(&mut self, _channel: russh::ChannelId, _window: u32) -> u32 {
        self.flow.window.load(Relaxed)
    }

    async fn data(&mut self, _channel: russh::ChannelId, data: &[u8], _session: &mut client::Session) -> Result<(), Self::Error> {
        self.flow.received(data.len(), &self.activity);
        Ok(())
    }

    async fn extended_data(&mut self, _channel: russh::ChannelId, _ext: u32, data: &[u8], _session: &mut client::Session) -> Result<(), Self::Error> {
        self.flow.received(data.len(), &self.activity);
        Ok(())
    }

    // -R: the server opens a channel for each connection to a forwarded port;
    // like OpenSSH, connect it to the same port on this machine.
    async fn server_channel_open_forwarded_tcpip(
        &mut self,
        channel: Channel<client::Msg>,
        _connected_address: &str,
        connected_port: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: client::ChannelOpenHandle,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        if !self.remote_ports.iter().any(|&p| p as u32 == connected_port) {
            return Ok(()); // not ours; dropping the reply rejects it
        }
        // A refused local connection must reject the SSH open. Accepting
        // first and dropping the bare channel leaves the peer waiting.
        // Connect off the session loop so other channels still make progress.
        let closed = self.lifetime.subscribe();
        tokio::spawn(async move {
            let Ok(local) = TcpStream::connect(("127.0.0.1", connected_port as u16)).await else {
                reply.reject(russh::ChannelOpenFailure::ConnectFailed).await;
                return;
            };
            reply.accept().await;
            let _ = local.set_nodelay(true);
            forward(local, channel, closed).await;
        });
        Ok(())
    }
}

/// The shared connection: connected on first use and again after it drops;
/// concurrent callers wait for one attempt.
struct Connection {
    target: Target,
    forwards: Forwards,
    control: std::sync::atomic::AtomicBool,
    current: Mutex<Option<Connected>>,
    connecting: tokio::sync::Mutex<()>,
}

impl Connection {
    fn current(&self) -> Option<Connected> {
        self.current.lock().unwrap().clone().filter(|(h, _)| !h.is_closed())
    }

    async fn get(&self) -> Result<Connected, String> {
        let _one_at_a_time = self.connecting.lock().await;
        if let Some(connection) = self.current() {
            return Ok(connection);
        }
        let control = self.control.load(Relaxed);
        let (h, closed) = connect(&self.target, &self.forwards, control).await?;
        // -R: ask the server to listen on "localhost", like OpenSSH without
        // a bind address. A port another client already holds fails quietly.
        // Send the requests together, but wait for all replies before the
        // first shell can use the forwards.
        let mut requests = tokio::task::JoinSet::new();
        for &port in &self.forwards.remote {
            let h = h.clone();
            requests.spawn(async move { h.tcpip_forward("localhost", port as u32).await });
        }
        while requests.join_next().await.is_some() {}
        *self.current.lock().unwrap() = Some((h.clone(), closed.clone()));
        Ok((h, closed))
    }
}

/// Why a server without post-quantum key exchange is refused.
const PQ_REFUSED: &str = "offers no post-quantum key exchange (mlkem768x25519 needs OpenSSH 9.9, sntrup761x25519 8.5). Refusing to connect";

async fn connect(target: &Target, forwards: &Forwards, control: bool) -> Result<Connected, String> {
    let problem = Arc::new(Mutex::new(None));
    let start = if control { WINDOW_CONTROL } else { WINDOW };
    // Bench builds: SVWINDOW=<bytes> fixes the window there.
    #[cfg(feature = "bench")]
    let fixed: Option<u32> = std::env::var("SVWINDOW").ok().and_then(|v| v.parse().ok());
    #[cfg(not(feature = "bench"))]
    let fixed: Option<u32> = None;
    let flow = Arc::new(Flow { window: fixed.unwrap_or(start).into(), bytes: 0.into(), fixed: fixed.is_some() });
    let config = Arc::new(client::Config {
        // The old app's ServerAliveInterval=1, ServerAliveCountMax=2: a dead
        // connection is noticed within ~3s.
        keepalive_interval: Some(Duration::from_secs(1)),
        keepalive_max: 2,
        // AES-256-GCM first (russh prefers ChaCha20-Poly1305): with AES
        // instructions it costs less per packet, and floods come as many
        // small packets. Measured at ~80 MB/s with no tmux: this thread
        // 0.32% of a core per MB/s against 0.44%. Both are OpenSSH defaults.
        preferred: russh::Preferred {
            cipher: std::borrow::Cow::Borrowed(&[
                russh::cipher::AES_256_GCM,
                russh::cipher::CHACHA20_POLY1305,
                russh::cipher::AES_256_CTR,
                russh::cipher::AES_192_CTR,
                russh::cipher::AES_128_CTR,
            ]),
            // Post-quantum key exchange only, so recorded traffic can't be
            // decrypted later with a quantum computer: both are hybrids
            // (X25519 plus a lattice KEM), never weaker than X25519 alone.
            // ML-KEM needs OpenSSH 9.9; sntrup is in 8.5 on (Ubuntu 24.04's
            // 9.6 has only sntrup). A server with neither is refused
            // (PQ_REFUSED). Handshake measured against curve25519 alone:
            // 39.6 vs 23.1 ms median, 8 ms of it sntrup's key generation.
            kex: std::borrow::Cow::Borrowed(&[
                russh::kex::MLKEM768X25519_SHA256,
                russh::kex::SNTRUP761X25519_SHA512,
                russh::kex::SNTRUP761X25519_SHA512_OPENSSH,
                russh::kex::EXTENSION_SUPPORT_AS_CLIENT,
                russh::kex::EXTENSION_OPENSSH_STRICT_KEX_AS_CLIENT,
            ]),
            ..Default::default()
        },
        window_size: fixed.unwrap_or(start),
        // Bench builds: SVREKEYMB=<MB> re-keys after that much is read
        // (russh's default is 1 GiB), to test re-keying under a flood.
        #[cfg(feature = "bench")]
        limits: match std::env::var("SVREKEYMB").ok().and_then(|v| v.parse::<usize>().ok()) {
            Some(mb) => russh::Limits { rekey_read_limit: (mb << 20).min(1 << 30), ..Default::default() },
            None => Default::default(),
        },
        ..Default::default()
    });
    let (activity, rx) = mpsc::channel(1);
    let up = Arc::new(Upstream::new());
    let (lifetime, closed) = watch::channel(up.clone());
    let handler = Handler {
        target: target.clone(),
        remote_ports: forwards.remote.clone(),
        problem: problem.clone(),
        flow: flow.clone(),
        activity,
        lifetime,
    };
    let connect = async {
        // Bench builds: SVCONNECT=<addr:port> connects there instead (a test
        // relay), still checking the real host's key.
        #[cfg(feature = "bench")]
        let socket = match std::env::var("SVCONNECT") {
            Ok(addr) => TcpStream::connect(addr).await?,
            Err(_) => TcpStream::connect((target.host.as_str(), target.port)).await?,
        };
        #[cfg(not(feature = "bench"))]
        let socket = TcpStream::connect((target.host.as_str(), target.port)).await?;
        // Nagle would hold a keystroke while the previous one is unacked.
        let _ = socket.set_nodelay(true);
        // russh reads each packet with two exact reads (its length, then the
        // rest), straight from the socket. In a flood the server sends small
        // packets (~336 bytes with no tmux), so that was ~540k recv calls a
        // second and most of this thread's time (sampled). Buffered, one recv
        // takes whatever has arrived; it never waits for more. Writes go
        // straight through. Measured at ~80 MB/s with no tmux, CPU per MB/s:
        // unbuffered 1.58% of a core, 16 KB 1.12%, 64 KB 1.10%, 256 KB 1.05%.
        client::connect_stream(config, tokio::io::BufReader::with_capacity(64 * 1024, socket), handler).await
    };
    let mut session = match tokio::time::timeout(Duration::from_secs(4), connect).await {
        Err(_) => return Err("ssh: connection timed out".into()),
        Ok(Err(russh::Error::NoCommonAlgo { kind: russh::AlgorithmKind::Kex, .. })) => {
            return Err(format!("ssh: {} {PQ_REFUSED}", target.host));
        }
        Ok(Err(e)) => return Err(problem.lock().unwrap().take().unwrap_or_else(|| format!("ssh: {e}"))),
        Ok(Ok(s)) => s,
    };
    // The user's default keys in OpenSSH's order; passphrase-protected ones are skipped.
    let home = std::path::PathBuf::from(std::env::var("USERPROFILE").unwrap_or_default());
    for name in ["id_rsa", "id_ecdsa", "id_ed25519"] {
        let Ok(key) = load_secret_key(home.join(".ssh").join(name), None) else { continue };
        let hash = session.best_supported_rsa_hash().await.ok().flatten().flatten();
        if let Ok(r) = session.authenticate_publickey(&target.user, PrivateKeyWithHashAlg::new(Arc::new(key), hash)).await {
            if r.success() {
                let h = Arc::new(session);
                let _ = up.handle.set(Arc::downgrade(&h));
                tokio::spawn(tune(h.clone(), flow, control, rx, up));
                return Ok((h, closed));
            }
        }
    }
    Err("ssh: authentication failed".into())
}

#[derive(Clone)]
pub struct Ssh {
    tx: mpsc::UnboundedSender<Command>,
}

impl Ssh {
    #[cfg(test)]
    pub fn test_channel() -> (Self, mpsc::UnboundedReceiver<Command>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Self { tx }, rx)
    }

    pub fn send(&self, cmd: Command) {
        let _ = self.tx.send(cmd);
    }
}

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
struct Flow {
    window: std::sync::atomic::AtomicU32,
    // Channel data received, every channel.
    bytes: std::sync::atomic::AtomicU64,
    // Bench builds with SVWINDOW: measured (SVFLOWLOG) but kept.
    fixed: bool,
}

impl Flow {
    // Wake the tuner on bulk output, even when it arrives in many small
    // packets. One pending wake is enough. Never block the SSH reader.
    fn received(&self, len: usize, activity: &mpsc::Sender<()>) {
        let n = len as u64;
        let before = self.bytes.fetch_add(n, Relaxed);
        if before / PROBE_BYTES != (before + n) / PROBE_BYTES {
            let _ = activity.try_send(());
        }
    }
}

#[test]
fn bulk_output_wakes_tuner_once_across_packets() {
    let flow = Flow { window: WINDOW_CONTROL.into(), bytes: 0.into(), fixed: false };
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
async fn tune(h: Arc<Handle>, flow: Arc<Flow>, control: bool, mut activity: mpsc::Receiver<()>, up: Arc<Upstream>) {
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

/// Start the connection thread; `control`: tmux control mode (see Flow).
pub fn spawn(target: Target, forwards: Forwards, control: bool) -> Ssh {
    let (tx, mut rx) = mpsc::unbounded_channel::<Command>();
    std::thread::Builder::new()
        .name("ssh".into())
        .spawn(move || {
            #[cfg(feature = "bench")]
            crate::sampler::register_current_thread("ssh");
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(async move {
                let conn = Arc::new(Connection { target, forwards: forwards.clone(), control: control.into(), current: Mutex::new(None), connecting: tokio::sync::Mutex::new(()) });
                for &port in &forwards.local {
                    listen_local(port, conn.clone());
                }
                let mut windows: HashMap<WindowId, mpsc::UnboundedSender<ShellCommand>> = HashMap::new();
                while let Some(cmd) = rx.recv().await {
                    match cmd {
                        Command::Open { id, size, control, exec, events, wake } => {
                            let (wtx, wrx) = mpsc::unbounded_channel();
                            windows.insert(id, wtx);
                            tokio::spawn(window_task(conn.clone(), exec, control, size, wrx, events, Arc::from(wake)));
                        }
                        Command::Reconnect(control) => {
                            conn.control.store(control, Relaxed);
                            let old = conn.current.lock().unwrap().take();
                            if let Some((h, _)) = old {
                                tokio::spawn(async move {
                                    let _ = h.disconnect(russh::Disconnect::ByApplication, "", "en").await;
                                });
                            }
                        }
                        Command::Data(id, generation, d) => {
                            windows.get(&id).map(|w| w.send(ShellCommand::Data(generation, d)));
                        }
                        Command::Resize(id, c, r) => {
                            windows.get(&id).map(|w| w.send(ShellCommand::Resize(c, r)));
                        }
                        Command::Upload(id, target, files) => {
                            windows.get(&id).map(|w| w.send(ShellCommand::Upload(target, files)));
                        }
                        // Dropping the sender ends the window's task.
                        Command::Close(id) => {
                            windows.remove(&id);
                        }
                    }
                }
            });
        })
        .expect("spawn ssh thread");
    Ssh { tx }
}

// One window: run its shell, and after it ends say why and start another 1s
// later, until the window closes.
async fn window_task(
    conn: Arc<Connection>,
    exec: Option<String>,
    control: bool,
    mut size: (u16, u16),
    mut rx: mpsc::UnboundedReceiver<ShellCommand>,
    events: mpsc::Sender<Event>,
    wake: Arc<dyn Fn() + Send + Sync>,
) {
    let mut generation = 0;
    loop {
        generation += 1;
        let Some(reason) = shell(&conn, exec.as_deref(), control, generation, &mut size, &mut rx, &events, &wake).await else { return };
        let event = Event::Ended(reason);
        if events.send(event).await.is_err() {
            return;
        }
        wake();
        // Keep the latest size while waiting; input is dropped, as it was
        // while ssh.exe was reconnecting.
        let until = tokio::time::Instant::now() + Duration::from_secs(1);
        while let Ok(cmd) = tokio::time::timeout_at(until, rx.recv()).await {
            match cmd {
                Some(ShellCommand::Resize(c, r)) => size = (c, r),
                Some(ShellCommand::Upload(target, _)) => {
                    if events.send(Event::Uploaded(target, Err("not connected".into()))).await.is_err() {
                        return;
                    }
                    wake();
                }
                Some(ShellCommand::Data(..)) => {}
                None => return,
            }
        }
    }
}

// Stop coalescing at 128 KiB (plus the last packet). The UI can yield
// between chunks. A full window queue suspends just the sending task.
const MAX_CHUNK: usize = 128 << 10;
pub const EVENT_CAPACITY: usize = 16;

// Commands can still be queued while connecting, or while Started waits
// for the UI. Never send them to a client that won't expect their replies.
async fn recv_for(rx: &mut mpsc::UnboundedReceiver<ShellCommand>, generation: Generation, control: bool) -> Option<ShellCommand> {
    loop {
        match rx.recv().await {
            // Direct terminal query replies and initial input use generation zero.
            Some(ShellCommand::Data(g, _)) if g != generation && (control || g != 0) => continue,
            cmd => return cmd,
        }
    }
}

#[cfg(test)]
#[tokio::test(flavor = "current_thread")]
async fn resize_during_control_reconnect() {
    use crate::panes::Panes;
    let mut client = crate::tmux::Client::new(0, 100, 30, (8, 16), std::rc::Rc::new(|_| {}));
    let (tx, mut rx) = mpsc::unbounded_channel();
    client.started();
    client.take_out();
    client.ended("connection lost");
    // While SSH is opening the next channel, Windows changes the grid.
    client.resize(80, 25, (8, 16));
    tx.send(ShellCommand::Data(1, client.take_out())).unwrap();
    client.started();
    tx.send(ShellCommand::Data(2, client.take_out())).unwrap();
    drop(tx);

    // Reply in wire order up to list-windows. Even a single extra reply
    // shifts the queue and leaves the new client without a current pane.
    let mut n = 0;
    while let Some(ShellCommand::Data(_, data)) = recv_for(&mut rx, 2, true).await {
        let commands = String::from_utf8(data).unwrap();
        assert!(commands.starts_with("refresh-client -C 80x24\n"));
        for line in commands.lines() {
            n += 1;
            let windows = line.starts_with("list-windows ");
            let body = if windows { "@0 1 %7 b25e,80x24,0,0,7\n" } else { "" };
            client.feed(format!("%begin 1 {n} 1\n{body}%end 1 {n} 1\n").as_bytes());
            if windows {
                assert_eq!(client.active_pane(), Some(7));
                return;
            }
        }
    }
    panic!("missing list-windows");
}

// A future's output if it's ready without waiting. Used on channel reads,
// which lose nothing when dropped unfinished (a tokio mpsc receive).
fn ready_now<F: std::future::Future>(f: F) -> Option<F::Output> {
    let mut f = std::pin::pin!(f);
    match f.as_mut().poll(&mut std::task::Context::from_waker(std::task::Waker::noop())) {
        std::task::Poll::Ready(v) => Some(v),
        std::task::Poll::Pending => None,
    }
}

// One shell. Returns why it ended, or None when the window is gone.
#[allow(clippy::too_many_arguments)]
async fn shell(
    conn: &Arc<Connection>,
    exec: Option<&str>,
    control: bool,
    generation: Generation,
    size: &mut (u16, u16),
    rx: &mut mpsc::UnboundedReceiver<ShellCommand>,
    events: &mpsc::Sender<Event>,
    wake: &Arc<dyn Fn() + Send + Sync>,
) -> Option<String> {
    crate::presentlog::mark("connection-start");
    let (handle, bulk) = match conn.get().await {
        Ok(h) => h,
        Err(e) => return Some(e),
    };
    crate::presentlog::mark("connection-ready");
    let ch = match handle.channel_open_session().await {
        Ok(ch) => ch,
        Err(e) => return Some(format!("ssh: {e}")),
    };
    // The window can close during the round trip to open the channel.
    // Dropping a russh channel alone leaves it open on the shared connection.
    if events.is_closed() {
        let _ = ch.close().await;
        return None;
    }
    // A control client reads commands and writes lines: no terminal (a pty
    // would echo the commands back).
    if !control {
        if let Err(e) = ch.request_pty(false, "xterm-256color", size.0 as u32, size.1 as u32, 0, 0, &[]).await {
            return Some(format!("ssh: {e}"));
        }
    }
    let started = match exec {
        Some(cmd) => ch.exec(false, cmd).await,
        None => ch.request_shell(false).await,
    };
    if let Err(e) = started {
        return Some(format!("ssh: {e}"));
    }
    crate::presentlog::mark("shell-started");
    let (mut rd, wr) = ch.split();
    // Closing a window can also interrupt a send to a full UI queue,
    // before we read the close from the command channel.
    let emit = async |event| {
        if events.send(event).await.is_err() {
            let _ = wr.close().await;
            return None;
        }
        wake();
        Some(())
    };
    emit(Event::Started(generation)).await?;
    // The SSH connection can outlive this shell. An upload belongs only
    // to the shell that will receive its paths.
    let session = Arc::new(());
    let mut exit_code = None;
    loop {
        tokio::select! {
            msg = rd.wait() => {
                crate::presentlog::mark("ssh-read");
                // Output already queued behind this message goes to the window
                // as one chunk: in a flood the server sends small packets
                // (measured with no tmux: ~336 bytes each, ~270k a second),
                // and handing each over on its own cost more than parsing it.
                let mut next = Some(msg);
                let mut out = Vec::new();
                let mut closed = false;
                while let Some(msg) = next.take() {
                    match msg {
                        Some(ChannelMsg::Data { data }) | Some(ChannelMsg::ExtendedData { data, .. }) => out.extend_from_slice(&data),
                        Some(ChannelMsg::ExitStatus { exit_status }) => exit_code = Some(exit_status),
                        Some(ChannelMsg::Close) | None => {
                            closed = true;
                            break;
                        }
                        _ => {}
                    }
                    if out.len() < MAX_CHUNK {
                        next = ready_now(rd.wait());
                    }
                }
                if !out.is_empty() {
                    emit(Event::Output(out)).await?;
                }
                if closed {
                    break;
                }
            }
            cmd = recv_for(rx, generation, control) => match cmd {
                Some(ShellCommand::Data(_, d)) => {
                    crate::presentlog::mark("ssh-write");
                    if wr.data(&d[..]).await.is_err() {
                        break;
                    }
                    crate::presentlog::mark("ssh-written");
                }
                Some(ShellCommand::Resize(c, r)) => {
                    *size = (c, r);
                    if !control {
                        let _ = wr.window_change(c as u32, r as u32, 0, 0).await;
                    }
                }
                Some(ShellCommand::Upload(target, files)) => {
                    if target.generation != generation {
                        emit(Event::Uploaded(target, Err("session changed".into()))).await?;
                        continue;
                    }
                    let conn = (handle.clone(), bulk.clone());
                    let (events, wake) = (events.clone(), wake.clone());
                    let owner = Arc::downgrade(&session);
                    tokio::spawn(async move {
                        let result = upload(conn, files, owner).await;
                        if events.send(Event::Uploaded(target, result)).await.is_ok() {
                            wake();
                        }
                    });
                }
                None => {
                    let _ = wr.close().await;
                    return None;
                }
            },
        }
    }
    Some(match exit_code {
        Some(code) if !handle.is_closed() => format!("shell exited with code {code}"),
        _ => "connection lost".to_string(),
    })
}

// -L: listen on localhost (IPv4 and IPv6, like OpenSSH) for the life of the
// app; each connection gets a direct-tcpip channel on the current connection.
// A port that is already taken is skipped, as ssh.exe did.
fn listen_local(port: u16, conn: Arc<Connection>) {
    for addr in ["127.0.0.1", "::1"] {
        let conn = conn.clone();
        tokio::spawn(async move {
            let Ok(listener) = TcpListener::bind((addr, port)).await else { return };
            loop {
                let Ok((sock, peer)) = listener.accept().await else { continue };
                let Some((handle, closed)) = conn.current() else { continue }; // not connected: drop it
                tokio::spawn(async move {
                    if let Ok(ch) = handle.channel_open_direct_tcpip("127.0.0.1", port as u32, peer.ip().to_string(), peer.port() as u32).await {
                        let _ = sock.set_nodelay(true);
                        forward(sock, ch, closed).await;
                    }
                });
            }
        });
    }
}

// Each forwarded channel can queue a full SSH window ahead of the next
// keystroke. Share one byte budget across forwards and SFTP, never shells.
// A ping behind a batch tells us when that batch has reached the server.
// Keep several batches in flight so we don't stop for a round trip each time.
struct Upstream {
    handle: std::sync::OnceLock<std::sync::Weak<Handle>>,
    permits: tokio::sync::Semaphore,
    pending: AtomicU32,
    window: AtomicU32,
    base_us: AtomicU32,
}

impl Upstream {
    fn new() -> Self {
        Self {
            handle: Default::default(),
            permits: tokio::sync::Semaphore::new(WINDOW_CONTROL as usize),
            pending: 0.into(),
            window: WINDOW_CONTROL.into(),
            base_us: 0.into(),
        }
    }

    async fn sent(self: &Arc<Self>, n: u32) {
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

// A channel EOF can be a legitimate half-close. Only when the whole SSH
// session dies (Handler drops the sender) stop waiting for the other half.
async fn forward(local: impl tokio::io::AsyncRead + tokio::io::AsyncWrite, channel: Channel<client::Msg>, mut closed: Bulk) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let up = closed.borrow().clone();
    let (mut input, mut output) = tokio::io::split(local);
    let (mut reader, mut writer) = tokio::io::split(channel.into_stream());
    let upload = async {
        let mut buf = vec![0; 16384];
        loop {
            let n = input.read(&mut buf).await?;
            if n == 0 { return writer.shutdown().await; }
            writer.write_all(&buf[..n]).await?;
            up.sent(n as u32).await;
        }
    };
    let download = async {
        tokio::io::copy(&mut reader, &mut output).await?;
        output.shutdown().await
    };
    tokio::select! {
        _ = async { tokio::try_join!(upload, download) } => {}
        _ = closed.changed() => {}
    }
}

// Pasted and dropped files: SFTP on the current connection, into a fresh
// private folder so the files keep their own names.
async fn upload((handle, bulk): Connected, upload: Upload, owner: std::sync::Weak<()>) -> Result<Vec<String>, String> {
    use russh_sftp::client::SftpSession;
    use russh_sftp::protocol::{FileAttributes, OpenFlags};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use crate::clipboard::{Image, dib_to_png};
    const CHUNK: usize = 256 * 1024;
    let connected = || (owner.strong_count() != 0).then_some(()).ok_or("session ended");
    connected()?;
    let ch = handle.channel_open_session().await.map_err(|e| e.to_string())?;
    ch.request_subsystem(true, "sftp").await.map_err(|e| e.to_string())?;
    // Pace the actual channel writes, including pipelined SFTP requests.
    let (sftp_io, stream) = tokio::io::duplex(64 * 1024);
    tokio::spawn(forward(stream, ch, bulk));
    let sftp = SftpSession::new(sftp_io).await.map_err(|e| e.to_string())?;
    let mut dir = String::new();
    for attempt in 0.. {
        dir = format!("/tmp/upload-{:08x}", rand_u32());
        match sftp.create_dir(&dir).await {
            Ok(()) => break,
            Err(e) if attempt >= 4 => return Err(e.to_string()),
            Err(_) => {} // name taken, most likely
        }
    }
    let mut private = FileAttributes::empty();
    private.permissions = Some(0o700);
    let mut paths = Vec::new();
    let result: Result<(), String> = async {
        sftp.set_metadata(&dir, private).await.map_err(|e| e.to_string())?;
        let mut create = async |name: String| {
            connected()?;
            let path = format!("{dir}/{name}");
            let mut attrs = FileAttributes::empty();
            attrs.permissions = Some(0o600);
            let flags = OpenFlags::CREATE | OpenFlags::WRITE | OpenFlags::EXCLUDE;
            let file = sftp.open_with_flags_and_attributes(&path, flags, attrs).await.map_err(|e| e.to_string())?;
            paths.push(path);
            Ok::<_, String>(file)
        };
        match upload {
            Upload::Files(files) => {
                let mut names = std::collections::HashSet::new();
                let mut buf = vec![0; CHUNK];
                for file in files {
                    let name = upload_name(&file, &mut names)?;
                    let mut src = tokio::fs::File::open(&file).await.map_err(|e| format!("{name}: {e}"))?;
                    let mut dst = create(name).await?;
                    loop {
                        connected()?;
                        let n = src.read(&mut buf).await.map_err(|e| e.to_string())?;
                        if n == 0 { break; }
                        dst.write_all(&buf[..n]).await.map_err(|e| e.to_string())?;
                    }
                    dst.shutdown().await.map_err(|e| e.to_string())?;
                }
            }
            Upload::Image(image) => {
                let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis();
                let png = match image {
                    Image::Png(bytes) => bytes,
                    Image::Dib(bytes) => tokio::task::spawn_blocking(move || dib_to_png(&bytes)).await
                        .map_err(|e| e.to_string())?.ok_or("unsupported clipboard bitmap")?,
                };
                let mut dst = create(format!("pasted-{ms}-0.png")).await?;
                for chunk in png.chunks(CHUNK) {
                    connected()?;
                    dst.write_all(chunk).await.map_err(|e| e.to_string())?;
                }
                dst.shutdown().await.map_err(|e| e.to_string())?;
            }
        }
        connected()?;
        Ok(())
    }.await;
    if result.is_err() {
        // A multi-file paste is all or nothing. Only remove files we created.
        for path in &paths {
            let _ = sftp.remove_file(path).await;
        }
        let _ = sftp.remove_dir(dir).await;
    }
    let _ = sftp.close().await;
    result.map(|_| paths)
}

// Keep paths shell-safe and disambiguate both identical and sanitized names.
fn upload_name(file: &std::path::Path, used: &mut std::collections::HashSet<String>) -> Result<String, String> {
    let base = file.file_name().ok_or("invalid file name")?.to_string_lossy();
    let mut name: String = base.chars().map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '_' }).collect();
    if name.chars().all(|c| c == '.') {
        name = "file".into();
    }
    if used.insert(name.clone()) {
        return Ok(name);
    }
    let dot = name.rfind('.').filter(|&i| i > 0).unwrap_or(name.len());
    let (stem, ext) = name.split_at(dot);
    for n in 2.. {
        let candidate = format!("{stem}-{n}{ext}");
        if used.insert(candidate.clone()) {
            return Ok(candidate);
        }
    }
    unreachable!()
}

#[test]
fn upload_paths_are_unique_after_sanitizing() {
    let mut names = std::collections::HashSet::new();
    let mut name = |p: &str| upload_name(std::path::Path::new(p), &mut names).unwrap();
    assert_eq!(name("a/a b.txt"), "a_b.txt");
    assert_eq!(name("b/a b.txt"), "a_b-2.txt");
    assert_eq!(name("a_b.txt"), "a_b-3.txt");
    assert_eq!(name(".env"), ".env");
    assert_eq!(name(".env"), ".env-2");
}

fn rand_u32() -> u32 {
    let mut b = [0u8; 4];
    #[link(name = "bcrypt")]
    unsafe extern "system" {
        fn BCryptGenRandom(alg: *mut std::ffi::c_void, buf: *mut u8, len: u32, flags: u32) -> i32;
    }
    unsafe { BCryptGenRandom(std::ptr::null_mut(), b.as_mut_ptr(), 4, 2) };
    u32::from_le_bytes(b)
}
