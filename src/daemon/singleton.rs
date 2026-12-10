//! One daemon per socket: the lock, the detached spawn, readiness and the
//! local socket every host on the machine shares.

use std::{
    fs::{File, OpenOptions, Permissions},
    io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::{fs::PermissionsExt, process::CommandExt},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
};

use super::{
    config::Config,
    mesh,
    node::Node,
    presence,
    spool::Spool,
    transport::{link::Link, ssh},
};

pub const SOCKET_NAME: &str = "daemon.sock";
pub const LINK_NAME: &str = "link.sock";
pub const LOCK_NAME: &str = "daemon.lock";

const READY_TIMEOUT: Duration = Duration::from_secs(10);
const PROBE_TIMEOUT: Duration = Duration::from_millis(250);
const READY_FALLBACK_TIMEOUT: Duration = Duration::from_secs(5);

/// Where the daemon's socket and lock live. Every host on the machine resolves
/// the same paths, so they reach the same daemon.
#[derive(Clone, Debug)]
pub struct Layout {
    pub runtime_dir: PathBuf,
    pub socket: PathBuf,
    pub link: PathBuf,
    pub lock: PathBuf,
}

impl Layout {
    pub fn resolve() -> Self {
        if let Some(dir) = std::env::var_os("MAKI_PEER_RUNTIME_DIR") {
            return Self::with_runtime_dir(dir);
        }
        let base = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("XDG_STATE_HOME").map(|p| PathBuf::from(p).join("maki")))
            .or_else(|| {
                std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state/maki"))
            })
            .unwrap_or_else(std::env::temp_dir);
        Self::with_runtime_dir(base.join("maki-peer"))
    }

    pub fn with_runtime_dir(dir: impl Into<PathBuf>) -> Self {
        let runtime_dir = dir.into();
        Self {
            socket: runtime_dir.join(SOCKET_NAME),
            link: runtime_dir.join(LINK_NAME),
            lock: runtime_dir.join(LOCK_NAME),
            runtime_dir,
        }
    }

    /// Shared SSH control socket, with `%C` left for ssh to expand.
    pub fn control_path(&self) -> PathBuf {
        self.runtime_dir.join("cm-%C")
    }

    fn prepare(&self) -> io::Result<()> {
        std::fs::create_dir_all(&self.runtime_dir)?;
        std::fs::set_permissions(&self.runtime_dir, Permissions::from_mode(0o700))
    }
}

/// The holder of the single-daemon lock. The lock file is deliberately left in
/// place: `flock` is released on close, and unlinking it would let a waiter on
/// the old inode and a newcomer on a fresh one both believe they hold it.
pub struct DaemonLock {
    _file: File,
}

