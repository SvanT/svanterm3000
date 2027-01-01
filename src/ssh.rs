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
mod flow;
mod upload;

pub use flow::OUTPUT_AGE;
use flow::{Flow, Upstream};
use upload::upload;
use crate::known_hosts;
use base64::Engine;
use futures_util::future::{BoxFuture, FutureExt, Shared};
use russh::client;
use russh::keys::{PrivateKeyWithHashAlg, PublicKeyOrCertificate, load_secret_key};
use russh::{Channel, ChannelMsg};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};

pub type WindowId = u64;

// A new shell must not inherit input or uploads from the previous one.
pub type Generation = u64;

/// A direct terminal has a PTY and can start a login shell. A control
/// client always runs a command without a PTY.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Shell {
    Direct(Option<String>),
    Control(String),
}

impl Shell {
    pub fn control(&self) -> bool {
        matches!(self, Self::Control(_))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PtySize {
    cols: u32,
    rows: u32,
    width: u32,
    height: u32,
}

impl PtySize {
    pub fn new(cols: u16, rows: u16, cell: (u32, u32)) -> Self {
        let (cols, rows) = (u32::from(cols), u32::from(rows));
        Self { cols, rows, width: cols * cell.0, height: rows * cell.1 }
    }
}

pub enum Command {
    Open { id: WindowId, size: PtySize, shell: Shell, events: mpsc::Sender<Event>, wake: Box<dyn Fn() + Send + Sync> },
    /// Switching modes replaces all shells and the shared SSH connection.
    Reconnect,
    Data(WindowId, Generation, Vec<u8>),
    Resize(WindowId, PtySize),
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
    Resize(PtySize),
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
#[derive(Clone)]
struct Connected {
    handle: Arc<Handle>,
    bulk: Bulk,
    // One receiver per upload, held until its SFTP cleanup completes.
    uploads: watch::Sender<()>,
}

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
        self.flow.window()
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

// Windows share the result of an attempt, including failure. Replacing
// the attempt also retires a handshake that hasn't finished yet.
type Attempt = Shared<BoxFuture<'static, Result<Connected, String>>>;

struct Connection {
    target: Target,
    forwards: Forwards,
    attempt: Mutex<Option<Attempt>>,
}

impl Connection {
    fn current(&self) -> Option<Connected> {
        let slot = self.attempt.lock().unwrap();
        slot.as_ref()?.peek()?.as_ref().ok().filter(|c| !c.handle.is_closed()).cloned()
    }

    fn get(&self, control: bool) -> Attempt {
        let mut slot = self.attempt.lock().unwrap();
        if let Some(attempt) = slot.as_ref()
            && !matches!(attempt.peek(), Some(Ok(c)) if c.handle.is_closed())
        {
            return attempt.clone();
        }
        let attempt = connect(self.target.clone(), self.forwards.clone(), control).boxed().shared();
        *slot = Some(attempt.clone());
        attempt
    }

    // Even an immediate startup failure must reach the first window. Retire
    // it only once observed, without disturbing another window's newer retry.
    async fn result(&self, attempt: Attempt) -> Result<Connected, String> {
        let result = attempt.clone().await;
        if result.is_err() {
            self.attempt.lock().unwrap().take_if(|a| a.ptr_eq(&attempt));
        }
        result
    }

    async fn reset(&self) {
        let old = self.attempt.lock().unwrap().take();
        if let Some(Ok(c)) = old.as_ref().and_then(Attempt::peek) {
            // Closing the shells cancels their uploads. Let SFTP unlink
            // partial files before disconnecting, unless the link is stuck.
            let _ = tokio::time::timeout(Duration::from_secs(1), c.uploads.closed()).await;
            let h = c.handle.clone();
            tokio::spawn(async move {
                let _ = h.disconnect(russh::Disconnect::ByApplication, "", "en").await;
            });
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn mode_change_retires_pending_connection() {
    let conn = Connection { target: Target::parse("test@localhost"), forwards: Forwards::default(), attempt: Mutex::new(None) };
    let first = conn.get(true);
    assert!(first.ptr_eq(&conn.get(true)));
    assert!(conn.current().is_none());
    conn.reset().await;
    let next = conn.get(false);
    assert!(!first.ptr_eq(&next));
    assert!(next.ptr_eq(&conn.get(false)));
}

#[tokio::test(flavor = "current_thread")]
async fn waiting_windows_share_failure_then_retry_together() {
    let failed = async { Err("offline".to_string()) }.boxed().shared();
    assert!(failed.clone().await.is_err()); // finished before the first Open
    let conn = Connection { target: Target::parse("test@localhost"), forwards: Forwards::default(), attempt: Mutex::new(Some(failed)) };
    let (a, b) = (conn.get(true), conn.get(true));
    assert_eq!(conn.result(a).await.err().as_deref(), Some("offline"));
    let retry = conn.get(true);
    assert_eq!(conn.result(b).await.err().as_deref(), Some("offline"));
    assert!(retry.ptr_eq(&conn.get(true)));
}

/// Why a server without post-quantum key exchange is refused.
const PQ_REFUSED: &str = "offers no post-quantum key exchange (mlkem768x25519 needs OpenSSH 9.9, sntrup761x25519 8.5). Refusing to connect";

async fn connect(target: Target, forwards: Forwards, control: bool) -> Result<Connected, String> {
    crate::presentlog::mark("ssh-start");
    let problem = Arc::new(Mutex::new(None));
    let flow = Arc::new(Flow::new(control));
    let config = Arc::new(client::Config {
        // The old app's ServerAliveInterval=1, ServerAliveCountMax=2: a dead
        // connection is noticed within ~3s.
        keepalive_interval: Some(Duration::from_secs(1)),
        keepalive_max: 2,
        // russh can't poll keepalives while flushing to a stalled socket.
        // Its inactivity timer also runs inside that write.
        inactivity_timeout: Some(Duration::from_secs(4)),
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
        window_size: flow.window(),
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
        crate::presentlog::mark("tcp-connected");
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
    crate::presentlog::mark("ssh-negotiated");
    // The user's default keys in OpenSSH's order; passphrase-protected ones are skipped.
    let home = std::path::PathBuf::from(std::env::var("USERPROFILE").unwrap_or_default());
    for name in ["id_rsa", "id_ecdsa", "id_ed25519"] {
        let Ok(key) = load_secret_key(home.join(".ssh").join(name), None) else { continue };
        // Waiting for server-sig-algs can cost a second on servers that
        // don't send it. Only RSA uses this choice of signature hash.
        let hash = if key.algorithm().is_rsa() {
            session.best_supported_rsa_hash().await.ok().flatten().flatten()
        } else {
            None
        };
        if let Ok(r) = session.authenticate_publickey(&target.user, PrivateKeyWithHashAlg::new(Arc::new(key), hash)).await && r.success() {
            crate::presentlog::mark("ssh-authenticated");
            let h = Arc::new(session);
            up.attach(&h);
            // Request all -R ports together before the first shell can
            // use them. A port held by another client fails quietly.
            futures_util::future::join_all(forwards.remote.iter().map(|&port| h.tcpip_forward("localhost", port as u32))).await;
            tokio::spawn(flow::tune(h.clone(), flow, control, rx, up));
            return Ok(Connected { handle: h, bulk: closed, uploads: watch::channel(()).0 });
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

/// Start the connection thread.
pub fn spawn(target: Target, forwards: Forwards, control: bool) -> Ssh {
    let (tx, mut rx) = mpsc::unbounded_channel::<Command>();
    std::thread::Builder::new()
        .name("ssh".into())
        .spawn(move || {
            #[cfg(feature = "bench")]
            crate::sampler::register_current_thread("ssh");
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(async move {
                let conn = Arc::new(Connection { target, forwards, attempt: Mutex::new(None) });
                // Poll the shared attempt until the first window takes over.
                // Don't keep it alive across a subsequent mode switch.
                let mut startup = Some(tokio::spawn(conn.get(control)));
                for &port in &conn.forwards.local {
                    listen_local(port, conn.clone());
                }
                let mut windows: HashMap<WindowId, mpsc::UnboundedSender<ShellCommand>> = HashMap::new();
                while let Some(cmd) = rx.recv().await {
                    if let Some(task) = startup.take() {
                        task.abort();
                    }
                    match cmd {
                        Command::Open { id, size, shell, events, wake } => {
                            let (wtx, wrx) = mpsc::unbounded_channel();
                            windows.insert(id, wtx);
                            tokio::spawn(window_task(conn.clone(), shell, size, wrx, events, Arc::from(wake)));
                        }
                        Command::Reconnect => {
                            windows.clear();
                            conn.reset().await;
                        }
                        Command::Data(id, generation, d) => {
                            windows.get(&id).map(|w| w.send(ShellCommand::Data(generation, d)));
                        }
                        Command::Resize(id, size) => {
                            windows.get(&id).map(|w| w.send(ShellCommand::Resize(size)));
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
    launch: Shell,
    mut size: PtySize,
    mut rx: mpsc::UnboundedReceiver<ShellCommand>,
    events: mpsc::Sender<Event>,
    wake: Arc<dyn Fn() + Send + Sync>,
) {
    let mut generation = 0;
    loop {
        generation += 1;
        let Some(reason) = shell(&conn, &launch, generation, &mut size, &mut rx, &events, &wake).await else { return };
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
                Some(ShellCommand::Resize(s)) => size = s,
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
            // Only initial direct input can precede Started. Query replies
            // belong to the shell that emitted the query.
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
async fn shell(
    conn: &Arc<Connection>,
    launch: &Shell,
    generation: Generation,
    size: &mut PtySize,
    rx: &mut mpsc::UnboundedReceiver<ShellCommand>,
    events: &mpsc::Sender<Event>,
    wake: &Arc<dyn Fn() + Send + Sync>,
) -> Option<String> {
    let control = launch.control();
    crate::presentlog::mark("connection-start");
    // A queued Open can already belong to a retired mode. Check the
    // window first, before even asking for a connection in that mode.
    let result = tokio::select! {
        biased;
        _ = events.closed() => return None,
        result = async { conn.result(conn.get(control)).await } => result,
    };
    let Connected { handle, bulk, uploads } = match result {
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
    if !control && let Err(e) = ch.request_pty(false, "xterm-256color", size.cols, size.rows, size.width, size.height, &[]).await {
        return Some(format!("ssh: {e}"));
    }
    let started = match launch {
        Shell::Control(cmd) | Shell::Direct(Some(cmd)) => ch.exec(false, cmd.as_str()).await,
        Shell::Direct(None) => ch.request_shell(false).await,
    };
    if let Err(e) = started {
        return Some(format!("ssh: {e}"));
    }
    crate::presentlog::mark("shell-started");
    let (mut rd, wr) = ch.split();
    // Closing a window can also interrupt a send to a full UI queue,
    // before we read the close from the command channel.
    let emit = async |event| {
        events.send(event).await.ok()?;
        wake();
        Some(())
    };
    if emit(Event::Started(generation)).await.is_none() {
        let _ = wr.close().await;
        return None;
    }
    // The SSH connection can outlive this shell. An upload belongs only
    // to the shell that will receive its paths.
    let session = Arc::new(());
    // Poll both directions independently. A large paste can wait for
    // remote window space while the program prints progress or exits.
    // Keep a single ordered writer, including across reads and resizes.
    let mut exit_code = None;
    let read = async {
        loop {
            let msg = rd.wait().await;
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
        Some(())
    };
    let write = async {
        let mut last_upload = HashMap::<u32, tokio::task::JoinHandle<()>>::new();
        loop {
            let cmd = recv_for(rx, generation, control).await;
            match cmd.filter(|_| !events.is_closed()) {
                Some(ShellCommand::Data(_, d)) => {
                    crate::presentlog::mark("ssh-write");
                    const CHUNK: usize = 32 * 1024;
                    if d.len() <= CHUNK {
                        wr.data_bytes(d).await?;
                    } else {
                        // Share the upload budget only for bulk input. A paste
                        // must not fill the connection ahead of other windows.
                        let up = bulk.borrow().clone();
                        for chunk in d.chunks(CHUNK) {
                            wr.data(chunk).await?;
                            up.sent(chunk.len() as u32).await;
                        }
                    }
                    crate::presentlog::mark("ssh-written");
                }
                Some(ShellCommand::Resize(s)) => {
                    *size = s;
                    if !control {
                        let _ = wr.window_change(s.cols, s.rows, s.width, s.height).await;
                    }
                }
                Some(ShellCommand::Upload(target, files)) => {
                    if target.generation != generation {
                        if emit(Event::Uploaded(target, Err("session changed".into()))).await.is_none() {
                            break;
                        }
                        continue;
                    }
                    let active = uploads.subscribe();
                    let (handle, bulk) = (handle.clone(), bulk.clone());
                    let (events, wake) = (events.clone(), wake.clone());
                    let owner = Arc::downgrade(&session);
                    // Transfer concurrently, but deliver paths to each pane
                    // in paste order. Other panes never wait on this one.
                    last_upload.retain(|_, task| !task.is_finished());
                    let previous = last_upload.remove(&target.pane);
                    let task = tokio::spawn(async move {
                        let result = upload(handle, bulk, files, owner).await;
                        drop(active);
                        if let Some(task) = previous {
                            let _ = task.await;
                        }
                        if events.send(Event::Uploaded(target, result)).await.is_ok() {
                            wake();
                        }
                    });
                    last_upload.insert(target.pane, task);
                }
                None => break,
            }
        }
        Ok::<_, russh::Error>(())
    };
    let closed = tokio::select! {
        _ = events.closed() => true,
        result = read => result.is_none(),
        result = write => result.is_ok(),
    };
    if closed {
        let _ = wr.close().await;
        return None;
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
                let Some(Connected { handle, bulk, .. }) = conn.current() else { continue }; // not connected: drop it
                tokio::spawn(async move {
                    if let Ok(ch) = handle.channel_open_direct_tcpip("127.0.0.1", port as u32, peer.ip().to_string(), peer.port() as u32).await {
                        let _ = sock.set_nodelay(true);
                        forward(sock, ch, bulk).await;
                    }
                });
            }
        });
    }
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
