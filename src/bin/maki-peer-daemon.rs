use std::{env, os::fd::RawFd};

use anyhow::{Context, Result, bail};
use maki_peer::daemon::singleton::{self, Layout};

#[tokio::main]
async fn main() -> Result<()> {
    let mut args = env::args().skip(1);
    match args.next().as_deref() {
        Some("ensure") => {
            let outcome = singleton::ensure_running(&Layout::resolve()).await?;
            println!("{outcome:?}");
            Ok(())
        }
        Some("run") => {
            let ready = ready_fd(&mut args)?;
            singleton::run(&Layout::resolve(), ready).await
        }
        Some(other) => bail!("unknown subcommand {other:?}"),
        None => bail!("usage: maki-peer-daemon ensure | run [--ready-fd FD]"),
    }
}

fn ready_fd(args: &mut impl Iterator<Item = String>) -> Result<Option<RawFd>> {
    match args.next().as_deref() {
        Some("--ready-fd") => {
            let fd = args.next().context("--ready-fd needs a number")?;
            Ok(Some(fd.parse().context("invalid ready fd")?))
        }
        Some(other) => bail!("unknown argument {other:?}"),
        None => Ok(None),
    }
}