impl DaemonLock {
    pub fn try_acquire(path: &Path) -> io::Result<Option<Self>> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(path)?;
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return Ok(Some(Self { _file: file }));
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::WouldBlock {
            Ok(None)
        } else {
            Err(err)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ensure {
    AlreadyRunning,
    Started,
}

/// Start the daemon if no live one answers, then return.
///
/// Safe to race: every caller may spawn a child, but only the one that takes
/// the lock serves, and the losers find the winner's socket.
pub async fn ensure_running(layout: &Layout) -> Result<Ensure> {
    layout.prepare().context("prepare the runtime directory")?;
    if probe(&layout.socket).await {
        return Ok(Ensure::AlreadyRunning);
    }
    let (child, ready) = spawn_detached().context("spawn the daemon")?;
    match wait_ready(&layout.socket, ready, READY_TIMEOUT).await {
        Ok(()) => Ok(Ensure::Started),
        Err(err) => {
            if probe(&layout.socket).await {
                Ok(Ensure::AlreadyRunning)
            } else {
                Err(err)
                    .with_context(|| format!("the daemon (pid {}) never became ready", child.id()))
            }
        }
    }
}

/// Serve the shared sockets until the process ends. Returns at once when
/// another daemon already holds the lock.
pub async fn run(
    layout: &Layout,
    ready: Option<RawFd>,
    spool: Spool,
    node: Node,
    config: Config,
) -> Result<()> {
    layout.prepare().context("prepare the runtime directory")?;
    let Some(_lock) = DaemonLock::try_acquire(&layout.lock).context("take the daemon lock")? else {
        return Ok(());
    };
    let control = bind(&layout.socket).context("bind the control socket")?;
    let links = bind(&layout.link).context("bind the link socket")?;
    signal_ready(ready);

    let control = tokio::spawn(control_loop(control, spool.clone(), node.clone()));
    let links = tokio::spawn(link_loop(links, spool.clone(), node.clone()));
    let mut dialers = Vec::new();
    for seed in config.transport.seeds.clone() {
        dialers.push(tokio::spawn(dial_loop(
            seed,
            config.clone(),
            layout.clone(),
            spool.clone(),
            node.clone(),
        )));
    }

    tokio::select! {
        result = control => result.context("control loop")??,
        result = links => result.context("link loop")??,
    }
    for dialer in dialers {
        dialer.abort();
    }
    Ok(())
}

/// The identity the daemon reports, for checking a machine's node.
pub async fn status(layout: &Layout) -> Result<String> {
    let mut stream = UnixStream::connect(&layout.socket)
        .await
        .with_context(|| format!("the daemon is not running on {}", layout.socket.display()))?;
    stream.write_all(b"status\n").await?;
    let mut reply = [0u8; 256];
    let n = stream.read(&mut reply).await?;
    Ok(String::from_utf8_lossy(&reply[..n]).trim_end().to_owned())
}

/// Pump stdin and stdout of a remote ssh command to the local daemon.
pub async fn bridge(layout: &Layout) -> Result<()> {
    let stream = UnixStream::connect(&layout.link)
        .await
        .with_context(|| format!("connect to {}", layout.link.display()))?;
    let (mut read, mut write) = stream.into_split();
    let mut stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let upstream = async {
        let copied = tokio::io::copy(&mut stdin, &mut write).await;
        let _ = write.shutdown().await;
        copied
    };
    tokio::try_join!(upstream, tokio::io::copy(&mut read, &mut stdout))?;
    Ok(())
}

/// Ask the daemon on `socket` whether it is alive.
pub async fn probe(socket: &Path) -> bool {
    let Ok(Ok(mut stream)) = tokio::time::timeout(PROBE_TIMEOUT, UnixStream::connect(socket)).await
    else {
        return false;
    };
    if stream.write_all(b"ping\n").await.is_err() {
        return false;
    }
    let mut reply = [0u8; 4];
    matches!(
        tokio::time::timeout(PROBE_TIMEOUT, stream.read_exact(&mut reply)).await,
        Ok(Ok(_)) if &reply == b"pong"
    )
}

fn bind(path: &Path) -> io::Result<UnixListener> {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, Permissions::from_mode(0o600))?;
    Ok(listener)
}

fn signal_ready(ready: Option<RawFd>) {
    if let Some(fd) = ready {
        let byte = [1u8];
        unsafe {
            libc::write(fd, byte.as_ptr().cast(), 1);
            libc::close(fd);
        }
    }
}

async fn control_loop(listener: UnixListener, spool: Spool, node: Node) -> io::Result<()> {
    loop {
        let (mut stream, _) = listener.accept().await?;
        let spool = spool.clone();
        let node = node.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 64];
            let Ok(n) = stream.read(&mut buf).await else {
                return;
            };
            let reply = if buf[..n].starts_with(b"ping") {
                "pong\n".to_owned()
            } else if buf[..n].starts_with(b"status") {
                let now = presence::now_secs();
                let counts = {
                    let spool = spool.clone();
                    let node = node.clone();
                    tokio::task::spawn_blocking(move || {
                        presence::live_owners(&spool, &node, now)
                            .map(|peers| (peers.local.len(), peers.remote.len()))
                    })
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .unwrap_or((0, 0))
                };
                let mut line = format!("node={}", node.id);
                if let Some(name) = &node.name {
                    line.push_str(&format!(" name={name}"));
                }
                line.push_str(&format!(" local={} remote={}\n", counts.0, counts.1));
                line
            } else {
                return;
            };
            let _ = stream.write_all(reply.as_bytes()).await;
        });
    }
}

async fn link_loop(listener: UnixListener, spool: Spool, node: Node) -> io::Result<()> {
    loop {
        let (stream, _) = listener.accept().await?;
        let spool = spool.clone();
        let node = node.clone();
        tokio::spawn(async move {
            let Ok(mut link) = Link::connect(stream, &node).await else {
                return;
            };
            let _ = mesh::run(&mut link, &spool, &node, mesh::PRESENCE_PERIOD).await;
        });
    }
}

