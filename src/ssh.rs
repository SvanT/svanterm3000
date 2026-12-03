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
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

pub type WindowId = u64;

pub enum Command {
    /// A new window: open a shell for it, or run `exec` instead (a tmux
    /// client). `control`: the command is a tmux control client (no pty;
    /// Started/Ended instead of messages in the output).
    Open { id: WindowId, size: (u16, u16), control: bool, exec: Option<String>, events: std::sync::mpsc::Sender<Event>, wake: Box<dyn Fn() + Send + Sync> },
    /// Close the connection and make the next one with this channel window
    /// (see WINDOW): switching modes, after closing every window's shell.
    Reconnect(u32),
    Data(WindowId, Vec<u8>),
    Resize(WindowId, u16, u16),
    /// Upload (file name, contents) pairs to /tmp/upload-XXXXXXXX/.
    Upload(WindowId, Vec<(String, Vec<u8>)>),
    /// The window closed: end its shell.
    Close(WindowId),
}

enum ShellCommand {
    Data(Vec<u8>),
    Resize(u16, u16),
    Upload(Vec<(String, Vec<u8>)>),
}

pub enum Event {
    Output(Vec<u8>),
    /// Control mode: the command started (output from here on is new).
    Started,
    /// Control mode: it ended, why; it's started again 1s later.
    Ended(String),
    /// Remote paths of an upload, in order, or why it failed.
    Uploaded(Result<Vec<String>, String>),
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

pub struct Handler {
    target: Target,
    remote_ports: Vec<u16>,
    problem: Arc<Mutex<Option<String>>>,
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
        reply.accept().await;
        tokio::spawn(async move {
            if let Ok(mut local) = TcpStream::connect(("127.0.0.1", connected_port as u16)).await {
                let _ = local.set_nodelay(true);
                let mut remote = channel.into_stream();
                let _ = tokio::io::copy_bidirectional(&mut local, &mut remote).await;
            }
        });
        Ok(())
    }
}

/// The shared connection: connected on first use and again after it drops;
/// concurrent callers wait for one attempt.
struct Connection {
    target: Target,
    forwards: Forwards,
    window: std::sync::atomic::AtomicU32,
    current: Mutex<Option<Arc<Handle>>>,
    connecting: tokio::sync::Mutex<()>,
}

impl Connection {
    fn current(&self) -> Option<Arc<Handle>> {
        self.current.lock().unwrap().clone().filter(|h| !h.is_closed())
    }

    async fn get(&self) -> Result<Arc<Handle>, String> {
        let _one_at_a_time = self.connecting.lock().await;
        if let Some(h) = self.current() {
            return Ok(h);
        }
        let window = self.window.load(std::sync::atomic::Ordering::Relaxed);
        let h = Arc::new(connect(&self.target, &self.forwards, window).await?);
        // -R: ask the server to listen on "localhost", like OpenSSH without
        // a bind address. A port another client already holds fails quietly.
        for &port in &self.forwards.remote {
            let _ = h.tcpip_forward("localhost", port as u32).await;
        }
        *self.current.lock().unwrap() = Some(h.clone());
        Ok(h)
    }
}

/// Why a server without post-quantum key exchange is refused.
const PQ_REFUSED: &str = "offers no post-quantum key exchange (mlkem768x25519 needs OpenSSH 9.9, sntrup761x25519 8.5). Refusing to connect";

async fn connect(target: &Target, forwards: &Forwards, window: u32) -> Result<Handle, String> {
    let problem = Arc::new(Mutex::new(None));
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
        // Bench builds: SVWINDOW=<bytes> overrides the channels' window.
        #[cfg(feature = "bench")]
        window_size: std::env::var("SVWINDOW").ok().and_then(|v| v.parse().ok()).unwrap_or(window),
        #[cfg(not(feature = "bench"))]
        window_size: window,
        ..Default::default()
    });
    let handler = Handler { target: target.clone(), remote_ports: forwards.remote.clone(), problem: problem.clone() };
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
                return Ok(session);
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
    pub fn send(&self, cmd: Command) {
        let _ = self.tx.send(cmd);
    }
}

/// The channels' window (how much the server may send ahead): russh's 2 MB
/// for normal windows. A control-mode client gets every byte a flooding
/// pane writes (~70 MB/s here), and up to a window of it queued ahead of
/// another pane's echo, plus as much again in sshd; with 2 MB, echoes beside
/// a flood took up to 360-625 ms in half the runs, with 512 KB never over
/// 23 ms (p50 10-12 ms, the flood ~50 MB/s). Normal mode needs the big
/// window: with 512 KB tmux fell behind (echo p50 60-127 ms).
pub const WINDOW: u32 = 2 * 1024 * 1024;
pub const WINDOW_CONTROL: u32 = 512 * 1024;

