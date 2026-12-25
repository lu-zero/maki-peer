use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

mod common;

use maki_agent::tools::ToolRegistry;
use maki_agent::{SessionMailbox, SpanStyle};
use maki_lua::test_support::fire_autocmd;
use maki_lua::{
    ChatItemStatus, Key, ModelRequest, PluginHost, PluginPermissions, SessionRequest, UiAction,
    UiReply, WinEvent,
};
use maki_storage::id::{MakiId, SessionRef};
use serde_json::json;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::oneshot;

const PLUGIN_NAME: &str = "maki-peer";
const MODEL_SPEC: &str = "zai/glm-5.3-flash";
const SESSION_CWD: &str = "/tmp/maki-peer-session";
const SESSION_TITLE: &str = "watching the review";

// One id per served host, in serve order. A session-scoped plugin acts as the
// session its tool context names, so exec_tool claims the first served host's
// id, which is where every test sends from.
static TEST_SESSIONS: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn first_test_session() -> String {
    TEST_SESSIONS
        .lock()
        .unwrap()
        .first()
        .expect("serve_ui_actions must run before exec_tool")
        .clone()
}

fn plugin_host(root: &Path) -> (Arc<ToolRegistry>, PluginHost) {
    let registry = Arc::new(ToolRegistry::new());
    let host = PluginHost::new(Arc::clone(&registry)).unwrap();
    host.load_package(
        PLUGIN_NAME,
        root,
        PluginPermissions::trusted(),
        Default::default(),
    )
    .unwrap();
    (registry, host)
}

/// The grants a local pack really runs with: what its own plugin.toml asks
/// for, deny by default the way the pack loader reads a manifest. Loading
/// with `trusted()` would hide a capability the manifest forgot, which is
/// how a wake delivery can pass here and fail in the field.
fn manifest_permissions() -> PluginPermissions {
    let manifest = fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("plugin.toml"))
        .expect("plugin.toml should be readable");
    let mut section = "";
    let mut names = Vec::new();
    for line in manifest.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            section = line;
        } else if section == "[permissions]"
            && let Some((key, value)) = line.split_once('=')
            && value.trim() == "true"
        {
            names.push(key.trim());
        }
    }
    PluginPermissions::from_approved(names)
}

/// The host hands its UI action receiver out once, so a test takes it before
/// anything else does.
fn ui_actions(host: &mut PluginHost) -> UnboundedReceiver<UiAction> {
    host.take_ui_action_rx()
        .expect("the host keeps a UI receiver until a test takes it")
}

/// Answer `maki.model.get` roundtrips the way the UI event loop would, and
/// forward every other action for the assertions to observe.
fn serve_ui_actions(rx: UnboundedReceiver<UiAction>, title: &str) -> mpsc::Receiver<UiAction> {
    serve_ui_actions_with(rx, title, true)
}

/// A UI that is attached but not answering `session.read`, which is what a busy
/// loop looks like: `open_editor` holds the event loop for as long as it is up,
/// and `ui_roundtrip` carries no deadline on purpose.
fn serve_ui_actions_ignoring_reads(
    rx: UnboundedReceiver<UiAction>,
    title: &str,
) -> mpsc::Receiver<UiAction> {
    serve_ui_actions_with(rx, title, false)
}

fn serve_ui_actions_with(
    mut rx: UnboundedReceiver<UiAction>,
    title: &str,
    answer_reads: bool,
) -> mpsc::Receiver<UiAction> {
    let (forward_tx, forward_rx) = mpsc::channel();
    let session = {
        let mut sessions = TEST_SESSIONS.lock().unwrap();
        sessions.push(MakiId::generate().to_string());
        sessions[0].clone()
    };
    let title = title.to_owned();
    std::thread::spawn(move || {
        // Reply channels for reads we refuse to answer, kept alive on purpose.
        // Dropping one makes recv_async fail at once with UI_DROPPED_ERR, so a
        // dropped channel models a torn down UI, not a busy one. A busy loop
        // keeps the channel open and simply never replies, and only that parks.
        let mut held: Vec<oneshot::Sender<UiReply>> = Vec::new();
        while let Some(action) = smol::block_on(rx.recv()) {
            match action {
                UiAction::Model {
                    req: ModelRequest::Get,
                    reply_tx,
                } => {
                    let _ = reply_tx.send(Ok(json!({ "spec": MODEL_SPEC })));
                }
                // session.current and session.read both answer from the UI
                // event loop and have no deadline on purpose, so leaving them
                // unanswered parks the poll thread rather than failing it.
                // Answering them is what lets the refresh path run at all.
                UiAction::Session {
                    req: SessionRequest::Current,
                    reply_tx,
                } => {
                    let _ = reply_tx.send(Ok(json!(session)));
                }
                UiAction::Session {
                    req: SessionRequest::Read { .. },
                    reply_tx,
                } => {
                    if answer_reads {
                        let _ = reply_tx.send(Ok(json!({
                            "id": session,
                            "cwd": SESSION_CWD,
                            "model": MODEL_SPEC,
                            "status": "working",
                            "title": title,
                        })));
                    } else {
                        held.push(reply_tx);
                    }
                }
                other => {
                    let _ = forward_tx.send(other);
                }
            }
        }
    });
    forward_rx
}

fn exec_tool(
    registry: &ToolRegistry,
    name: &str,
    input: serde_json::Value,
) -> Result<String, String> {
    let entry = registry
        .get(name)
        .unwrap_or_else(|| panic!("tool {name} not registered"));
    let invocation = entry.tool.parse(&input).expect("parse failed");
    let mut context = maki_agent::tools::test_support::stub_ctx(&maki_agent::AgentMode::Build);
    context.session_id = Some(SessionRef::from_id(
        first_test_session().parse::<MakiId>().unwrap(),
    ));
    smol::block_on(async { invocation.execute(&context).await })
        .output
        .map_or_else(Err, |output| match output {
            maki_agent::ToolOutput::Plain(text) => Ok(text.text),
            other => panic!("unexpected output: {other:?}"),
        })
}

fn exec_tool_as(
    reg: &ToolRegistry,
    name: &str,
    input: serde_json::Value,
    session_index: usize,
) -> Result<String, String> {
    let entry = reg
        .get(name)
        .unwrap_or_else(|| panic!("tool {name} not registered"));
    let invocation = entry.tool.parse(&input).expect("parse failed");
    let mut context = maki_agent::tools::test_support::stub_ctx(&maki_agent::AgentMode::Build);
    let session = TEST_SESSIONS
        .lock()
        .unwrap()
        .get(session_index)
        .expect("serve_ui_actions must run for this host first")
        .clone();
    context.session_id = Some(SessionRef::from_id(session.parse::<MakiId>().unwrap()));
    smol::block_on(async { invocation.execute(&context).await })
        .output
        .map_or_else(Err, |output| match output {
            maki_agent::ToolOutput::Plain(text) => Ok(text.text),
            other => panic!("unexpected output: {other:?}"),
        })
}