async fn dial_loop(seed: String, config: Config, layout: Layout, spool: Spool, node: Node) {
    let mut backoff = Duration::from_secs(1);
    loop {
        let outcome = match ssh::spawn(
            &config.transport.ssh,
            &seed,
            &layout.control_path(),
            config.trust.strict,
        ) {
            Ok((child, io)) => {
                let outcome = async {
                    let mut link = Link::connect(io, &node).await?;
                    mesh::run(&mut link, &spool, &node, mesh::PRESENCE_PERIOD).await
                }
                .await;
                drop(child);
                outcome
            }
            Err(err) => Err(err),
        };
        if outcome.is_err() {
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(Duration::from_secs(60));
        } else {
            backoff = Duration::from_secs(1);
            tokio::time::sleep(backoff).await;
        }
    }
}

fn spawn_detached() -> Result<(Child, OwnedFd)> {
    let mut fds = [0i32; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error()).context("create the readiness pipe");
    }
    let (read_fd, write_fd) = (fds[0], fds[1]);
    unsafe {
        libc::fcntl(read_fd, libc::F_SETFD, libc::FD_CLOEXEC);
    }

    let exe = std::env::current_exe().context("locate the running daemon binary")?;
    let mut cmd = Command::new(exe);
    cmd.arg("run")
        .arg("--ready-fd")
        .arg(write_fd.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    unsafe {
        cmd.pre_exec(move || {
            let flags = libc::fcntl(write_fd, libc::F_GETFD);
            if flags >= 0 {
                libc::fcntl(write_fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC);
            }
            libc::setsid();
            Ok(())
        });
    }
    let child = cmd.spawn().context("start the daemon process")?;
    unsafe {
        libc::close(write_fd);
    }
    let ready = unsafe { OwnedFd::from_raw_fd(read_fd) };
    Ok((child, ready))
}

async fn wait_ready(socket: &Path, ready: OwnedFd, timeout: Duration) -> Result<()> {
    let mut file = tokio::fs::File::from_std(File::from(ready));
    let mut buf = [0u8; 1];
    match tokio::time::timeout(timeout, file.read(&mut buf)).await {
        Ok(Ok(1)) => Ok(()),
        _ => wait_for_socket(socket, READY_FALLBACK_TIMEOUT).await,
    }
}

async fn wait_for_socket(socket: &Path, timeout: Duration) -> Result<()> {
    let start = std::time::Instant::now();
    while start.elapsed() < timeout {
        if probe(socket).await {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    bail!("timed out waiting for {}", socket.display())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lock_holds_one_daemon_and_releases_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.lock");
        let first = DaemonLock::try_acquire(&path).unwrap();
        assert!(first.is_some());
        assert!(DaemonLock::try_acquire(&path).unwrap().is_none());
        drop(first);
        assert!(DaemonLock::try_acquire(&path).unwrap().is_some());
    }

    #[test]
    fn a_layout_keeps_the_socket_and_lock_together() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::with_runtime_dir(dir.path());
        assert_eq!(layout.socket, dir.path().join("daemon.sock"));
        assert_eq!(layout.link, dir.path().join("link.sock"));
        assert_eq!(layout.lock, dir.path().join("daemon.lock"));
        assert_eq!(layout.control_path(), dir.path().join("cm-%C"));
    }

    #[tokio::test]
    async fn probing_round_trips_with_a_live_listener() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::with_runtime_dir(dir.path());
        layout.prepare().unwrap();
        let listener = bind(&layout.socket).unwrap();
        let task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 64];
            let n = stream.read(&mut buf).await.unwrap();
            assert!(buf[..n].starts_with(b"ping"));
            stream.write_all(b"pong\n").await.unwrap();
        });
        assert!(probe(&layout.socket).await);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn status_reports_the_node_identity() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::with_runtime_dir(dir.path());
        layout.prepare().unwrap();
        let listener = bind(&layout.socket).unwrap();
        let node = Node {
            id: "node-a".to_owned(),
            name: Some("desk".to_owned()),
        };
        let serving = tokio::spawn(control_loop(
            listener,
            Spool::new(dir.path().join("spool")),
            node,
        ));
        assert_eq!(
            status(&layout).await.unwrap(),
            "node=node-a name=desk local=0 remote=0"
        );
        serving.abort();
    }

    #[tokio::test]
    async fn probing_a_missing_socket_is_false() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::with_runtime_dir(dir.path());
        assert!(!probe(&layout.socket).await);
    }
}
