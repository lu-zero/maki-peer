//! The SSH side of a peer link.
//!
//! The daemon dials `ssh host maki-peer-daemon bridge` and speaks framed
//! messages over the child's stdio. The far side runs `bridge`, which connects
//! to that machine's daemon socket. No daemon listens on TCP.

use std::{
    io,
    path::Path,
    pin::Pin,
    process::{Command, Stdio},
    task::{Context, Poll},
};

use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    process::{Child, ChildStdin, ChildStdout},
};

pub const REMOTE_COMMAND: &str = "maki-peer-daemon";

pub fn command(ssh: &str, host: &str, control: &Path, strict: bool) -> Command {
    let mut command = Command::new(ssh);
    command
        .arg("-T")
        .args(["-o", "BatchMode=yes"])
        .args([
            "-o",
            if strict {
                "StrictHostKeyChecking=yes"
            } else {
                "StrictHostKeyChecking=accept-new"
            },
        ])
        .args(["-o", "ControlMaster=auto"])
        .arg("-o")
        .arg(format!("ControlPath={}", control.display()))
        .args(["-o", "ControlPersist=60"])
        // Notice a link the network dropped silently: without this an idle
        // mesh link can hang until the next write fails.
        .args(["-o", "ServerAliveInterval=15"])
        .args(["-o", "ServerAliveCountMax=3"])
        // End the options: a host that starts with `-` is a host, not an option.
        .arg("--")
        .arg(host)
        .arg(REMOTE_COMMAND)
        .arg("bridge");
    command
}

/// Start one bridge. The child must stay alive while its io is in use.
pub fn spawn(ssh: &str, host: &str, control: &Path, strict: bool) -> io::Result<(Child, ChildIo)> {
    let mut command = tokio::process::Command::from(command(ssh, host, control, strict));
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = command.spawn()?;
    let stdin = child.stdin.take().expect("piped stdin");
    let stdout = child.stdout.take().expect("piped stdout");
    Ok((child, ChildIo { stdin, stdout }))
}

pub struct ChildIo {
    stdin: ChildStdin,
    stdout: ChildStdout,
}

impl AsyncRead for ChildIo {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stdout).poll_read(cx, buf)
    }
}

impl AsyncWrite for ChildIo {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().stdin).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stdin).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stdin).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(command: &Command) -> Vec<String> {
        command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn the_command_shares_a_control_master_and_runs_the_bridge() {
        let command = command(
            "ssh",
            "me@box2",
            Path::new("/run/user/1000/maki-peer/cm-%C"),
            false,
        );
        assert_eq!(command.get_program(), "ssh");
        let args = args(&command);
        assert!(args.contains(&"BatchMode=yes".to_owned()));
        assert!(args.contains(&"StrictHostKeyChecking=accept-new".to_owned()));
        assert!(args.contains(&"ControlPath=/run/user/1000/maki-peer/cm-%C".to_owned()));
        assert!(args.contains(&"ServerAliveInterval=15".to_owned()));
        assert!(args.contains(&"ServerAliveCountMax=3".to_owned()));
        assert!(args.windows(2).any(|pair| pair == ["--", "me@box2"]));
        assert!(
            args.windows(2)
                .any(|pair| pair == ["me@box2", "maki-peer-daemon"])
        );
        assert_eq!(args.last().unwrap(), "bridge");
    }

    #[test]
    fn strict_trust_requires_a_known_host() {
        let args = args(&command("ssh", "box", Path::new("/cm"), true));
        assert!(args.contains(&"StrictHostKeyChecking=yes".to_owned()));
    }
}