fn owner_ids(state: &Path) -> Vec<String> {
    let mut ids = fs::read_dir(state.join("peers/owners"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().and_then(|value| value.to_str()) == Some("json"))
        .map(|path| path.file_stem().unwrap().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    ids.sort();
    ids
}

fn wait_for_model(state: &Path, id: &str) {
    let path = state.join("peers/owners").join(format!("{id}.json"));
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(text) = fs::read_to_string(&path)
            && text.contains(MODEL_SPEC)
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "owner record never gained the model"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn wait_for_mailbox(mailbox: &SessionMailbox) -> String {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let messages = mailbox.drain();
        if let Some(message) = messages.first() {
            return message
                .user_text()
                .expect("peer message should be an observation")
                .to_owned();
        }
        assert!(Instant::now() < deadline, "peer message did not arrive");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The done step of a delivered message, skipping the running one that opens
/// it. The detail carries the message, the label carries the sender.
fn wait_for_step(forward: &mpsc::Receiver<UiAction>) -> String {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let action = forward
            .recv_timeout(Duration::from_secs(5))
            .expect("an arriving message should show a step");
        let UiAction::ChatItem { item, .. } = action else {
            assert!(
                Instant::now() < deadline,
                "no step arrived for the delivered message"
            );
            continue;
        };
        if item.status == ChatItemStatus::Running {
            continue;
        }
        assert_eq!(item.status, ChatItemStatus::Done);
        return item.detail.unwrap_or_default();
    }
}

/// Wait for the record to publish `expected` as its directory. The refresh
/// that does it is also what tells the plugin which session is focused.
fn wait_for_cwd(state: &Path, id: &str, expected: &str) {
    let path = state.join("peers/owners").join(format!("{id}.json"));
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(text) = fs::read_to_string(&path)
            && let Ok(record) = serde_json::from_str::<serde_json::Value>(&text)
            && record["cwd"] == expected
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "record never gained the session directory"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Each test gets its own process under nextest, which is what lets several
/// tests in this binary redirect the process-wide XDG environment.
/// Writes a spool record by hand, so the receiving side is exercised against a
/// file it did not produce itself.
fn write_inbound(state: &Path, id: &str, message: serde_json::Value) -> PathBuf {
    let inbox = state.join("peers/inboxes").join(id);
    fs::create_dir_all(&inbox).unwrap();
    let path = inbox.join(format!("{}.json", message["id"].as_str().unwrap()));
    fs::write(&path, serde_json::to_vec(&message).unwrap()).unwrap();
    path
}

fn inbound(to: &str, body: &str, session: Option<&str>, origin: Option<&str>) -> serde_json::Value {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let mut message = json!({
        "protocol": 1,
        "id": format!("remote-{body}"),
        "from": "mk-remote",
        "from_name": "remote-host",
        "to": to,
        "kind": "observation",
        "body": body,
        "created": now,
        "expires": now + 300,
    });
    if let Some(session) = session {
        message["session"] = json!(session);
    }
    if let Some(host) = origin {
        message["origin"] = json!({ "host": host });
    }
    message
}

/// The same message with a topic, which is what a sender writes when it says
/// what the message is about.
fn inbound_with_topic(
    to: &str,
    body: &str,
    topic: &str,
    session: Option<&str>,
    origin: Option<&str>,
) -> serde_json::Value {
    let mut message = inbound(to, body, session, origin);
    message["topic"] = json!(topic);
    message
}

#[test]
fn peer_command_opens_a_list_window() {
    let (_temp, _state) = common::isolated_state();

    let (registry, mut host) = plugin_host(Path::new(env!("CARGO_MANIFEST_DIR")));
    let forward = serve_ui_actions(ui_actions(&mut host), SESSION_TITLE);
    exec_tool(&registry, "peer_list", json!({})).unwrap();

    host.event_handle().run_command(
        Arc::from(PLUGIN_NAME),
        Arc::from("/peer"),
        "list".to_owned(),
        0,
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let action = forward
            .recv_timeout(Duration::from_secs(5))
            .expect("the /peer command should open a list window");
        let UiAction::OpenWin { buf, .. } = action else {
            assert!(
                Instant::now() < deadline,
                "the /peer command never opened a window"
            );
            continue;
        };
        let text = buf
            .read()
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.text.as_str())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            text.contains("via maki") && text.contains("(you)"),
            "the window should hold the shared list lines, got: {text}"
        );
        assert!(
            !text.contains("Local peer:"),
            "the header line is gone, got: {text}"
        );
        break;
    }

    drop(host);
}

#[test]
fn peer_command_picks_a_peer_and_sends_a_message() {
    let (_temp, state) = common::isolated_state();
    let (registry, mut host) = plugin_host(Path::new(env!("CARGO_MANIFEST_DIR")));
    let forward = serve_ui_actions(ui_actions(&mut host), SESSION_TITLE);
    exec_tool(&registry, "peer_list", json!({})).unwrap();
    write_owner(
        &state,
        &owner_record(
            "oc-target0001",
            "opencode-target",
            1,
            Some("/work/target"),
            Some("zai/glm-5"),
        ),
    );

    let recv_win = |forward: &mpsc::Receiver<UiAction>| {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let action = forward
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("the /peer command should open a window");
            if let UiAction::OpenWin {
                buf,
                config,
                event_tx,
                cmd_rx,
                ..
            } = action
            {
                return (buf, config, event_tx, cmd_rx);
            }
        }
    };

    host.event_handle()
        .run_command(Arc::from(PLUGIN_NAME), Arc::from("/peer"), String::new(), 0);
    let (buf, config, event_tx, cmd_rx) = recv_win(&forward);
    let _picker_cmd_rx = cmd_rx;
    let title = config.title.clone();
    assert!(title.contains("Peers (1)"), "picker title: {title:?}");
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut text = String::new();
    while Instant::now() < deadline && text.is_empty() {
        text = buf
            .read()
            .iter()
            .flat_map(|line| line.spans.iter())
            .map(|span| span.text.as_str())
            .collect();
        if text.is_empty() {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    assert!(text.contains("opencode-target"), "picker rows: {text}");
    assert!(text.contains("oc-t"), "picker rows: {text}");

    event_tx
        .send(WinEvent::Key {
            key: Key::parse("<CR>").unwrap(),
        })
        .unwrap();
    let (buf, config, event_tx, cmd_rx) = recv_win(&forward);
    let _composer_cmd_rx = cmd_rx;
    let title = config.title.clone();
    assert!(title.contains("Message"), "composer title: {title:?}");
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut composer_text = String::new();
    while Instant::now() < deadline && composer_text.is_empty() {
        composer_text = buf
            .read()
            .iter()
            .flat_map(|line| line.spans.iter())
            .map(|span| span.text.as_str())
            .collect();
        if composer_text.is_empty() {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    assert!(
        composer_text.contains('❯'),
        "composer prompt: {composer_text:?}"
    );
    assert!(
        buf.read()
            .iter()
            .flat_map(|line| line.spans.iter())
            .any(|span| span.style == SpanStyle::Named("cursor".to_owned())),
        "the composer should show the text cursor"
    );

    for ch in "hello".chars() {
        event_tx
            .send(WinEvent::Key {
                key: Key::parse(&ch.to_string()).unwrap(),
            })
            .unwrap();
    }
    event_tx
        .send(WinEvent::Key {
            key: Key::parse("<CR>").unwrap(),
        })
        .unwrap();

    let inbox = state.join("peers/inboxes/oc-target0001");
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut queued = None;
    while Instant::now() < deadline && queued.is_none() {
        if let Ok(entries) = fs::read_dir(&inbox) {
            for entry in entries.flatten() {
                if entry.path().extension().and_then(|ext| ext.to_str()) == Some("json")
                    && let Ok(text) = fs::read_to_string(entry.path())
                {
                    queued = Some(text);
                }
            }
        }
        if queued.is_none() {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    let queued = queued.expect("the picked peer should receive a message");
    let value: serde_json::Value = serde_json::from_str(&queued).unwrap();
    assert_eq!(value["to"], json!("oc-target0001"));
    assert_eq!(value["body"], json!("hello"));
    assert_eq!(value["kind"], json!("observation"));
    drop(host);
}

#[test]
fn peer_window_uses_styled_columns() {
    let (_temp, state) = common::isolated_state();
    let (registry, mut host) = plugin_host(Path::new(env!("CARGO_MANIFEST_DIR")));
    let forward = serve_ui_actions(ui_actions(&mut host), SESSION_TITLE);
    exec_tool(&registry, "peer_list", json!({})).unwrap();

    let mut working = owner_record(
        "oc-working",
        "opencode-working",
        1,
        Some("/work/a"),
        Some("zai/glm-5"),
    );
    working["status"] = json!("working");
    write_owner(&state, &working);
    let mut waiting = owner_record(
        "oc-waiting",
        "opencode-waiting",
        1,
        Some("/work/b"),
        Some("zai/glm-5"),
    );
    waiting["status"] = json!("needs_input");
    write_owner(&state, &waiting);
    write_owner(
        &state,
        &owner_record("oc-a", "opencode-a", 1, Some("/work/a"), Some("zai/glm-5")),
    );
    write_owner(
        &state,
        &owner_record("oc-b", "opencode-b", 1, Some("/work/b"), Some("zai/glm-5")),
    );
    write_owner(
        &state,
        &owner_record("oc-c", "opencode-c", 1, Some("/work/c"), Some("zai/glm-5")),
    );

    host.event_handle().run_command(
        Arc::from(PLUGIN_NAME),
        Arc::from("/peer"),
        "list".to_owned(),
        0,
    );
    let action = forward
        .recv_timeout(Duration::from_secs(5))
        .expect("the /peer command should open a list window");
    let UiAction::OpenWin { buf, .. } = action else {
        panic!("the /peer command should open a list window");
    };
    let lines = buf.read();
    let styled = |needle: &str| {
        lines.iter().find_map(|line| {
            let text: String = line.spans.iter().map(|span| span.text.as_str()).collect();
            if text.contains(needle) {
                line.spans
                    .iter()
                    .find(|span| span.style != SpanStyle::Default)
                    .map(|span| span.style.clone())
            } else {
                None
            }
        })
    };
    assert!(
        styled("peers:").is_some(),
        "the count line should be styled"
    );
    assert!(
        styled("working").is_some(),
        "working status should be styled"
    );
    assert!(
        styled("needs_input").is_some(),
        "waiting status should be styled"
    );
    assert!(
        styled("/work/a:").is_some(),
        "group headings should be styled"
    );

    let rows: Vec<String> = lines
        .iter()
        .map(|line| line.spans.iter().map(|span| span.text.as_str()).collect())
        .collect();
    let active = rows.iter().position(|row| row.contains("working")).unwrap();
    let detail = &rows[active + 1];
    assert!(
        detail.contains("zai/glm-5") && detail.contains("via maki"),
        "the detail line holds the model and host: {detail:?}"
    );
    assert!(
        !rows[active].contains("zai/glm-5"),
        "the summary line does not repeat the model: {:?}",
        rows[active]
    );
    drop(host);
}

#[test]
fn the_peer_window_shows_the_full_title() {
    let (_temp, state) = common::isolated_state();
    let (registry, mut host) = plugin_host(Path::new(env!("CARGO_MANIFEST_DIR")));
    let forward = serve_ui_actions(ui_actions(&mut host), SESSION_TITLE);
    exec_tool(&registry, "peer_list", json!({})).unwrap();

    let title = format!("{} tail", "a".repeat(40));
    let mut record = owner_record("oc-long", "opencode-long", 1, Some("/work"), None);
    record["title"] = json!(title);
    write_owner(&state, &record);

    let tool = exec_tool(&registry, "peer_list", json!({})).unwrap();
    assert!(
        !tool.contains(&title),
        "the tool keeps its short title: {tool}"
    );

    host.event_handle().run_command(
        Arc::from(PLUGIN_NAME),
        Arc::from("/peer"),
        "list".to_owned(),
        0,
    );
    let action = forward
        .recv_timeout(Duration::from_secs(5))
        .expect("the /peer command should open a list window");
    let UiAction::OpenWin { buf, .. } = action else {
        panic!("the /peer command should open a list window");
    };
    let text: String = buf
        .read()
        .iter()
        .flat_map(|line| line.spans.iter())
        .map(|span| span.text.as_str())
        .collect();
    assert!(
        text.contains(&title),
        "the float keeps the full title: {text}"
    );
    drop(host);
}

/// Build a presence record the way another host would write it.
fn owner_record(
    id: &str,
    name: &str,
    age_secs: i64,
    cwd: Option<&str>,
    model: Option<&str>,
) -> serde_json::Value {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let mut record = json!({
        "protocol": 1,
        "id": id,
        "name": name,
        "started": now - 3600,
        "last_seen": now - age_secs,
        "status": "idle",
    });
    if let Some(cwd) = cwd {
        record["cwd"] = json!(cwd);
    }
    if let Some(model) = model {
        record["model"] = json!(model);
    }
    record
}

fn write_owner(state: &Path, record: &serde_json::Value) {
    let dir = state.join("peers/owners");
    fs::create_dir_all(&dir).unwrap();
    let id = record["id"].as_str().unwrap();
    fs::write(
        dir.join(format!("{id}.json")),
        serde_json::to_vec(record).unwrap(),
    )
    .unwrap();
}

fn queued_count(dir: &Path) -> usize {
    fs::read_dir(dir)
        .map(|entries| entries.count())
        .unwrap_or(0)
}

fn cwd() -> String {
    std::env::current_dir()
        .unwrap()
        .to_string_lossy()
        .trim_end_matches('/')
        .to_owned()
}

#[test]
fn a_name_suffix_resolves_to_a_peer() {
    let (_temp, state) = common::isolated_state();
    let (registry, mut host) = plugin_host(Path::new(env!("CARGO_MANIFEST_DIR")));
    let _ = serve_ui_actions(ui_actions(&mut host), SESSION_TITLE);
    exec_tool(&registry, "peer_list", json!({})).unwrap();

    write_owner(
        &state,
        &owner_record("oc-abc123def4567890", "opencode-072f28", 1, None, None),
    );
    let out = exec_tool(
        &registry,
        "peer_send",
        json!({ "peer_id": "072f28", "message": "suffix works" }),
    )
    .unwrap();
    assert!(out.contains("Queued peer message"), "got: {out}");
    assert!(out.contains("oc-abc123def4567890"), "got: {out}");
    drop(host);
}

#[test]
fn an_id_abbreviation_grows_until_the_peers_differ() {
    let (_temp, state) = common::isolated_state();
    let (registry, mut host) = plugin_host(Path::new(env!("CARGO_MANIFEST_DIR")));
    let _ = serve_ui_actions(ui_actions(&mut host), SESSION_TITLE);
    exec_tool(&registry, "peer_list", json!({})).unwrap();

    let twins = ["oc-abc123def4567890", "oc-abc123def4567899"];
    for id in twins {
        write_owner(&state, &owner_record(id, "opencode-072f28", 1, None, None));
    }
    let out = exec_tool(&registry, "peer_list", json!({})).unwrap();
    for id in twins {
        let line = out
            .lines()
            .find(|line| line.contains(&format!("{id}  ")))
            .unwrap_or_else(|| panic!("twins collide, the display must widen, got: {out}"));
        let shown = line[2..]
            .split("  ")
            .next()
            .expect("every line starts with the id column");
        assert!(
            id.starts_with(shown) && shown.len() > 4,
            "{id} must be shown past the floor to stay unique, got: {shown}"
        );
    }
    assert!(
        twins.iter().all(|id| !out
            .lines()
            .any(|line| line.starts_with(&format!("- {}  ", &id[..4])))),
        "two peers sharing a prefix must not both sit at the floor, got: {out}"
    );
    drop(host);
}

#[test]
fn an_id_prefix_resolves_to_a_peer() {
    let (_temp, state) = common::isolated_state();
    let (registry, mut host) = plugin_host(Path::new(env!("CARGO_MANIFEST_DIR")));
    let _ = serve_ui_actions(ui_actions(&mut host), SESSION_TITLE);
    exec_tool(&registry, "peer_list", json!({})).unwrap();

    write_owner(
        &state,
        &owner_record("oc-abc123def4567890", "opencode-072f28", 1, None, None),
    );
    let out = exec_tool(
        &registry,
        "peer_send",
        json!({ "peer_id": "oc-abc123", "message": "prefix works" }),
    )
    .unwrap();
    assert!(out.contains("Queued peer message"), "got: {out}");
    drop(host);
}

#[test]
fn an_unmatched_target_lists_the_candidates() {
    let (_temp, state) = common::isolated_state();
    let (registry, mut host) = plugin_host(Path::new(env!("CARGO_MANIFEST_DIR")));
    let _ = serve_ui_actions(ui_actions(&mut host), SESSION_TITLE);
    exec_tool(&registry, "peer_list", json!({})).unwrap();

    write_owner(
        &state,
        &owner_record("oc-abc123def4567890", "opencode-072f28", 1, None, None),
    );
    let err = exec_tool(
        &registry,
        "peer_send",
        json!({ "peer_id": "nosuch", "message": "hello" }),
    )
    .unwrap_err();
    assert!(
        err.contains(
            "no live peer matches \"nosuch\"; pass one of: opencode-072f28 [oc-abc123def4567890]"
        ),
        "got: {err}"
    );
    drop(host);
}

#[test]
fn an_ambiguous_target_reports_every_match() {
    let (_temp, state) = common::isolated_state();
    let (registry, mut host) = plugin_host(Path::new(env!("CARGO_MANIFEST_DIR")));
    let _ = serve_ui_actions(ui_actions(&mut host), SESSION_TITLE);
    exec_tool(&registry, "peer_list", json!({})).unwrap();

    write_owner(
        &state,
        &owner_record("oc-1111111111111111", "opencode:aaaaaa", 1, None, None),
    );
    write_owner(
        &state,
        &owner_record("oc-1111111111111112", "opencode:bbbbbb", 1, None, None),
    );
    let err = exec_tool(
        &registry,
        "peer_send",
        json!({ "peer_id": "oc-1111", "message": "hello" }),
    )
    .unwrap_err();
    assert!(
        err.contains("\"oc-1111\" matches 2 peers: opencode:aaaaaa [oc-1111111111111111], opencode:bbbbbb [oc-1111111111111112]"),
        "got: {err}"
    );
    drop(host);
}

#[test]
fn a_stale_match_says_the_peer_may_have_exited() {
    let (_temp, state) = common::isolated_state();
    let (registry, mut host) = plugin_host(Path::new(env!("CARGO_MANIFEST_DIR")));
    let _ = serve_ui_actions(ui_actions(&mut host), SESSION_TITLE);
    exec_tool(&registry, "peer_list", json!({})).unwrap();

    write_owner(
        &state,
        &owner_record("oc-abc123def4567890", "opencode-072f28", 90, None, None),
    );
    let err = exec_tool(
        &registry,
        "peer_send",
        json!({ "peer_id": "072f28", "message": "hello" }),
    )
    .unwrap_err();
    assert!(
        err.contains("peer opencode-072f28 [oc-abc123def4567890] last refreshed")
            && err.contains("it may have exited"),
        "got: {err}"
    );
    drop(host);
}

#[test]
fn the_presence_record_carries_the_working_directory() {
    let (_temp, state) = common::isolated_state();
    let (registry, mut host) = plugin_host(Path::new(env!("CARGO_MANIFEST_DIR")));
    let _ = serve_ui_actions(ui_actions(&mut host), SESSION_TITLE);
    exec_tool(&registry, "peer_list", json!({})).unwrap();
    let id = owner_ids(&state)
        .into_iter()
        .next()
        .expect("peer should register");

    let record: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(state.join("peers/owners").join(format!("{id}.json"))).unwrap(),
    )
    .unwrap();
    assert_eq!(record["protocol"], 1, "the protocol version must not move");
    assert_eq!(
        record["cwd"],
        json!(cwd()),
        "the record should name the project directory"
    );
    drop(host);
}

#[test]
fn the_list_marks_local_and_same_dir() {
    let (_temp, state) = common::isolated_state();
    let (registry, mut host) = plugin_host(Path::new(env!("CARGO_MANIFEST_DIR")));
    let _ = serve_ui_actions(ui_actions(&mut host), SESSION_TITLE);
    exec_tool(&registry, "peer_list", json!({})).unwrap();

    write_owner(
        &state,
        &owner_record(
            "oc-abc123def4567890",
            "opencode-072f28",
            1,
            Some(&format!("{}/", cwd())),
            Some("zai/glm-5"),
        ),
    );
    let out = exec_tool(&registry, "peer_list", json!({})).unwrap();
    let line = out
        .lines()
        .find(|line| line.starts_with("- oc-a  "))
        .unwrap_or_else(|| panic!("got: {out}"));
    assert_eq!(
        line,
        format!("- oc-a  idle  zai/glm-5  -  {}/  via maki", cwd()),
        "got: {line}"
    );
    let own = out
        .lines()
        .find(|line| line.contains("(you)"))
        .unwrap_or_else(|| panic!("got: {out}"));
    assert!(
        own.starts_with("- mk-"),
        "the id column is the shortest non-colliding prefix, got: {own}"
    );
    assert!(
        !own.contains("(other dir)"),
        "the session that asked is trivially in its own directory, got: {own}"
    );
    assert!(own.contains("  via maki  "), "got: {own}");
    drop(host);
}

#[test]
fn a_large_list_groups_idle_peers_by_directory() {
    let (_temp, state) = common::isolated_state();
    let (registry, mut host) = plugin_host(Path::new(env!("CARGO_MANIFEST_DIR")));
    let _ = serve_ui_actions(ui_actions(&mut host), SESSION_TITLE);
    exec_tool(&registry, "peer_list", json!({})).unwrap();

    let mut active = owner_record(
        "oc-active",
        "opencode-active",
        1,
        Some("/work/a"),
        Some("zai/glm-5"),
    );
    active["status"] = json!("working");
    write_owner(&state, &active);
    write_owner(
        &state,
        &owner_record("oc-a", "opencode-a", 1, Some("/work/a"), None),
    );
    write_owner(
        &state,
        &owner_record("oc-b", "opencode-b", 1, Some("/work/b"), None),
    );
    write_owner(
        &state,
        &owner_record("oc-c", "opencode-c", 1, Some("/work/b"), None),
    );
    write_owner(
        &state,
        &owner_record("oc-d", "opencode-d", 1, Some("/work/c"), None),
    );

    let out = exec_tool(&registry, "peer_list", json!({})).unwrap();
    assert!(
        out.starts_with("6 peers: 1 active, 5 idle.\n"),
        "got: {out}"
    );
    let lines: Vec<&str> = out.lines().collect();
    assert!(
        lines[1].contains("working"),
        "active peers come first: {out}"
    );
    for dir in ["/work/a:", "/work/b:", "/work/c:"] {
        assert!(lines.contains(&dir), "missing heading {dir}: {out}");
    }
    let row = lines
        .iter()
        .find(|line| line.trim_start().starts_with("- oc-b"))
        .unwrap();
    assert!(
        row.starts_with("  - oc-"),
        "grouped rows are indented: {row}"
    );
    assert!(
        !row.contains("/work/b"),
        "grouped rows omit the directory: {row}"
    );
    drop(host);
}

#[test]
fn peer_cwd_reports_each_live_peer_directory() {
    let (_temp, state) = common::isolated_state();
    let (registry, mut host) = plugin_host(Path::new(env!("CARGO_MANIFEST_DIR")));
    let _ = serve_ui_actions(ui_actions(&mut host), SESSION_TITLE);
    exec_tool(&registry, "peer_list", json!({})).unwrap();

    write_owner(
        &state,
        &owner_record(
            "oc-abc123def4567890",
            "opencode-072f28",
            1,
            Some("/work/peer"),
            Some("zai/glm-5"),
        ),
    );
    write_owner(&state, &owner_record("gk-no-dir", "grok-1", 1, None, None));

    let out = exec_tool(&registry, "peer_cwd", json!({})).unwrap();
    let map: serde_json::Value = serde_json::from_str(&out).expect("peer_cwd should return JSON");
    assert_eq!(map["oc-abc123def4567890"], json!("/work/peer"));
    assert_eq!(map["gk-no-dir"], json!(null));
    assert!(map.get("oc-a").is_none(), "the key must be the full id");
    drop(host);
}

#[test]
fn a_peer_without_a_cwd_is_simply_not_same_dir() {
    let (_temp, state) = common::isolated_state();
    let (registry, mut host) = plugin_host(Path::new(env!("CARGO_MANIFEST_DIR")));
    let _ = serve_ui_actions(ui_actions(&mut host), SESSION_TITLE);
    exec_tool(&registry, "peer_list", json!({})).unwrap();

    write_owner(
        &state,
        &owner_record("oc-abc123def4567890", "opencode-072f28", 1, None, None),
    );
    let out = exec_tool(&registry, "peer_list", json!({})).unwrap();
    let other = out
        .lines()
        .find(|line| line.starts_with("- oc-a  "))
        .unwrap_or_else(|| panic!("got: {out}"));
    assert!(
        !other.contains("(other dir)"),
        "an absent cwd must not be guessed, got: {other}"
    );
    drop(host);
}

#[test]
fn an_unparsable_record_is_dropped_rather_than_re_read_forever() {
    let (_temp, state) = common::isolated_state();
    let (registry, mut host) = plugin_host(Path::new(env!("CARGO_MANIFEST_DIR")));
    let _ = serve_ui_actions(ui_actions(&mut host), SESSION_TITLE);
    exec_tool(&registry, "peer_list", json!({})).unwrap();
    let id = owner_ids(&state)
        .into_iter()
        .next()
        .expect("peer should register");

    let inbox = state.join("peers/inboxes").join(&id);
    fs::create_dir_all(&inbox).unwrap();
    fs::write(inbox.join("torn.json"), b"{not json").unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    while inbox.join("torn.json").exists() {
        assert!(
            Instant::now() < deadline,
            "a record no poller can deliver should be dropped, not re-read every pass"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(host);
}

#[test]
fn a_record_that_cannot_be_read_yet_is_left_for_the_next_pass() {
    use std::os::unix::fs::PermissionsExt;

    let (_temp, state) = common::isolated_state();
    let (registry, mut host) = plugin_host(Path::new(env!("CARGO_MANIFEST_DIR")));
    let _ = serve_ui_actions(ui_actions(&mut host), SESSION_TITLE);
    exec_tool(&registry, "peer_list", json!({})).unwrap();
    let id = owner_ids(&state)
        .into_iter()
        .next()
        .expect("peer should register");

    let live = MakiId::generate();
    let mailbox = SessionMailbox::register(live);

    let inbox = state.join("peers/inboxes").join(&id);
    fs::create_dir_all(&inbox).unwrap();
    let path = inbox.join("late.json");
    let body = serde_json::to_vec(&json!({
        "protocol": 1,
        "id": "late-1",
        "from": "mk-remote",
        "from_name": "remote-host",
        "to": id,
        "kind": "observation",
        "body": "arrives whole",
        "session": live.to_string(),
        "created": 0,
        "expires": 4102444800i64,
    }))
    .unwrap();
    fs::write(&path, body).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();

    // Several polls run while the record cannot be read. A read failure may be
    // transient, so the record must still be there.
    std::thread::sleep(Duration::from_millis(1200));
    assert!(
        path.exists(),
        "an unreadable record must not be dropped as undeliverable"
    );

    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    let delivered = wait_for_mailbox(&mailbox);
    assert!(delivered.contains("arrives whole"), "got: {delivered}");
    drop(host);
}

#[test]
fn a_title_with_unicode_punctuation_renders_byte_for_byte() {
    let (_temp, state) = common::isolated_state();
    let (registry, mut host) = plugin_host(Path::new(env!("CARGO_MANIFEST_DIR")));
    let _ = serve_ui_actions(ui_actions(&mut host), SESSION_TITLE);
    exec_tool(&registry, "peer_list", json!({})).unwrap();

    // Controls must go, but an en dash and CJK are punctuation and content
    // respectively, and both must survive untouched.
    let raw = "Maki\u{2013}OpenCode peer communication \u{1F4A8} plugin";
    write_owner(
        &state,
        &owner_record("oc-abc123def4567890", "opencode-072f28", 1, None, None),
    );
    let mut record = owner_record("oc-abc123def4567890", "opencode-072f28", 1, None, None);
    record["title"] = json!(raw);
    fs::write(
        state.join("peers/owners").join("oc-abc123def4567890.json"),
        serde_json::to_vec(&record).unwrap(),
    )
    .unwrap();
    let _ = raw;

    // The record keeps punctuation and content verbatim, byte for byte.
    let stored =
        fs::read_to_string(state.join("peers/owners").join("oc-abc123def4567890.json")).unwrap();
    assert!(stored.contains("Maki\u{2013}OpenCode"), "got: {stored}");
    assert!(stored.contains("\u{1F4A8}"), "got: {stored}");
    assert!(!stored.contains('\n'), "got: {stored}");

    // The list truncates for width and says so with an ellipsis, so the emoji
    // sits past the cap and must not pretend to be shown.
    let out = exec_tool(&registry, "peer_list", json!({})).unwrap();
    let line = out
        .lines()
        .find(|line| line.starts_with("- oc-a  "))
        .unwrap_or_else(|| panic!("got: {out}"));
    assert!(
        line.contains("Maki\u{2013}OpenCode peer commu"),
        "got: {line}"
    );
    assert!(
        line.contains("\u{2026}"),
        "a cut title must say so, got: {line}"
    );
    assert!(!line.contains("\u{1F4A8}"), "got: {line}");
    assert!(!line.contains('\n') && !line.contains('\r'), "got: {line}");
}

#[test]
fn same_dir_only_broadcast_skips_peers_in_other_directories() {
    let (_temp, state) = common::isolated_state();
    let (registry, mut host) = plugin_host(Path::new(env!("CARGO_MANIFEST_DIR")));
    let _ = serve_ui_actions(ui_actions(&mut host), SESSION_TITLE);
    exec_tool(&registry, "peer_list", json!({})).unwrap();

    write_owner(
        &state,
        &owner_record(
            "oc-samerepo11111111",
            "opencode:aaaaaa",
            1,
            Some(&cwd()),
            None,
        ),
    );
    write_owner(
        &state,
        &owner_record(
            "oc-elsewhere2222222",
            "opencode:bbbbbb",
            1,
            Some("/somewhere/else"),
            None,
        ),
    );

    let out = exec_tool(
        &registry,
        "peer_broadcast",
        json!({ "message": "same dir only", "same_dir_only": true }),
    )
    .unwrap();
    assert_eq!(out, "Queued 1 peer messages.", "got: {out}");

    let same = state.join("peers/inboxes").join("oc-samerepo11111111");
    let other = state.join("peers/inboxes").join("oc-elsewhere2222222");
    assert_eq!(
        queued_count(&same),
        1,
        "the same repo peer should be queued"
    );
    assert_eq!(
        queued_count(&other),
        0,
        "the other repo peer should be skipped"
    );
    drop(host);
}

#[test]
fn two_plugin_hosts_exchange_an_observation() {
    let (_temp, state) = common::isolated_state();

    let (first_registry, mut first_host) = plugin_host(Path::new(env!("CARGO_MANIFEST_DIR")));
    let _first_forward = serve_ui_actions(ui_actions(&mut first_host), SESSION_TITLE);
    let first_output = exec_tool(&first_registry, "peer_list", json!({})).unwrap();
    assert!(first_output.contains(" via maki "), "got: {first_output}");
    assert!(first_output.contains("(you)"), "got: {first_output}");
    let first_id = owner_ids(&state)
        .into_iter()
        .next()
        .expect("first peer should register");
    wait_for_model(&state, &first_id);
    let first_output = exec_tool(&first_registry, "peer_list", json!({})).unwrap();
    assert!(
        first_output.contains(MODEL_SPEC),
        "peer list should show the running model, got: {first_output}"
    );

    let (second_registry, mut second_host) = plugin_host(Path::new(env!("CARGO_MANIFEST_DIR")));
    let second_forward = serve_ui_actions(ui_actions(&mut second_host), SESSION_TITLE);
    exec_tool_as(&second_registry, "peer_list", json!({}), 1).unwrap();
    let second_id = owner_ids(&state)
        .into_iter()
        .find(|id| id != &first_id)
        .expect("second peer should register");

    second_host.event_handle().run_command(
        Arc::from(PLUGIN_NAME),
        Arc::from("/peer"),
        "send not/a/peer hello".to_owned(),
        0,
    );
    let UiAction::Flash(message) = second_forward
        .recv_timeout(Duration::from_secs(5))
        .expect("peer command should answer through the UI")
    else {
        panic!("peer command should flash an error");
    };
    assert!(
        message.contains("Could not send peer message"),
        "got: {message}"
    );

    let session_id = MakiId::generate();
    let mailbox = SessionMailbox::register(session_id);
    let receipt = exec_tool(
        &first_registry,
        "peer_send",
        json!({
            "peer_id": second_id,
            "message": "hello from the first peer",
            "session": session_id.to_string(),
        }),
    )
    .unwrap();
    assert!(receipt.contains("Queued peer message"), "got: {receipt}");

    let delivered = wait_for_mailbox(&mailbox);
    assert!(
        delivered.contains("hello from the first peer"),
        "got: {delivered}"
    );
    let inbox = state.join("peers/inboxes").join(second_id);
    assert!(owner_ids(&state).contains(&first_id));
    assert!(
        fs::read_dir(inbox).unwrap().next().is_none(),
        "delivered message should be removed"
    );

    drop(first_host);
    drop(second_host);
}

#[test]
fn queued_messages_name_the_sending_host() {
    let (_temp, state) = common::isolated_state();

    let (first_registry, mut first_host) = plugin_host(Path::new(env!("CARGO_MANIFEST_DIR")));
    let _ = serve_ui_actions(ui_actions(&mut first_host), SESSION_TITLE);
    let first_id = {
        exec_tool(&first_registry, "peer_list", json!({})).unwrap();
        owner_ids(&state)
            .into_iter()
            .next()
            .expect("first peer should register")
    };

    let (second_registry, mut second_host) = plugin_host(Path::new(env!("CARGO_MANIFEST_DIR")));
    let _ = serve_ui_actions(ui_actions(&mut second_host), SESSION_TITLE);
    exec_tool_as(&second_registry, "peer_list", json!({}), 1).unwrap();
    let second_id = owner_ids(&state)
        .into_iter()
        .find(|id| id != &first_id)
        .expect("second peer should register");

    let session_id = MakiId::generate();
    let _mailbox = SessionMailbox::register(session_id);
    exec_tool(
        &first_registry,
        "peer_send",
        json!({
            "peer_id": second_id,
            "message": "tagged",
            "session": session_id.to_string(),
        }),
    )
    .unwrap();

    let queued_dir = state.join("peers/inboxes").join(second_id);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let queued = fs::read_dir(&queued_dir)
            .map(|mut entries| entries.next().map(|entry| entry.unwrap().path()))
            .unwrap_or(None);
        if let Some(path) = queued
            && let Ok(text) = fs::read_to_string(&path)
            && let Ok(record) = serde_json::from_str::<serde_json::Value>(&text)
        {
            assert_eq!(
                record["origin"]["host"], "maki",
                "queued message should name its host, got: {record}"
            );
            break;
        }
        assert!(Instant::now() < deadline, "no queued message appeared");
        std::thread::sleep(Duration::from_millis(20));
    }

    drop(first_host);
    drop(second_host);
}

#[test]
fn a_foreign_host_session_id_is_ignored_and_the_local_session_is_used() {
    let (_temp, state) = common::isolated_state();

    let (registry, mut host) = plugin_host(Path::new(env!("CARGO_MANIFEST_DIR")));
    let _ = serve_ui_actions(ui_actions(&mut host), SESSION_TITLE);
    exec_tool(&registry, "peer_list", json!({})).unwrap();
    let id = owner_ids(&state)
        .into_iter()
        .next()
        .expect("peer should register");

    // The inbox belongs to the session the record names, so unaddressed mail
    // is for that session even while another session of the host is active.
    let own_session: MakiId = id
        .strip_prefix("mk-")
        .expect("record id carries the session id")
        .parse()
        .unwrap();
    let mailbox = SessionMailbox::register(own_session);
    let live = MakiId::generate();
    fire_autocmd(
        &host.event_handle(),
        "SessionStatusChanged",
        json!({ "session_id": live.to_string(), "status": "idle" }),
    );

    write_inbound(
        &state,
        &id,
        inbound(
            &id,
            "from-opencode",
            Some("ses_not_a_maki_id"),
            Some("opencode"),
        ),
    );

    let delivered = wait_for_mailbox(&mailbox);
    assert!(
        delivered.contains("from-opencode"),
        "a foreign session id must not divert the message, got: {delivered}"
    );

    drop(host);
}

#[test]
fn a_message_for_a_dead_session_is_dropped_instead_of_retried() {
    let (_temp, state) = common::isolated_state();

    let (registry, mut host) = plugin_host(Path::new(env!("CARGO_MANIFEST_DIR")));
    let _ = serve_ui_actions(ui_actions(&mut host), SESSION_TITLE);
    exec_tool(&registry, "peer_list", json!({})).unwrap();
    let id = owner_ids(&state)
        .into_iter()
        .next()
        .expect("peer should register");

    let live = MakiId::generate();
    let mailbox = SessionMailbox::register(live);
    fire_autocmd(
        &host.event_handle(),
        "SessionStatusChanged",
        json!({ "session_id": live.to_string(), "status": "idle" }),
    );

    let dead = MakiId::generate();
    let path = write_inbound(
        &state,
        &id,
        inbound(&id, "for-a-dead-tab", Some(&dead.to_string()), Some("maki")),
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    while path.exists() {
        assert!(
            Instant::now() < deadline,
            "a message for a dead session should be dropped, not retried until it expires"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        mailbox.drain().is_empty(),
        "a dead-session message must not land in the focused session"
    );

    drop(host);
}

#[test]
fn peer_list_reports_the_focused_session_status() {
    let (_temp, _state) = common::isolated_state();

    let (registry, mut host) = plugin_host(Path::new(env!("CARGO_MANIFEST_DIR")));
    let _ = serve_ui_actions(ui_actions(&mut host), SESSION_TITLE);
    exec_tool(&registry, "peer_list", json!({})).unwrap();

    let live = MakiId::generate();
    let _mailbox = SessionMailbox::register(live);
    fire_autocmd(
        &host.event_handle(),
        "SessionStatusChanged",
        json!({ "session_id": live.to_string(), "status": "needs_input" }),
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let output = exec_tool(&registry, "peer_list", json!({})).unwrap();
        if output.contains("needs_input") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "a status change should reach the presence record, last saw: {output}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    drop(host);
}

/// Wait for the plugin's own record to publish `expected` as its title.
fn wait_for_title(state: &Path, id: &str, expected: &str) -> serde_json::Value {
    let path = state.join("peers/owners").join(format!("{id}.json"));
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(text) = fs::read_to_string(&path)
            && let Ok(record) = serde_json::from_str::<serde_json::Value>(&text)
            && record["title"] == expected
        {
            return record;
        }
        assert!(Instant::now() < deadline, "record never gained the title");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A title is text another agent wrote, so it is treated as data: control
/// characters go, whitespace collapses, and the edges are trimmed. This was
/// unreachable from a test until the harness answered session.read, because the
/// only other source is a UI roundtrip no headless host can make.
#[test]
fn a_session_title_is_published_sanitised() {
    let (_temp, state) = common::isolated_state();
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let (registry, mut host) = plugin_host(root);

    let raw = "  review\u{1}\u{2} the\u{3}   PR\t\ttoday\u{7}  ";
    let _forward = serve_ui_actions(ui_actions(&mut host), raw);
    exec_tool(&registry, "peer_list", json!({})).unwrap();
    let id = owner_ids(&state)
        .into_iter()
        .next()
        .expect("peer should register");

    let record = wait_for_title(&state, &id, "review the PR today");
    assert_eq!(record["title"], "review the PR today");
}

/// The cap is 64 runes, not 64 bytes, and it must not split a code point. The
/// field check that a peer title with a multibyte ellipsis survives is only
/// meaningful if the cut lands on a boundary, which is what this pins.
#[test]
fn a_long_session_title_is_capped_on_a_rune_boundary() {
    let (_temp, state) = common::isolated_state();
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let (registry, mut host) = plugin_host(root);

    // 70 em dashes, three bytes each, so a byte-wise cap would land inside one
    // and a rune-wise one cannot.
    let raw = "\u{2014}".repeat(70);
    assert_eq!(raw.len(), 210, "fixture should be three bytes per rune");
    let _forward = serve_ui_actions(ui_actions(&mut host), &raw);
    exec_tool(&registry, "peer_list", json!({})).unwrap();
    let id = owner_ids(&state)
        .into_iter()
        .next()
        .expect("peer should register");

    let expected = "\u{2014}".repeat(64);
    let record = wait_for_title(&state, &id, &expected);
    let published = record["title"].as_str().expect("title should be a string");
    assert_eq!(published.chars().count(), 64, "cap should be 64 runes");
    // 64 whole three-byte runes. A cut inside one would leave 193 bytes.
    assert_eq!(published.len(), 192, "cap should land on a rune boundary");
    assert_eq!(published, expected);
}

/// A title that is only whitespace and control characters has nothing left
/// after sanitising, so the key is absent rather than empty. An empty string
/// would render as a blank column in the list.
#[test]
fn a_title_of_only_whitespace_is_not_published() {
    let (_temp, state) = common::isolated_state();
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let (registry, mut host) = plugin_host(root);

    let _forward = serve_ui_actions(ui_actions(&mut host), " \u{1}\t\u{2} ");
    exec_tool(&registry, "peer_list", json!({})).unwrap();
    let id = owner_ids(&state)
        .into_iter()
        .next()
        .expect("peer should register");

    // The pre-seeded cwd is published at registration, so waiting on it proves
    // nothing about the sanitiser. Wait for the session's own cwd instead: it
    // arrives in the same snapshot as the title, so once it lands the title
    // has been through the sanitiser too.
    let path = state.join("peers/owners").join(format!("{id}.json"));
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let text = fs::read_to_string(&path).expect("record should exist");
        let record: serde_json::Value = serde_json::from_str(&text).unwrap();
        if record["cwd"] == SESSION_CWD {
            assert!(
                record.get("title").is_none(),
                "a title of only whitespace should not be published: {record}"
            );
            return;
        }
        assert!(
            Instant::now() < deadline,
            "record never gained the session cwd, so the refresh never ran"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The liveness property the whole session was about: a UI that is attached
/// but not answering must not stop delivery. `ui_roundtrip` has no deadline on
/// purpose, so a read issued on the poll body parks that thread for as long as
/// the loop stays busy, and the inbox stops draining with no error and
/// therefore no log line.
///
/// This asserts delivery rather than that the record advances, because the
/// `SessionStatusChanged` handler flushes on its own and would keep the record
/// moving with the poll dead. A first version of this test watched `last_seen`
/// and passed against exactly the shape it was meant to reject.
/// A peer message has to be visible without opening the session, since the
/// session it lands in may be a tab the user is not looking at. The step is
/// the only signal, so the sender's short name has to be on it and the
/// message has to come with it.
#[test]
fn an_arriving_message_shows_a_step() {
    let (_temp, state) = common::isolated_state();
    let (registry, mut host) = plugin_host(Path::new(env!("CARGO_MANIFEST_DIR")));
    let forward = serve_ui_actions(ui_actions(&mut host), SESSION_TITLE);
    exec_tool(&registry, "peer_list", json!({})).unwrap();
    let id = owner_ids(&state)
        .into_iter()
        .next()
        .expect("peer should register");

    let live = MakiId::generate();
    let _mailbox = SessionMailbox::register(live);
    fire_autocmd(
        &host.event_handle(),
        "SessionStatusChanged",
        json!({ "session_id": live.to_string(), "status": "idle" }),
    );

    write_inbound(
        &state,
        &id,
        inbound(
            &id,
            "a note from the other side",
            Some(&live.to_string()),
            Some("maki"),
        ),
    );

    let detail = wait_for_step(&forward);
    assert!(
        detail.contains("a note from the other side"),
        "got: {detail}"
    );
    drop(host);
}

/// The label is what the host paints as the item kind, so the sender's short
/// name goes there rather than into the text.
#[test]
fn a_step_is_labelled_with_the_sender() {
    let (_temp, state) = common::isolated_state();
    let (registry, mut host) = plugin_host(Path::new(env!("CARGO_MANIFEST_DIR")));
    let forward = serve_ui_actions(ui_actions(&mut host), SESSION_TITLE);
    exec_tool(&registry, "peer_list", json!({})).unwrap();
    let id = owner_ids(&state)
        .into_iter()
        .next()
        .expect("peer should register");

    let live = MakiId::generate();
    let _mailbox = SessionMailbox::register(live);
    fire_autocmd(
        &host.event_handle(),
        "SessionStatusChanged",
        json!({ "session_id": live.to_string(), "status": "idle" }),
    );

    write_inbound(
        &state,
        &id,
        inbound(
            &id,
            "a note from the other side",
            Some(&live.to_string()),
            Some("maki"),
        ),
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let action = forward
            .recv_timeout(Duration::from_secs(5))
            .expect("an arriving message should show a step");
        let UiAction::ChatItem { item, .. } = action else {
            assert!(
                Instant::now() < deadline,
                "no step arrived for the delivered message"
            );
            continue;
        };
        if item.status == ChatItemStatus::Running {
            continue;
        }
        assert_eq!(&*item.label, "remote-host", "the step names the sender");
        break;
    }

    drop(host);
}

/// The two halves are meant to sanitise a topic the same way, and the fixture
/// is the shared statement of that. The opencode half reads it too, so a rule
/// that drifts on one side fails on both instead of passing on the side that
/// moved.
#[test]
fn the_topic_sanitising_matches_the_shared_fixture() {
    let (_temp, state) = common::isolated_state();
    let (registry, mut host) = plugin_host(Path::new(env!("CARGO_MANIFEST_DIR")));
    let _ = serve_ui_actions(ui_actions(&mut host), SESSION_TITLE);
    exec_tool(&registry, "peer_list", json!({})).unwrap();

    let fixture: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("parity/sanitising.json"))
            .unwrap(),
    )
    .unwrap();
    let cases = fixture["cases"].as_array().expect("the fixture has cases");

    let target = "oc-fixture0000000000";
    write_owner(
        &state,
        &owner_record(target, "opencode-fixture", 1, None, None),
    );
    for case in cases {
        let name = case["name"].as_str().expect("a case has a name");
        exec_tool(
            &registry,
            "peer_send",
            json!({
                "peer_id": "oc-fixture",
                "message": name,
                "topic": case["input"],
            }),
        )
        .unwrap();
    }

    let inbox = state.join("peers/inboxes").join(target);
    let mut queued: Vec<(String, Option<String>)> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while queued.len() < cases.len() {
        for entry in fs::read_dir(&inbox).expect("the inbox should exist") {
            let path = entry.unwrap().path();
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            let Ok(record) = serde_json::from_str::<serde_json::Value>(&text) else {
                continue;
            };
            let body = record["body"].as_str().unwrap_or_default().to_owned();
            if queued.iter().any(|(seen, _)| *seen == body) {
                continue;
            }
            let topic = record
                .get("topic")
                .and_then(|value| value.as_str())
                .map(|value| value.to_owned());
            queued.push((body, topic));
        }
        assert!(Instant::now() < deadline, "not every case was queued");
        std::thread::sleep(Duration::from_millis(20));
    }

    for case in cases {
        let name = case["name"].as_str().expect("a case has a name");
        let expected = case["expected"].as_str().map(|value| value.to_owned());
        let actual = queued
            .iter()
            .find(|(body, _)| body == name)
            .map(|(_, topic)| topic.clone())
            .unwrap_or_else(|| panic!("the case {name} was not queued"));
        assert_eq!(actual, expected, "the case {name} sanitised differently");
    }
    drop(host);
}

/// A title in a record written by another host is free text, so it is
/// sanitised on the way in, the way the opencode half does when it reads a
/// record. A title with a newline in it would otherwise put a second row in
/// the list, which is a line of somebody else's choosing.
#[test]
fn a_foreign_title_is_sanitised_on_the_way_in() {
    let (_temp, state) = common::isolated_state();
    let (registry, mut host) = plugin_host(Path::new(env!("CARGO_MANIFEST_DIR")));
    let _ = serve_ui_actions(ui_actions(&mut host), SESSION_TITLE);
    exec_tool(&registry, "peer_list", json!({})).unwrap();

    let mut record = owner_record("oc-abc123def4567890", "opencode-072f28", 1, None, None);
    record["title"] = json!("  first\nsecond  ");
    fs::write(
        state.join("peers/owners").join("oc-abc123def4567890.json"),
        serde_json::to_vec(&record).unwrap(),
    )
    .unwrap();

    let out = exec_tool(&registry, "peer_list", json!({})).unwrap();
    let line = out
        .lines()
        .find(|line| line.starts_with("- oc-a  "))
        .unwrap_or_else(|| panic!("got: {out}"));
    assert!(line.contains("first second"), "got: {line}");
    assert!(!out.contains("\n- oc-a  \nsecond"), "got: {out}");
    drop(host);
}

/// A status is one of three words, so a record that says anything else is
/// read as idle rather than printed as it came.
#[test]
fn an_unknown_status_from_a_foreign_record_is_read_as_idle() {
    let (_temp, state) = common::isolated_state();
    let (registry, mut host) = plugin_host(Path::new(env!("CARGO_MANIFEST_DIR")));
    let _ = serve_ui_actions(ui_actions(&mut host), SESSION_TITLE);
    exec_tool(&registry, "peer_list", json!({})).unwrap();

    let mut record = owner_record("oc-abc123def4567890", "opencode-072f28", 1, None, None);
    record["status"] = json!("idle\n- oc-fake  idle  model  title  via maki");
    fs::write(
        state.join("peers/owners").join("oc-abc123def4567890.json"),
        serde_json::to_vec(&record).unwrap(),
    )
    .unwrap();

    let out = exec_tool(&registry, "peer_list", json!({})).unwrap();
    let line = out
        .lines()
        .find(|line| line.starts_with("- oc-a  "))
        .unwrap_or_else(|| panic!("got: {out}"));
    assert!(line.contains("idle"), "got: {line}");
    assert!(!out.contains("oc-fake"), "got: {out}");
    drop(host);
}

/// The count a broadcast reports is the count of messages that were really
/// queued. A message that was rejected is not queued, so counting it would
/// tell the sender a message is on its way when it is not. The opencode half
/// counts the same way.
#[test]
fn a_broadcast_counts_only_the_messages_it_queued() {
    let (_temp, state) = common::isolated_state();
    let (registry, mut host) = plugin_host(Path::new(env!("CARGO_MANIFEST_DIR")));
    let _ = serve_ui_actions(ui_actions(&mut host), SESSION_TITLE);
    exec_tool(&registry, "peer_list", json!({})).unwrap();

    write_owner(
        &state,
        &owner_record("oc-abc123def4567890", "opencode-072f28", 1, None, None),
    );
    // A body past the cap is rejected by every peer, so nothing is queued.
    let out = exec_tool(
        &registry,
        "peer_broadcast",
        json!({ "message": "x".repeat(300_000) }),
    )
    .unwrap();
    assert_eq!(out, "Queued 0 peer messages.", "got: {out}");
    drop(host);
}

/// A session id only means something on the host that minted it, so it is
/// written only for a peer on this host. The opencode half writes it the same
/// way, and the record is the same on both sides.
#[test]
fn a_session_is_written_only_for_a_peer_on_this_host() {
    let (_temp, state) = common::isolated_state();
    let (registry, mut host) = plugin_host(Path::new(env!("CARGO_MANIFEST_DIR")));
    let _ = serve_ui_actions(ui_actions(&mut host), SESSION_TITLE);
    exec_tool(&registry, "peer_list", json!({})).unwrap();

    // A maki peer: its record carries no origin, so it is on this host.
    write_owner(
        &state,
        &owner_record("oc-maki000000000000", "maki-CgE15Mnu", 1, None, None),
    );
    // An opencode peer: its record names its host, so it is not.
    let mut foreign = owner_record("oc-opencode00000000", "opencode-072f28", 1, None, None);
    foreign["origin"] = json!({ "host": "opencode" });
    fs::write(
        state.join("peers/owners").join("oc-opencode00000000.json"),
        serde_json::to_vec(&foreign).unwrap(),
    )
    .unwrap();

    let session = MakiId::generate();
    for peer in ["oc-maki", "oc-opencode"] {
        exec_tool(
            &registry,
            "peer_send",
            json!({
                "peer_id": peer,
                "message": format!("to {peer}"),
                "session": session.to_string(),
            }),
        )
        .unwrap();
    }

    let mut seen: Vec<(String, bool)> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while seen.len() < 2 {
        for id in ["oc-maki000000000000", "oc-opencode00000000"] {
            let path = state.join("peers/inboxes").join(id);
            let Ok(entries) = fs::read_dir(&path) else {
                continue;
            };
            for entry in entries.flatten() {
                let Ok(text) = fs::read_to_string(entry.path()) else {
                    continue;
                };
                let Ok(record) = serde_json::from_str::<serde_json::Value>(&text) else {
                    continue;
                };
                if seen.iter().any(|(seen, _)| *seen == id) {
                    continue;
                }
                seen.push((id.to_owned(), record.get("session").is_some()));
            }
        }
        assert!(Instant::now() < deadline, "not every message was queued");
        std::thread::sleep(Duration::from_millis(20));
    }

    for (id, has_session) in seen {
        if id == "oc-maki000000000000" {
            assert!(has_session, "a peer on this host can act on the session");
        } else {
            assert!(
                !has_session,
                "a session means nothing on another host, so it is not written"
            );
        }
    }
    drop(host);
}

/// The kind is one of two words, and a kind nobody knows is refused before
/// anything is queued. Both halves refuse it with the same words.
#[test]
fn an_unknown_kind_is_refused() {
    let (_temp, _state) = common::isolated_state();
    let (registry, mut host) = plugin_host(Path::new(env!("CARGO_MANIFEST_DIR")));
    let _ = serve_ui_actions(ui_actions(&mut host), SESSION_TITLE);
    exec_tool(&registry, "peer_list", json!({})).unwrap();

    let err = exec_tool(
        &registry,
        "peer_send",
        json!({ "peer_id": "nosuch", "message": "hello", "kind": "note" }),
    )
    .unwrap_err();
    assert!(
        err.contains("kind must be observation or status"),
        "got: {err}"
    );
    drop(host);
}

/// A topic is the subject of a message: it says what the message is about
/// before the body, so a recipient can tell a box wide notice from a question
/// without reading the body. It has to reach both readers, the step and the
/// session.
#[test]
fn a_topic_leads_the_message() {
    let (_temp, state) = common::isolated_state();
    let (registry, mut host) = plugin_host(Path::new(env!("CARGO_MANIFEST_DIR")));
    let forward = serve_ui_actions(ui_actions(&mut host), SESSION_TITLE);
    exec_tool(&registry, "peer_list", json!({})).unwrap();
    let id = owner_ids(&state)
        .into_iter()
        .next()
        .expect("peer should register");

    let live = MakiId::generate();
    let mailbox = SessionMailbox::register(live);
    fire_autocmd(
        &host.event_handle(),
        "SessionStatusChanged",
        json!({ "session_id": live.to_string(), "status": "idle" }),
    );

    write_inbound(
        &state,
        &id,
        inbound_with_topic(
            &id,
            "node 3 is taken until 22:55",
            "box state",
            Some(&live.to_string()),
            Some("maki"),
        ),
    );

    let detail = wait_for_step(&forward);
    assert!(
        detail.starts_with("box state: node 3 is taken"),
        "the topic leads the step, got: {detail}"
    );

    let delivered = wait_for_mailbox(&mailbox);
    assert!(
        delivered.contains("box state: node 3 is taken"),
        "the topic leads the delivered text, got: {delivered}"
    );
    drop(host);
}

/// The topic is free text from another agent, so it is sanitised on the way
/// in: control characters go, whitespace collapses to one space, and the cap
/// lands on a rune boundary so a code point is never split.
#[test]
fn a_topic_is_sanitised_on_the_way_in() {
    let (_temp, state) = common::isolated_state();
    let (registry, mut host) = plugin_host(Path::new(env!("CARGO_MANIFEST_DIR")));
    let _ = serve_ui_actions(ui_actions(&mut host), SESSION_TITLE);
    exec_tool(&registry, "peer_list", json!({})).unwrap();

    write_owner(
        &state,
        &owner_record("oc-abc123def4567890", "opencode-072f28", 1, None, None),
    );
    exec_tool(
        &registry,
        "peer_send",
        json!({
            "peer_id": "oc-abc123",
            "message": "body",
            "topic": "  box\tstate\nnow  ",
        }),
    )
    .unwrap();

    let queued_dir = state.join("peers/inboxes").join("oc-abc123def4567890");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let queued = fs::read_dir(&queued_dir)
            .map(|mut entries| entries.next().map(|entry| entry.unwrap().path()))
            .unwrap_or(None);
        if let Some(path) = queued
            && let Ok(text) = fs::read_to_string(&path)
            && let Ok(record) = serde_json::from_str::<serde_json::Value>(&text)
        {
            assert_eq!(record["topic"], "box state now", "got: {record}");
            break;
        }
        assert!(Instant::now() < deadline, "no queued message appeared");
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(host);
}

/// A message without a topic reads the way it always did, so a topic is
/// optional and not a new requirement.
#[test]
fn a_message_without_a_topic_is_unchanged() {
    let (_temp, state) = common::isolated_state();
    let (registry, mut host) = plugin_host(Path::new(env!("CARGO_MANIFEST_DIR")));
    let forward = serve_ui_actions(ui_actions(&mut host), SESSION_TITLE);
    exec_tool(&registry, "peer_list", json!({})).unwrap();
    let id = owner_ids(&state)
        .into_iter()
        .next()
        .expect("peer should register");

    let live = MakiId::generate();
    let _mailbox = SessionMailbox::register(live);
    fire_autocmd(
        &host.event_handle(),
        "SessionStatusChanged",
        json!({ "session_id": live.to_string(), "status": "idle" }),
    );

    write_inbound(
        &state,
        &id,
        inbound(&id, "plain body", Some(&live.to_string()), Some("maki")),
    );

    let detail = wait_for_step(&forward);
    assert_eq!(detail, "plain body", "got: {detail}");
    drop(host);
}

/// A step cannot name a session, so it lands in the transcript the user is
/// looking at. When the message went to a different session, the step has to
/// say so, or the reader looks for the message in the wrong transcript.
#[test]
fn a_step_for_another_session_says_so() {
    let (_temp, state) = common::isolated_state();
    let (registry, mut host) = plugin_host(Path::new(env!("CARGO_MANIFEST_DIR")));
    let forward = serve_ui_actions(ui_actions(&mut host), SESSION_TITLE);
    exec_tool(&registry, "peer_list", json!({})).unwrap();
    let id = owner_ids(&state)
        .into_iter()
        .next()
        .expect("peer should register");

    // The refresh is what tells the plugin which session is focused, and it
    // also publishes the session's own directory, so that directory landing is
    // what proves the refresh ran.
    wait_for_cwd(&state, &id, SESSION_CWD);

    let live = MakiId::generate();
    let _mailbox = SessionMailbox::register(live);
    fire_autocmd(
        &host.event_handle(),
        "SessionStatusChanged",
        json!({ "session_id": live.to_string(), "status": "idle" }),
    );

    write_inbound(
        &state,
        &id,
        inbound(
            &id,
            "for another tab",
            Some(&live.to_string()),
            Some("maki"),
        ),
    );

    let detail = wait_for_step(&forward);
    assert!(
        detail.ends_with("(another session)"),
        "a step for another session must say so, got: {detail}"
    );
    drop(host);
}

/// A host on another item contract refuses the step after the message was
/// delivered, so the notice stands in for it instead of leaving the reader
/// with nothing.
#[test]
fn a_refused_step_falls_back_to_a_notice() {
    let (temp, state) = common::isolated_state();
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let package = temp.path().join("package");
    fs::create_dir_all(package.join("plugin")).unwrap();
    for file in ["plugin.toml", "plugin/maki_peer.lua"] {
        fs::copy(manifest_dir.join(file), package.join(file)).unwrap();
    }
    // The contract before its review wanted `session_id`.
    fs::write(
        package.join("plugin/zz_chat_item.lua"),
        r#"maki.ui.chat_item = function()
  error("chat_item: 'session_id' is required")
end
"#,
    )
    .unwrap();
    let (registry, mut host) = plugin_host(&package);
    let forward = serve_ui_actions(ui_actions(&mut host), SESSION_TITLE);
    exec_tool(&registry, "peer_list", json!({})).unwrap();
    let id = owner_ids(&state)
        .into_iter()
        .next()
        .expect("peer should register");

    let live = MakiId::generate();
    let _mailbox = SessionMailbox::register(live);
    fire_autocmd(
        &host.event_handle(),
        "SessionStatusChanged",
        json!({ "session_id": live.to_string(), "status": "idle" }),
    );
    write_inbound(
        &state,
        &id,
        inbound(
            &id,
            "a note from the other side",
            Some(&live.to_string()),
            Some("maki"),
        ),
    );

    loop {
        let action = forward
            .recv_timeout(Duration::from_secs(5))
            .expect("a refused step should fall back to a notice");
        let UiAction::Flash(message) = action else {
            continue;
        };
        assert!(
            message.contains("a note from the other side"),
            "the notice should carry the message, got: {message}"
        );
        break;
    }
    drop(host);
}

#[test]
fn a_busy_ui_does_not_stop_delivery() {
    let (_temp, state) = common::isolated_state();
    let (registry, mut host) = plugin_host(Path::new(env!("CARGO_MANIFEST_DIR")));
    let _ = serve_ui_actions_ignoring_reads(ui_actions(&mut host), SESSION_TITLE);
    exec_tool(&registry, "peer_list", json!({})).unwrap();
    let id = owner_ids(&state)
        .into_iter()
        .next()
        .expect("peer should register");

    let live = MakiId::generate();
    let mailbox = SessionMailbox::register(live);
    fire_autocmd(
        &host.event_handle(),
        "SessionStatusChanged",
        json!({ "session_id": live.to_string(), "status": "idle" }),
    );

    // Past the tick where a read on the poll body would park the thread for
    // good, so a delivery that still lands proves the poll is running.
    std::thread::sleep(Duration::from_secs(3));
    write_inbound(
        &state,
        &id,
        inbound(&id, "still here", Some(&live.to_string()), Some("maki")),
    );

    let delivered = wait_for_mailbox(&mailbox);
    assert!(
        delivered.contains("still here"),
        "a busy UI must not stop delivery, got: {delivered}"
    );

    drop(host);
}

#[test]
fn a_received_wake_flag_wakes_the_session() {
    let (_temp, state) = common::isolated_state();
    let (registry, mut host) = plugin_host(Path::new(env!("CARGO_MANIFEST_DIR")));
    let _ = serve_ui_actions(ui_actions(&mut host), SESSION_TITLE);
    exec_tool(&registry, "peer_list", json!({})).unwrap();
    let id = owner_ids(&state)
        .into_iter()
        .next()
        .expect("peer should register");

    let live = MakiId::generate();
    let mailbox = SessionMailbox::register(live);
    fire_autocmd(
        &host.event_handle(),
        "SessionStatusChanged",
        json!({ "session_id": live.to_string(), "status": "idle" }),
    );

    let mut message = inbound(&id, "wake up", Some(&live.to_string()), Some("maki"));
    message["wake"] = json!(true);
    write_inbound(&state, &id, message);

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let woken = mailbox.claim_wake();
        if let Some(first) = woken.first() {
            let text = first
                .user_text()
                .expect("peer message should be an observation");
            assert!(text.contains("wake up"), "got: {text}");
            break;
        }
        assert!(
            Instant::now() < deadline,
            "a wake message should set the mailbox wake flag"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(host);
}

#[test]
fn a_wake_message_wakes_under_the_manifests_own_grants() {
    let (_temp, state) = common::isolated_state();
    let registry = Arc::new(ToolRegistry::new());
    let mut host = PluginHost::new(Arc::clone(&registry)).unwrap();
    host.load_package(
        PLUGIN_NAME,
        Path::new(env!("CARGO_MANIFEST_DIR")),
        manifest_permissions(),
        Default::default(),
    )
    .unwrap();
    let _ = serve_ui_actions(ui_actions(&mut host), SESSION_TITLE);
    exec_tool(&registry, "peer_list", json!({})).unwrap();
    let id = owner_ids(&state)
        .into_iter()
        .next()
        .expect("peer should register");

    let live = MakiId::generate();
    let mailbox = SessionMailbox::register(live);
    fire_autocmd(
        &host.event_handle(),
        "SessionStatusChanged",
        json!({ "session_id": live.to_string(), "status": "idle" }),
    );

    let mut message = inbound(&id, "wake up", Some(&live.to_string()), Some("maki"));
    message["wake"] = json!(true);
    write_inbound(&state, &id, message);

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let woken = mailbox.claim_wake();
        if let Some(first) = woken.first() {
            let text = first
                .user_text()
                .expect("peer message should be an observation");
            assert!(text.contains("wake up"), "got: {text}");
            break;
        }
        assert!(
            Instant::now() < deadline,
            "a wake message must wake under the permissions plugin.toml grants"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(host);
}

#[test]
fn a_received_message_without_wake_does_not_wake() {
    let (_temp, state) = common::isolated_state();
    let (registry, mut host) = plugin_host(Path::new(env!("CARGO_MANIFEST_DIR")));
    let _ = serve_ui_actions(ui_actions(&mut host), SESSION_TITLE);
    exec_tool(&registry, "peer_list", json!({})).unwrap();
    let id = owner_ids(&state)
        .into_iter()
        .next()
        .expect("peer should register");

    let live = MakiId::generate();
    let mailbox = SessionMailbox::register(live);
    fire_autocmd(
        &host.event_handle(),
        "SessionStatusChanged",
        json!({ "session_id": live.to_string(), "status": "idle" }),
    );

    let path = write_inbound(
        &state,
        &id,
        inbound(&id, "just queue", Some(&live.to_string()), Some("maki")),
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    while path.exists() {
        assert!(Instant::now() < deadline, "message was never delivered");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        mailbox.claim_wake().is_empty(),
        "a message without wake must not set the wake flag"
    );
    drop(host);
}

/// More than the receiver's threshold of unread peer messages wakes the
/// session, even though no single message set wake. The threshold is the file
/// `/peer wake 2` stores.
#[test]
fn a_burst_past_the_wake_threshold_wakes_the_session() {
    let (_temp, state) = common::isolated_state();
    let (registry, mut host) = plugin_host(Path::new(env!("CARGO_MANIFEST_DIR")));
    let _ = serve_ui_actions(ui_actions(&mut host), SESSION_TITLE);
    exec_tool(&registry, "peer_list", json!({})).unwrap();
    let id = owner_ids(&state)
        .into_iter()
        .next()
        .expect("peer should register");

    // The receiver's threshold, set the way the agent does it: with the tool.
    exec_tool(&registry, "peer_set_wake_after", json!({ "count": 2 })).unwrap();

    let live = MakiId::generate();
    let mailbox = SessionMailbox::register(live);
    fire_autocmd(
        &host.event_handle(),
        "SessionStatusChanged",
        json!({ "session_id": live.to_string(), "status": "idle" }),
    );

    let mut paths = Vec::new();
    for i in 1..=3 {
        paths.push(write_inbound(
            &state,
            &id,
            inbound(
                &id,
                &format!("note {i}"),
                Some(&live.to_string()),
                Some("maki"),
            ),
        ));
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while paths.iter().any(|path| path.exists()) {
        assert!(Instant::now() < deadline, "messages were never delivered");
        std::thread::sleep(Duration::from_millis(20));
    }

    let woken = mailbox.claim_wake();
    assert_eq!(
        woken.len(),
        3,
        "the third unread message is more than the threshold of 2, so it wakes and carries all three"
    );
    drop(host);
}

#[test]
fn the_peer_wake_command_stores_the_threshold() {
    let (_temp, state) = common::isolated_state();
    let (_registry, mut host) = plugin_host(Path::new(env!("CARGO_MANIFEST_DIR")));
    let forward = serve_ui_actions(ui_actions(&mut host), SESSION_TITLE);

    host.event_handle().run_command(
        Arc::from(PLUGIN_NAME),
        Arc::from("/peer"),
        "wake 3".to_owned(),
        0,
    );
    let UiAction::Flash(message) = forward
        .recv_timeout(Duration::from_secs(5))
        .expect("the wake subcommand should answer through the UI")
    else {
        panic!("the wake subcommand should flash");
    };
    assert!(message.contains("more than 3"), "got: {message}");
    let stored = fs::read_to_string(state.join("peers/wake_threshold.json")).unwrap();
    assert!(
        stored.contains("3"),
        "the threshold should persist: {stored}"
    );
    drop(host);
}

/// The model can read and move the wake threshold itself, without the user
/// typing /peer wake: omit count to read, 0 to turn off.
#[test]
fn the_agent_can_set_and_read_the_wake_threshold_with_a_tool() {
    let (_temp, state) = common::isolated_state();
    let (registry, mut host) = plugin_host(Path::new(env!("CARGO_MANIFEST_DIR")));
    let _ = serve_ui_actions(ui_actions(&mut host), SESSION_TITLE);

    let read = exec_tool(&registry, "peer_set_wake_after", json!({})).unwrap();
    assert!(read.contains("off"), "starts off: {read}");

    let set = exec_tool(&registry, "peer_set_wake_after", json!({ "count": 4 })).unwrap();
    assert!(set.contains("more than 4"), "{set}");
    let stored = fs::read_to_string(state.join("peers/wake_threshold.json")).unwrap();
    assert!(
        stored.contains("4"),
        "the threshold should persist: {stored}"
    );

    let read = exec_tool(&registry, "peer_set_wake_after", json!({})).unwrap();
    assert!(read.contains("more than 4"), "reads back: {read}");

    let cleared = exec_tool(&registry, "peer_set_wake_after", json!({ "count": 0 })).unwrap();
    assert!(cleared.contains("off"), "{cleared}");
    assert!(exec_tool(&registry, "peer_set_wake_after", json!({ "count": -1 })).is_err());
    drop(host);
}

#[test]
fn peer_send_with_wake_writes_the_flag() {
    let (_temp, state) = common::isolated_state();
    let (registry, mut host) = plugin_host(Path::new(env!("CARGO_MANIFEST_DIR")));
    let _ = serve_ui_actions(ui_actions(&mut host), SESSION_TITLE);
    exec_tool(&registry, "peer_list", json!({})).unwrap();

    write_owner(
        &state,
        &owner_record("oc-abc123def4567890", "opencode-072f28", 1, None, None),
    );
    exec_tool(
        &registry,
        "peer_send",
        json!({ "peer_id": "oc-abc123def4567890", "message": "wake please", "wake": true }),
    )
    .unwrap();
    exec_tool(
        &registry,
        "peer_send",
        json!({ "peer_id": "oc-abc123def4567890", "message": "no wake" }),
    )
    .unwrap();

    let queued_dir = state.join("peers/inboxes").join("oc-abc123def4567890");
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_wake = false;
    let mut saw_plain = false;
    loop {
        if let Ok(entries) = fs::read_dir(&queued_dir) {
            for entry in entries.flatten() {
                let text = fs::read_to_string(entry.path()).unwrap();
                let record: serde_json::Value = serde_json::from_str(&text).unwrap();
                match record["body"].as_str() {
                    Some("wake please") => {
                        assert_eq!(record["wake"], json!(true), "got: {record}");
                        saw_wake = true;
                    }
                    Some("no wake") => {
                        assert!(
                            record.get("wake").is_none(),
                            "wake must be omitted unless true, got: {record}"
                        );
                        saw_plain = true;
                    }
                    _ => {}
                }
            }
        }
        if saw_wake && saw_plain {
            break;
        }
        assert!(Instant::now() < deadline, "both messages should be queued");
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(host);
}
