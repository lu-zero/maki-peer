- Tool names differ by harness. Maki and OpenCode use `peer_list`, `peer_send`
  and `peer_broadcast`; Grok prefixes them with `peer__`; Vibe with `mcp_peer.`;
  Claude Code with `mcp__plugin_maki-peer_peer__`. Use the names your harness
  exposes.
- Delivery differs by host. Maki and Claude Code start an idle session for
  `wake: true`; OpenCode resumes on every delivery, so `wake` changes nothing
  there; Grok and Vibe attach the note to the next turn without starting one.
- A peer is started by the user in its own directory, except on Maki where
  `peer_spawn` starts one in a detached tmux session. On Maki, `monitor_list`
  dumps every past monitor with no arguments; pass an offset or filter first.
- The OpenCode bash tool mangles `cd X; a; b`; use its `workdir` parameter.
