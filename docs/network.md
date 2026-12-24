# Network peers

Status: design. This page describes how peers on different machines will find
each other and exchange mail. The local spool protocol does not change.

## Model

The network is a federated mesh. Each user on each machine runs one daemon,
and every host on that machine shares it along with the spool. A node owns the
peers that live on it, so a peer inbox exists on exactly one node. Presence is
replicated, messages are routed, and inbox files are never copied between
nodes.

## Node identity

`<spool>/node.json` holds a generated node id and an optional display name,
written once by the daemon and shared by all five hosts:

```json
{ "id": "9f2c...", "name": "desk" }
```

An SSH target is only an address.
The bridge handshake exchanges node ids, so reaching one machine by LAN name,
Tailscale name, or localhost collapses to one node instead of three.

## Transport

SSH stdio bridge. The daemon dials the peer with

```
ssh -T -o BatchMode=yes ... -- <host> maki-peer-daemon bridge
```

using a shared control master, and speaks length-prefixed JSON frames over the
SSH channel. The remote command connects to the peer daemon's local link
socket and pumps stdin and stdout to it. No daemon listens on TCP: sshd is the
only inbound surface, and SSH supplies authentication and encryption. This
follows the remote setup in jcode (`docs/SERVER_ARCHITECTURE.md`, "Local
client, remote server").

## Discovery

Discovery only supplies addresses:

- seeds from the config file, always available
- opt-in `Host` aliases from `~/.ssh/config`
- mDNS on the LAN, advertising the node id and SSH port
- Tailscale peers when `tailscale status --json` is available, which also
  handles NAT and subnet crossing

## Trust

Trust is delegated to SSH. The daemon runs with `BatchMode=yes` and never
bypasses host key verification. First contact uses
`StrictHostKeyChecking=accept-new` to pin the key, and a later mismatch fails
and is surfaced as a notice. `strict = true` in the config requires the key in
`known_hosts` before any connection. If SSH succeeds, the connection is
trusted; anything the remote user can do over SSH is already in scope.

## Presence

Each daemon pushes its local owner records to connected peers. The receiver
writes them into its own `owners/` directory with `last_seen` stamped from its
own clock, refreshing about every two seconds inside the fifteen second stale
window, and adds `origin.node`. On a lost connection it stops refreshing, so
remote peers age out through the existing rule. Clock skew does not affect
liveness. A local record always wins over a remote record with the same peer
id, and an existing remote record wins over a conflicting claim from a
different node, so one id cannot flip ownership between links.

## Messages

The daemon watches `inboxes/<peer>/`. For a peer whose presence names another
node it forwards the record with `remaining_ms = expires - now`, never the
absolute expiry. The receiver lands it as `expires = now + remaining_ms`, so
clock skew cancels out. It validates the record against what the hosts accept
and refuses anything they would drop, so the sender keeps it instead of
receiving an acknowledgement for a lost message. The message id is the file
name, which makes a retry idempotent. An acknowledgement names the recipient
and message id and deletes the sender copy. A message for a peer that is
unreachable waits until the peer returns or the message expires. Messages for
local peers are never forwarded.

Each link pings its peer every presence period and is dropped when nothing
arrives for ten periods, so a stuck link is redialed instead of blocking the
node forever. A fresh link from the same dialer replaces the old one.

## Delivery guarantees

At least once, the same contract the spool already has. A short seen ledger
bounds duplicates, and a daemon restart after a lost acknowledgement can
redeliver one message.

## Daemon lifecycle

Borrowed from jcode (`crates/jcode-app-core/src/server/socket.rs`):

- a socket-scoped `flock` lock, so there is one daemon per socket
- a detached child via `setsid`
- a readiness pipe, so the spawner waits for a real ready byte instead of
  polling
- a ping probe as a fallback, and stale socket reaping

The socket and lock live under `$XDG_RUNTIME_DIR/maki-peer/`. Each long-lived
plugin context calls `maki-peer-daemon ensure` once. The command starts the
daemon if needed and exits when the socket answers. Hooks never spawn it.

## Config

`$XDG_CONFIG_HOME/maki-peer/config.toml`:

```toml
[transport]
ssh = "ssh"
seeds = ["me@box2", "me@box3"]

[trust]
strict = false
```

The optional `name` in `<spool>/node.json` is the node's display name.

## Limits

- Same user only. The spool is per user, and a peer connection runs as that
  user.
- A peer id claimed by two nodes, for example a session resumed elsewhere,
  is ambiguous. The local record wins and the collision is logged.
- `same_dir_only` compares path strings, so the plugin copies should also
  compare `origin.node` once the field exists.
- A full mesh of SSH tunnels is meant for a handful of machines. Larger sets
  would need a gossip or hub layer.
- Message expiry is carried as a remaining duration, so clocks only need to
  be sane within one node.

## What does not change

The five hosts keep writing to and reading from the local spool with the same
records, claims, and delivery rules. The daemon is transport, not a second
source of truth.
