// The SSH connection: russh on its own thread (single-threaded tokio
// runtime). Output goes to the UI thread through a channel plus a wake-up
// callback; input and resizes come back through `Command`s. Reconnects 1s
// after the shell or the connection ends, like the old app.
use crate::known_hosts;
use base64::Engine;
use russh::ChannelMsg;
use russh::client;
use russh::keys::{PrivateKeyWithHashAlg, PublicKeyOrCertificate, load_secret_key};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;

pub enum Command {
    Data(Vec<u8>),
    Resize(u16, u16),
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

struct Handler {
    target: Target,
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
}

pub struct Ssh {
    pub tx: mpsc::UnboundedSender<Command>,
}

/// Start the connection thread. `output` receives server output; `wake` is
/// called after each send so the UI thread picks it up.
pub fn spawn(
    target: Target,
    exec: Option<String>,
    size: (u16, u16),
    output: std::sync::mpsc::Sender<Vec<u8>>,
    wake: impl Fn() + Send + 'static,
) -> Ssh {
    let (tx, mut rx) = mpsc::unbounded_channel::<Command>();
    std::thread::Builder::new()
        .name("ssh".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(async move {
                let mut size = size;
                loop {
                    let reason = session(&target, exec.as_deref(), &mut size, &mut rx, &output, &wake).await;
                    let Some(reason) = reason else { return }; // window closed
                    let _ = output.send(format!("\r\n\x1b[33m[{reason}, reconnecting in 1s...]\x1b[0m\r\n").into_bytes());
                    wake();
                    // Keep the latest size while waiting; input is dropped,
                    // as it was while ssh.exe was reconnecting.
                    let until = tokio::time::Instant::now() + Duration::from_secs(1);
                    while let Ok(cmd) = tokio::time::timeout_at(until, rx.recv()).await {
                        match cmd {
                            Some(Command::Resize(c, r)) => size = (c, r),
                            Some(Command::Data(_)) => {}
                            None => return,
                        }
                    }
                }
            });
        })
        .expect("spawn ssh thread");
    Ssh { tx }
}

// One connection and shell. Returns why it ended, or None when the UI is gone.
async fn session(
    target: &Target,
    exec: Option<&str>,
    size: &mut (u16, u16),
    rx: &mut mpsc::UnboundedReceiver<Command>,
    output: &std::sync::mpsc::Sender<Vec<u8>>,
    wake: &impl Fn(),
) -> Option<String> {
    let problem = Arc::new(Mutex::new(None));
    let config = Arc::new(client::Config {
        // Nagle would hold a keystroke while the previous one is unacked.
        nodelay: true,
        // The old app's ServerAliveInterval=1, ServerAliveCountMax=2: a dead
        // connection is noticed within ~3s.
        keepalive_interval: Some(Duration::from_secs(1)),
        keepalive_max: 2,
        ..Default::default()
    });
    let handler = Handler { target: target.clone(), problem: problem.clone() };
    let connect = client::connect(config, (target.host.as_str(), target.port), handler);
    let mut session = match tokio::time::timeout(Duration::from_secs(4), connect).await {
        Err(_) => return Some("ssh: connection timed out".into()),
        Ok(Err(e)) => return Some(problem.lock().unwrap().take().unwrap_or_else(|| format!("ssh: {e}"))),
        Ok(Ok(s)) => s,
    };

    // The user's default keys in OpenSSH's order; passphrase-protected ones are skipped.
    let home = std::path::PathBuf::from(std::env::var("USERPROFILE").unwrap_or_default());
    let mut authed = false;
    for name in ["id_rsa", "id_ecdsa", "id_ed25519"] {
        let Ok(key) = load_secret_key(home.join(".ssh").join(name), None) else { continue };
        let hash = session.best_supported_rsa_hash().await.ok().flatten().flatten();
        if let Ok(r) = session.authenticate_publickey(&target.user, PrivateKeyWithHashAlg::new(Arc::new(key), hash)).await {
            if r.success() {
                authed = true;
                break;
            }
        }
    }
    if !authed {
        return Some("ssh: authentication failed".into());
    }

    let ch = match session.channel_open_session().await {
        Ok(ch) => ch,
        Err(e) => return Some(format!("ssh: {e}")),
    };
    if let Err(e) = ch.request_pty(false, "xterm-256color", size.0 as u32, size.1 as u32, 0, 0, &[]).await {
        return Some(format!("ssh: {e}"));
    }
    let started = match exec {
        Some(cmd) => ch.exec(false, cmd).await,
        None => ch.request_shell(false).await,
    };
    if let Err(e) = started {
        return Some(format!("ssh: {e}"));
    }
    let (mut rd, wr) = ch.split();
    let mut exit_code = None;
    loop {
        tokio::select! {
            msg = rd.wait() => match msg {
                Some(ChannelMsg::Data { data }) | Some(ChannelMsg::ExtendedData { data, .. }) => {
                    let _ = output.send(data.to_vec());
                    wake();
                }
                Some(ChannelMsg::ExitStatus { exit_status }) => exit_code = Some(exit_status),
                Some(ChannelMsg::Close) | None => break,
                _ => {}
            },
            cmd = rx.recv() => match cmd {
                Some(Command::Data(d)) => {
                    if wr.data(&d[..]).await.is_err() {
                        break;
                    }
                }
                Some(Command::Resize(c, r)) => {
                    *size = (c, r);
                    let _ = wr.window_change(c as u32, r as u32, 0, 0).await;
                }
                None => return None,
            },
        }
    }
    Some(match exit_code {
        Some(code) => format!("shell exited with code {code}"),
        None => "connection lost".to_string(),
    })
}