/// Start the connection thread; `window`: see WINDOW.
pub fn spawn(target: Target, forwards: Forwards, window: u32) -> Ssh {
    let (tx, mut rx) = mpsc::unbounded_channel::<Command>();
    std::thread::Builder::new()
        .name("ssh".into())
        .spawn(move || {
            #[cfg(feature = "bench")]
            crate::sampler::register_current_thread("ssh");
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(async move {
                let conn = Arc::new(Connection { target, forwards: forwards.clone(), window: window.into(), current: Mutex::new(None), connecting: tokio::sync::Mutex::new(()) });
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
                        Command::Reconnect(window) => {
                            conn.window.store(window, std::sync::atomic::Ordering::Relaxed);
                            let old = conn.current.lock().unwrap().take();
                            if let Some(h) = old {
                                tokio::spawn(async move {
                                    let _ = h.disconnect(russh::Disconnect::ByApplication, "", "en").await;
                                });
                            }
                        }
                        Command::Data(id, d) => {
                            windows.get(&id).map(|w| w.send(ShellCommand::Data(d)));
                        }
                        Command::Resize(id, c, r) => {
                            windows.get(&id).map(|w| w.send(ShellCommand::Resize(c, r)));
                        }
                        Command::Upload(id, files) => {
                            windows.get(&id).map(|w| w.send(ShellCommand::Upload(files)));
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
    events: std::sync::mpsc::Sender<Event>,
    wake: Arc<dyn Fn() + Send + Sync>,
) {
    loop {
        let Some(reason) = shell(&conn, exec.as_deref(), control, &mut size, &mut rx, &events, &wake).await else { return };
        let _ = events.send(if control {
            Event::Ended(reason)
        } else {
            Event::Output(format!("\r\n\x1b[33m[{reason}, reconnecting in 1s...]\x1b[0m\r\n").into_bytes())
        });
        wake();
        // Keep the latest size while waiting; input is dropped, as it was
        // while ssh.exe was reconnecting.
        let until = tokio::time::Instant::now() + Duration::from_secs(1);
        while let Ok(cmd) = tokio::time::timeout_at(until, rx.recv()).await {
            match cmd {
                Some(ShellCommand::Resize(c, r)) => size = (c, r),
                Some(ShellCommand::Upload(_)) => {
                    let _ = events.send(Event::Uploaded(Err("not connected".into())));
                    wake();
                }
                Some(ShellCommand::Data(_)) => {}
                None => return,
            }
        }
    }
}

// The most output collected into one chunk for the window.
const MAX_CHUNK: usize = 1 << 20;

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
async fn shell(
    conn: &Arc<Connection>,
    exec: Option<&str>,
    control: bool,
    size: &mut (u16, u16),
    rx: &mut mpsc::UnboundedReceiver<ShellCommand>,
    events: &std::sync::mpsc::Sender<Event>,
    wake: &Arc<dyn Fn() + Send + Sync>,
) -> Option<String> {
    let handle = match conn.get().await {
        Ok(h) => h,
        Err(e) => return Some(e),
    };
    let ch = match handle.channel_open_session().await {
        Ok(ch) => ch,
        Err(e) => return Some(format!("ssh: {e}")),
    };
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
    if control {
        let _ = events.send(Event::Started);
        wake();
    }
    let (mut rd, wr) = ch.split();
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
                    let _ = events.send(Event::Output(out));
                    wake();
                }
                if closed {
                    break;
                }
            }
            cmd = rx.recv() => match cmd {
                Some(ShellCommand::Data(d)) => {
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
                Some(ShellCommand::Upload(files)) => {
                    let (handle, events, wake) = (handle.clone(), events.clone(), wake.clone());
                    tokio::spawn(async move {
                        let _ = events.send(Event::Uploaded(upload(handle, files).await));
                        wake();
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
                let Ok((mut sock, peer)) = listener.accept().await else { continue };
                let Some(handle) = conn.current() else { continue }; // not connected: drop it
                tokio::spawn(async move {
                    let _ = sock.set_nodelay(true);
                    if let Ok(ch) = handle.channel_open_direct_tcpip("127.0.0.1", port as u32, peer.ip().to_string(), peer.port() as u32).await {
                        let mut remote = ch.into_stream();
                        let _ = tokio::io::copy_bidirectional(&mut sock, &mut remote).await;
                    }
                });
            }
        });
    }
}

// Pasted and dropped files: SFTP on the current connection, into a fresh
// private folder so the files keep their own names.
async fn upload(handle: Arc<Handle>, files: Vec<(String, Vec<u8>)>) -> Result<Vec<String>, String> {
    use russh_sftp::client::SftpSession;
    use russh_sftp::protocol::{FileAttributes, OpenFlags};
    use tokio::io::AsyncWriteExt;
    let ch = handle.channel_open_session().await.map_err(|e| e.to_string())?;
    ch.request_subsystem(true, "sftp").await.map_err(|e| e.to_string())?;
    let sftp = SftpSession::new(ch.into_stream()).await.map_err(|e| e.to_string())?;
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
    let _ = sftp.set_metadata(&dir, private).await;
    let mut paths = Vec::new();
    for (name, data) in files {
        let path = format!("{dir}/{name}");
        let mut attrs = FileAttributes::empty();
        attrs.permissions = Some(0o600);
        let mut f = sftp
            .open_with_flags_and_attributes(&path, OpenFlags::CREATE | OpenFlags::WRITE | OpenFlags::EXCLUDE, attrs)
            .await
            .map_err(|e| e.to_string())?;
        f.write_all(&data).await.map_err(|e| e.to_string())?;
        f.shutdown().await.map_err(|e| e.to_string())?;
        paths.push(path);
    }
    let _ = sftp.close().await;
    Ok(paths)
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
