local ListPicker = require("maki.list_picker")
local TextInput = require("maki.text_input")

local POLL_MS = 500
local OWNER_REFRESH_TICKS = 4
local MAX_INBOX = 100
local MAX_BODY_BYTES = 262144
local MAX_RECORD_BYTES = MAX_BODY_BYTES + 4096
local NAME_HEX_WIDTH = 8
local MAX_NOTICE_RUNES = 120
local OWNER_STALE_SECONDS = 15
local MESSAGE_TTL_SECONDS = 300
local PROTOCOL_VERSION = 1
local ORIGIN_HOST = "maki"
local NOT_LIVE_ERR = "session not live"

local runtime = {
  root = nil,
  sessions = {},
  dirty = {},
  current_session = nil,
  statuses = {},
  ticks = 0,
  read_ticks = 0,
  read_cursor = 0,
  last_poll_err = nil,
  read_pending = false,
  cwd = nil,
}

local function normalize_dir(path)
  if type(path) ~= "string" or path == "" then
    return nil
  end
  local trimmed = path:gsub("/+$", "")
  if trimmed == "" then
    return "/"
  end
  return trimmed
end

runtime.cwd = normalize_dir(maki.uv.cwd())

local function valid_id(id)
  return type(id) == "string" and #id <= 128 and id:match("^[%w_-]+$") ~= nil
end

local function same_dir(peer, mine)
  return mine ~= nil and mine.cwd ~= nil and type(peer.cwd) == "string" and normalize_dir(peer.cwd) == mine.cwd
end

local function host_of(peer)
  local origin = peer.origin
  if type(origin) == "table" and type(origin.host) == "string" then
    return origin.host
  end
  return ORIGIN_HOST
end

-- The id is the session's, because the session is what survives a reload: the
-- next process resumes it under the same storage id, so addresses held by
-- other agents keep working. One record per live session, like the opencode
-- half, whose ids are the same hash of the same thing.
local function peer_id_for(session_id)
  return "mk-" .. session_id
end

local function session_status(session_id)
  return runtime.statuses[session_id] or "idle"
end

local function path_join(...)
  return maki.fs.joinpath(...)
end

local function ensure_dir(path)
  local ok, err = maki.fs.mkdir(path, { parents = true })
  if ok then
    return true
  end
  local meta, meta_err = maki.fs.metadata(path)
  if meta and meta.is_dir then
    return true
  end
  return nil, err or meta_err or ("could not create directory: " .. path)
end

local function ensure_layout()
  if runtime.root then
    return true
  end
  local state, state_err = maki.env.state_dir()
  if not state then
    return nil, state_err or "maki state directory is unavailable"
  end
  local root = path_join(state, "peers")
  local ok, err = ensure_dir(path_join(root, "owners"))
  if not ok then
    return nil, err
  end
  ok, err = ensure_dir(path_join(root, "inboxes"))
  if not ok then
    return nil, err
  end
  runtime.root = root
  return true
end

local function owner_path(id)
  return path_join(runtime.root, "owners", id .. ".json")
end

local function inbox_path(id)
  return path_join(runtime.root, "inboxes", id)
end

local function read_json(path)
  local meta, meta_err = maki.fs.metadata(path)
  if not meta then
    return nil, meta_err
  end
  if not meta.is_file then
    return nil, "not a file: " .. path
  end
  if meta.size and meta.size > MAX_RECORD_BYTES then
    return nil, "record is too large: " .. path
  end
  local text, read_err = maki.fs.read(path)
  if not text then
    return nil, read_err
  end
  local value, decode_err = maki.json.decode(text)
  if value == nil then
    return nil, decode_err or "invalid JSON"
  end
  return value, nil
end

local function write_json(path, value)
  local encoded, encode_err = maki.json.encode(value)
  if not encoded then
    return nil, encode_err
  end
  local ok, write_err = maki.fs.atomic_write(path, encoded)
  if not ok then
    return nil, write_err
  end
  return true
end

local function remove_file(path)
  local ok, err = maki.fs.rm(path, { force = true })
  if not ok then
    return nil, err
  end
  return true
end

local function wake_after_path()
  return path_join(runtime.root, "wake_threshold.json")
end

local function wake_counts_path()
  return path_join(runtime.root, "pending_wakes.json")
end

-- The receiver's wake threshold: once more than this many peer messages sit
-- unread in a session, the next one wakes it. Persisted so a reload keeps it;
-- absent or zero means only an explicit wake flag wakes.
local function wake_after()
  local raw = read_json(wake_after_path())
  local count = raw and tonumber(raw.count)
  if count and count > 0 then
    return math.floor(count)
  end
  return nil
end

local function set_wake_after(count)
  return write_json(wake_after_path(), { count = count })
end

-- Peer messages delivered to a session since it was last woken, keyed by
-- session id. A burst past the threshold wakes even when no single message
-- asked for it.
local function wake_counts()
  return read_json(wake_counts_path()) or {}
end

local function set_wake_count(session_id, count)
  local counts = wake_counts()
  if count then
    counts[session_id] = count
  else
    counts[session_id] = nil
  end
  return write_json(wake_counts_path(), counts)
end

local MAX_TITLE_RUNES = 64
local MAX_LIST_TITLE_RUNES = 24
local MAX_FLOAT_TITLE_RUNES = 48
local MAX_TOPIC_RUNES = 48
local MAX_MODEL_RUNES = 64
local MAX_NAME_RUNES = 32
local MAX_PATH_RUNES = 256
local MIN_ABBREV_CHARS = 4

-- The three statuses the protocol knows. A record that says anything else is
-- read as idle, because the status is printed in the peer list and a free
-- string there would be a line of somebody else's choosing.
local KNOWN_STATUSES = { idle = true, working = true, needs_input = true }

-- Derived from the peer id, not the title: titles are free text, mutable and
-- not unique, so they cannot be an address. The opencode half derives its name
-- from its peer id the same way, so both records read as one rule.
local function peer_name(id)
  local rest = id:gsub("^peer%-", "")
  return "maki-" .. rest:sub(1, NAME_HEX_WIDTH)
end

-- The characters that are control or whitespace to a reader but not to the C
-- locale: the C1 range, the Unicode space separators, the two line separators
-- and the zero width no break space. Lua's %c and %s are byte-wise and ASCII
-- only, so without this they survive here and are gone on the opencode half,
-- and the two halves print a title one byte apart.
--
-- The list is explicit on purpose. A range over the UTF-8 bytes of the space
-- separators would swallow the punctuation that lives between them, and the
-- em dash is in that range.
local INVISIBLE = {
  "\194[\128-\159]", -- C1 controls, U+0080 to U+009F
  "\194\160", -- no break space
  "\225\154\128", -- ogham space mark
  "\226\128\128",
  "\226\128\129",
  "\226\128\130",
  "\226\128\131",
  "\226\128\132",
  "\226\128\133",
  "\226\128\134",
  "\226\128\135",
  "\226\128\136",
  "\226\128\137",
  "\226\128\138", -- U+2000 to U+200A, the en quad to the hair space
  "\226\128\168",
  "\226\128\169", -- U+2028 and U+2029, the line and paragraph separators
  "\226\128\175", -- U+202F, the narrow no break space
  "\226\129\159", -- U+205F, the medium mathematical space
  "\227\128\128", -- U+3000, the ideographic space
  "\239\187\191", -- U+FEFF, the zero width no break space
}

-- Every one of them is a space, so a run of them collapses with the rest.
local function strip_invisible(text)
  for _, pattern in ipairs(INVISIBLE) do
    text = text:gsub(pattern, " ")
  end
  return text
end

-- Free text written by another agent is treated as data and never as markup:
-- control characters go, whitespace collapses to one space, and the cap lands
-- on a rune boundary so a code point is never split. A title and a topic are
-- both that, and the only difference between them is how much of them there
-- is room for.
local function sanitize_text(text, cap)
  if type(text) ~= "string" then
    return nil
  end
  local flat = strip_invisible(text):gsub("%c", " "):gsub("%s+", " "):match("^%s*(.-)%s*$")
  if flat == "" then
    return nil
  end
  local cut = utf8.offset(flat, cap + 1)
  if cut then
    flat = flat:sub(1, cut - 1)
  end
  return flat
end

local function sanitize_title(title)
  return sanitize_text(title, MAX_TITLE_RUNES)
end

local function register_session(session_id)
  if runtime.sessions[session_id] then
    return
  end
  local record = {
    protocol = PROTOCOL_VERSION,
    id = peer_id_for(session_id),
    name = peer_name(peer_id_for(session_id)),
    started = os.time(),
    last_seen = os.time(),
    status = session_status(session_id),
    -- The host that wrote the record, the way the opencode half writes it. A
    -- reader that finds no origin reads the record as this host's, so the two
    -- halves read a record the same way.
    origin = { host = ORIGIN_HOST },
  }
  -- Optional on purpose. Bumping PROTOCOL_VERSION would make an upgraded half
  -- invisible to a half that was not upgraded, since readers reject any record
  -- whose protocol is not theirs.
  if runtime.cwd then
    record.cwd = normalize_dir(runtime.cwd)
  end
  runtime.sessions[session_id] = record
  runtime.dirty[session_id] = true
end

-- A session that is gone takes its presence and its mail with it.
local function unregister_session(session_id)
  local record = runtime.sessions[session_id]
  if not record then
    return
  end
  remove_file(owner_path(record.id))
  maki.fs.rm(inbox_path(record.id), { recursive = true, force = true })
  runtime.sessions[session_id] = nil
  runtime.dirty[session_id] = nil
  runtime.statuses[session_id] = nil
end

local function flush_session(session_id)
  local record = runtime.sessions[session_id]
  if not record then
    return true
  end
  record.last_seen = os.time()
  record.status = session_status(session_id)
  return write_json(owner_path(record.id), record)
end

-- Dirty records flush on the tick they changed on, the rest on the heartbeat
-- so last_seen keeps breathing. The heartbeat is not reset by a dirty flush,
-- or a session that changes every tick would never reach it.
local function flush_sessions()
  local due = runtime.ticks >= OWNER_REFRESH_TICKS
  if due then
    runtime.ticks = 0
  end
  for session_id in pairs(runtime.sessions) do
    if due or runtime.dirty[session_id] then
      runtime.dirty[session_id] = nil
      local written, write_err = flush_session(session_id)
      if not written then
        return nil, write_err
      end
    end
  end
  return true
end

-- The record of the session acting, created if this is its first action
-- before the heartbeat reached it. The write is synchronous on purpose: a
-- tool that lists or sends must find its own record on disk when it returns,
-- not one heartbeat later.
local function ensure_session(session_id)
  if not session_id then
    return nil, "no live session for this peer action"
  end
  local ok, err = ensure_layout()
  if not ok then
    return nil, err
  end
  register_session(session_id)
  local record = runtime.sessions[session_id]
  runtime.dirty[session_id] = nil
  local written, write_err = flush_session(session_id)
  if not written then
    return nil, write_err
  end
  return record
end

-- maki.session.read is the authority for status, title, working directory and
-- model of one session, and each live session carries its own record, so
-- peers see sessions, not processes. It is a UI roundtrip and answers only
-- when the loop drains UiAction between frames, and ui_roundtrip carries no
-- deadline on purpose because open_editor holds the loop for as long as it is
-- up. The refresh therefore runs in a spawned task that outlives its caller,
-- so a slow UI delays the record instead of the loop.
local function current_session()
  if runtime.current_session then
    return runtime.current_session
  end
  local id, err = maki.session.current()
  if id then
    runtime.current_session = id
    return id
  end
  return nil, err
end

local function refresh_one(session_id)
  local snapshot, read_err = maki.session.read({ session = session_id })
  if type(snapshot) ~= "table" then
    maki.log.warn("peer: session read failed: " .. tostring(read_err))
    return
  end
  local record = runtime.sessions[session_id]
  if not record then
    return
  end
  if snapshot.status == "idle" or snapshot.status == "working" or snapshot.status == "needs_input" then
    runtime.statuses[session_id] = snapshot.status
  end
  local dir = normalize_dir(snapshot.cwd)
  if dir and dir ~= record.cwd then
    record.cwd = dir
    runtime.dirty[session_id] = true
  end
  -- Assigning nil removes the key, which the encoder omits, so a cleared title
  -- stops being published rather than sticking to whatever was read first.
  local title = sanitize_title(snapshot.title)
  if title ~= record.title then
    record.title = title
    runtime.dirty[session_id] = true
  end
  if type(snapshot.model) == "string" and snapshot.model ~= record.model then
    record.model = snapshot.model
    runtime.dirty[session_id] = true
  end
end

-- The focused session is registered from the first event that names it, and
-- the current listing seeds it before the first event arrives. One read per
-- heartbeat, rotating through the known sessions, so a slow session delays
-- only its own record. One refresh in flight at a time: a task parked on a
-- busy loop would otherwise accumulate one per tick.
local function refresh_sessions()
  local focused = current_session()
  if focused then
    register_session(focused)
  end
  local ids = {}
  for session_id in pairs(runtime.sessions) do
    ids[#ids + 1] = session_id
  end
  table.sort(ids)
  if #ids == 0 then
    return
  end
  runtime.read_cursor = (runtime.read_cursor % #ids) + 1
  refresh_one(ids[runtime.read_cursor])
end

local function request_refresh()
  if runtime.read_pending then
    return
  end
  runtime.read_pending = true
  local started, start_err = maki.async.spawn(function()
    local ok, err = pcall(refresh_sessions)
    runtime.read_pending = false
    if not ok then
      maki.log.warn("peer refresh: " .. tostring(err))
    end
  end)
  if not started then
    runtime.read_pending = false
    maki.log.warn("peer refresh could not start: " .. tostring(start_err))
  end
end

local function owner_entries()
  local entries, err = maki.fs.dir(path_join(runtime.root, "owners"), { depth = 1 })
  if not entries then
    return nil, err
  end
  return entries
end

-- Every presence record on disk, live or stale, each carrying `age` in seconds.
-- Resolution needs stale records too, so it can say a peer may have exited
-- rather than pretending it never existed.
local function scan_owners()
  local entries, entries_err = owner_entries()
  if not entries then
    return nil, entries_err
  end
  local now = os.time()
  local peers = {}
  for _, entry in ipairs(entries) do
    local name, kind = entry[1], entry[2]
    if kind == "file" and name:match("%.json$") then
      local record = read_json(path_join(runtime.root, "owners", name))
      if
        type(record) == "table"
        and record.protocol == PROTOCOL_VERSION
        and valid_id(record.id)
        and tonumber(record.last_seen)
      then
        record.age = now - tonumber(record.last_seen)
        -- A record is written by another agent, so its free text is data and
        -- never markup. The opencode half sanitises a title when it reads a
        -- record, and the two halves have to read the same.
        record.title = sanitize_title(record.title)
        record.model = sanitize_text(record.model, MAX_MODEL_RUNES)
        -- The name, the directory and the host label are printed too, so they
        -- are read with the same rule as a title.
        record.name = sanitize_text(record.name, MAX_NAME_RUNES) or record.id
        record.cwd = sanitize_text(record.cwd, MAX_PATH_RUNES)
        if type(record.origin) == "table" then
          record.origin.host = sanitize_text(record.origin.host, MAX_NAME_RUNES)
        end
        if not KNOWN_STATUSES[record.status] then
          record.status = "idle"
        end
        peers[#peers + 1] = record
      end
    end
  end
  table.sort(peers, function(a, b)
    return a.id < b.id
  end)
  return peers, nil
end

local function is_live(peer)
  return peer.age <= OWNER_STALE_SECONDS
end

local function list_peers()
  if not runtime.root then
    local ok, layout_err = ensure_layout()
    if not ok then
      return nil, layout_err
    end
  end
  local peers, scan_err = scan_owners()
  if not peers then
    return nil, scan_err
  end
  local live = {}
  for _, peer in ipairs(peers) do
    if is_live(peer) then
      live[#live + 1] = peer
    end
  end
  return live, nil
end

local function peer_label(peer)
  return string.format("%s [%s]", peer.name, peer.id)
end

local function peer_labels(peers)
  local parts = {}
  for _, peer in ipairs(peers) do
    parts[#parts + 1] = peer_label(peer)
  end
  return table.concat(parts, ", ")
end

-- Most specific match wins outright, so an exact id is never reported as
-- ambiguous just because another peer shares its prefix.
local function match_peers(query, peers)
  local by_id, by_name, by_name_suffix, by_id_prefix = {}, {}, {}, {}
  local lowered = query:lower()
  for _, peer in ipairs(peers) do
    if peer.id == query then
      by_id[#by_id + 1] = peer
    elseif peer.name == query then
      by_name[#by_name + 1] = peer
    elseif #lowered <= #peer.name and peer.name:lower():sub(-#lowered) == lowered then
      by_name_suffix[#by_name_suffix + 1] = peer
    elseif #lowered <= #peer.id and peer.id:lower():sub(1, #lowered) == lowered then
      by_id_prefix[#by_id_prefix + 1] = peer
    end
  end
  if #by_id > 0 then
    return by_id
  end
  if #by_name > 0 then
    return by_name
  end
  if #by_name_suffix > 0 then
    return by_name_suffix
  end
  return by_id_prefix
end

local function resolve_target(query, self_id)
  if type(query) ~= "string" or query:match("^%s*$") then
    return nil, "a peer name or id is required"
  end
  local peers, scan_err = scan_owners()
  if not peers then
    return nil, scan_err
  end
  -- The session that asked is not a target anywhere in this function. A send
  -- to yourself would only arrive back in your own session, and the suggestion
  -- list already refused to offer it, so matching has to agree with that. The
  -- other sessions of this process are ordinary peers.
  local others = {}
  for _, peer in ipairs(peers) do
    if peer.id ~= self_id then
      others[#others + 1] = peer
    end
  end
  local matches = match_peers(query, others)
  if #matches == 0 then
    local live = {}
    for _, peer in ipairs(others) do
      if is_live(peer) then
        live[#live + 1] = peer
      end
    end
    -- "live" is load bearing once the sweep horizon is longer than the stale
    -- window: after it, a peer that exited reads the same as one that never
    -- existed, and this must not claim to know which.
    if #live == 0 then
      return nil, string.format('no live peer matches "%s"; no other local peers are registered', query)
    end
    return nil, string.format('no live peer matches "%s"; pass one of: %s', query, peer_labels(live))
  end
  local live = {}
  for _, peer in ipairs(matches) do
    if is_live(peer) then
      live[#live + 1] = peer
    end
  end
  if #live == 1 then
    return live[1]
  end
  if #live > 1 then
    return nil, string.format('"%s" matches %d peers: %s', query, #live, peer_labels(live))
  end
  -- Nothing live matched, but something did. Asking the reader to
  -- disambiguate between peers that have all exited is not useful, so name the
  -- newest and say how many there were.
  table.sort(matches, function(a, b)
    return a.age < b.age
  end)
  local peer = matches[1]
  local many = ""
  if #matches > 1 then
    many = string.format(" (%d exited peers match, this is the newest)", #matches)
  end
  return nil, string.format("peer %s last refreshed %ds ago; it may have exited%s", peer_label(peer), peer.age, many)
end

-- The kind is one of two words, and a kind nobody knows is a mistake worth
-- reporting rather than a message to send. Both halves refuse it the same
-- way, and they refuse it before anything is queued.
local function check_kind(kind)
  if kind == nil or kind == "observation" or kind == "status" then
    return nil
  end
  return "kind must be observation or status"
end

local function new_message_id(owner_id, to)
  for _ = 1, 10 do
    local id = string.format("%s-%x-%x", owner_id, os.time(), math.random(0, 0x7fffffff))
    local path = path_join(inbox_path(to), id .. ".json")
    if not maki.fs.metadata(path) then
      return id
    end
  end
  return nil, "could not allocate a message id"
end

local function encode_body(body)
  if type(body) == "string" then
    if #body > MAX_BODY_BYTES then
      return nil, "message body is too large"
    end
    if body:match("^%s*$") then
      return nil, "message body is blank"
    end
    return body
  end
  local encoded, err = maki.json.encode(body)
  if not encoded then
    return nil, err
  end
  if #encoded > MAX_BODY_BYTES then
    return nil, "message body is too large"
  end
  return encoded
end

local function queue_message(owner, target, body, opts)
  opts = opts or {}
  local encoded_body, body_err = encode_body(body)
  if not encoded_body then
    return nil, body_err
  end
  local kind = opts.kind or "observation"
  if kind ~= "observation" and kind ~= "status" then
    return nil, "kind must be observation or status"
  end
  local ttl = tonumber(opts.ttl_seconds) or MESSAGE_TTL_SECONDS
  ttl = math.max(1, math.min(math.floor(ttl), MESSAGE_TTL_SECONDS))
  local message_id = opts.id
  if message_id and not valid_id(message_id) then
    return nil, "invalid message id"
  end
  if not message_id then
    local generated, id_err = new_message_id(owner.id, target.id)
    if not generated then
      return nil, id_err
    end
    message_id = generated
  end
  local inbox = inbox_path(target.id)
  local ok, dir_err = ensure_dir(inbox)
  if not ok then
    return nil, dir_err
  end
  local path = path_join(inbox, message_id .. ".json")
  local meta = maki.fs.metadata(path)
  if meta then
    return { id = message_id, peer_id = target.id, state = "duplicate" }
  end
  local message = {
    protocol = PROTOCOL_VERSION,
    id = message_id,
    from = owner.id,
    from_name = owner.name,
    to = target.id,
    kind = kind,
    body = encoded_body,
    origin = { host = ORIGIN_HOST },
    created = os.time(),
    expires = os.time() + ttl,
  }
  -- A session id only means something on the host that minted it, so it is
  -- only written when the receiver is this host and could act on it. The
  -- opencode half writes it the same way.
  if opts.session and host_of(target) == ORIGIN_HOST then
    message.session = opts.session
  end
  -- The topic is optional, and it is sanitised here so the record holds
  -- something a reader can print. A message without one is still a message.
  local topic = sanitize_text(opts.topic, MAX_TOPIC_RUNES)
  if topic then
    message.topic = topic
  end
  -- Wake only means something as true: a false flag is the absence of one.
  if opts.wake == true then
    message.wake = true
  end
  local written, write_err = write_json(path, message)
  if not written then
    return nil, write_err
  end
  return { id = message_id, peer_id = target.id, state = "queued" }
end

-- `query` is a peer name, a peer id, or any suffix or prefix of either, so it
-- is resolved against the presence records rather than validated as an id.
local function send_message(query, body, opts, self_session_id)
  opts = opts or {}
  local mine, self_err = ensure_session(self_session_id)
  if not mine then
    return nil, self_err
  end
  local target, resolve_err = resolve_target(query, mine.id)
  if not target then
    return nil, resolve_err
  end
  return queue_message(mine, target, body, opts)
end

local function broadcast_message(body, opts, self_session_id)
  opts = opts or {}
  local mine, self_err = ensure_session(self_session_id)
  if not mine then
    return nil, self_err
  end
  local peers, list_err = list_peers()
  if not peers then
    return nil, list_err
  end
  local same_dir_only = opts.same_dir_only == true
  -- Only the messages that were really queued are counted. A message that was
  -- rejected is not queued, and the opencode half does not count it either.
  local queued = 0
  for _, peer in ipairs(peers) do
    if peer.id ~= mine.id and (not same_dir_only or same_dir(peer, mine)) then
      local receipt = queue_message(mine, peer, body, opts)
      if receipt then
        queued = queued + 1
      end
    end
  end
  return queued, nil
end

local function valid_message(message, owner_id)
  return type(message) == "table"
    and message.protocol == PROTOCOL_VERSION
    and message.to == owner_id
    and type(message.from) == "string"
    and type(message.from_name) == "string"
    and type(message.body) == "string"
    and type(message.id) == "string"
    and (message.session == nil or type(message.session) == "string")
    and (message.topic == nil or type(message.topic) == "string")
    and (message.wake == nil or type(message.wake) == "boolean")
end

-- A topic is the subject of the message: a short label that says what the
-- message is about, so a recipient can tell a box wide notice from a question
-- without reading the body. It is free text from another agent, so it is
-- sanitised like a title, and it is optional: a message without one is still
-- a message and reads the way it always did.
local function topic_of(message)
  return sanitize_text(message.topic, MAX_TOPIC_RUNES)
end

-- The body with its topic in front of it, the way both hosts print it.
local function message_body(message)
  local topic = topic_of(message)
  if topic then
    return topic .. ": " .. message.body
  end
  return message.body
end

-- One string, mirrored byte for byte by the opencode half, so a reader can map
-- the prefix back to a name without consulting peer_list.
local function delivery_text(message)
  -- The sender name is free text from another host, printed on one line with
  -- the id: sanitised like a title, and the id stands in when nothing
  -- printable is left.
  local name = sanitize_text(message.from_name, MAX_NAME_RUNES) or message.from
  return string.format("[peer %s %s] %s", name, message.from, message_body(message))
end

-- A step is one line, so the body is flattened to one line and cut. The whole
-- message stays in the session, where the model reads it, so the step only has
-- to say what about.
local function body_line(message)
  local flat = strip_invisible(message_body(message)):gsub("%c", " "):gsub("%s+", " "):match("^%s*(.-)%s*$")
  if flat == "" then
    flat = "(no text)"
  end
  local cut = utf8.offset(flat, MAX_NOTICE_RUNES + 1)
  if cut then
    flat = flat:sub(1, cut - 1) .. "…"
  end
  return flat
end

-- A delivered message reaches the model as an observation, and the transcript
-- does not show observations, so without this the user sees nothing at all.
-- A chat item draws the message as a step, the way the monitor draws a job
-- exit, and the sender's short name is the label, which the host paints in
-- the colour of a tool name. A host without chat items falls back to a notice
-- in the status bar.
--
-- A step names the session the message went to, so it lands in that session's
-- transcript whichever tab is focused. The step says when that is another
-- session than the focused one, so the reader does not look for the message
-- in the wrong place.
--
-- The host enforces the item contract (`session`, and `title` on every
-- update) with a runtime error, and a host on another contract gets the notice
-- instead of silence.
local function draw_step(item, detail)
  item.status = "running"
  maki.ui.chat_item(item)
  item.status = "done"
  item.detail = detail
  maki.ui.chat_item(item)
end

local function draw_message(message, target)
  local body = body_line(message)
  local focused = runtime.current_session
  local elsewhere = ""
  if focused and target and focused ~= target then
    elsewhere = " (another session)"
  end
  -- The label is the sender's short name and it sits on one line of the
  -- transcript, so it is sanitised like any other free text. A name is the
  -- sender's own, so this only matters for a record that was forged.
  local label = sanitize_text(message.from_name, MAX_NAME_RUNES) or "peer"
  local session = target and tostring(target)
  local item = { id = "peer:" .. message.id, session = session, label = label, title = body }
  local drawn, step_err = session
    and type(maki.ui.chat_item) == "function"
    and pcall(draw_step, item, body .. elsewhere)
  if drawn then
    return
  end
  if step_err then
    maki.log.warn("peer step: " .. tostring(step_err))
  end
  maki.notify(body, "info", { title = label })
end

-- A session id only means something to the host that minted it. An id from
-- another host cannot name a session here, so honour it only for our own.
local function message_session(message)
  local origin = message.origin
  if type(origin) == "table" and type(origin.host) == "string" and origin.host ~= ORIGIN_HOST then
    return nil
  end
  return message.session
end

-- An unaddressed message sits in the inbox of the session it was sent to, so
-- that session is the target; it may not be live right now, but sessions
-- resume under the same id, so retry rather than drop.
local function deliver_message(path, message, inbox_session_id)
  local target = message_session(message)
  local addressed = target ~= nil
  if not target then
    target = inbox_session_id
  end
  if not target then
    return "retry", "no live session for peer message"
  end
  local text = delivery_text(message)
  -- An explicit wake flag always wakes. Otherwise the receiver's threshold
  -- decides: more than wake_after unread peer messages in the session wakes
  -- it, so a burst lands as one turn instead of N silent notes.
  local wake = message.wake == true
  local threshold = wake_after()
  local next_count = nil
  if not wake and threshold then
    next_count = (tonumber(wake_counts()[tostring(target)]) or 0) + 1
    if next_count > threshold then
      wake = true
    end
  end
  local delivered, notify_err = maki.session.notify(text, {
    session = target,
    wake = wake,
    -- The transcript line. The model still reads `text`; this is the one
    -- line a later turn draws when it accepts the observation.
    display = body_line(message),
  })
  if not delivered then
    if addressed and type(notify_err) == "string" and notify_err:sub(1, #NOT_LIVE_ERR) == NOT_LIVE_ERR then
      return "dead", notify_err
    end
    return "retry", notify_err
  end
  -- The count only moves once the message really landed, so a retry does not
  -- count twice. Waking resets it: the turn that starts reads them all.
  if next_count then
    set_wake_count(tostring(target), wake and nil or next_count)
  end
  local removed, remove_err = remove_file(path)
  if not removed then
    maki.log.error("peer: delivered " .. message.id .. " but could not remove it: " .. tostring(remove_err))
  end
  -- The session records the message, but the transcript does not show it, so
  -- the step is what tells the user a peer wrote. A step that raises must not
  -- take the rest of the poll down with it.
  local shown, draw_err = pcall(draw_message, message, target)
  if not shown then
    maki.log.warn("peer step: " .. tostring(draw_err))
  end
  return "delivered", nil
end

-- A record we can read but cannot use is never going to become deliverable:
-- both writers are atomic, so neither half produces a torn record, and a
-- misfiled record cannot be delivered by any poller. Leaving it would re-read
-- and re-warn on every pass forever. A failed read is different, since that
-- may be transient, so the read failure is handled before this runs.
local function drop_undeliverable(name, path, why)
  maki.log.warn("peer: dropped undeliverable message " .. name .. ": " .. tostring(why))
  remove_file(path)
end

local function receive_inbox(session_id, record)
  local inbox = inbox_path(record.id)
  local ok, dir_err = ensure_dir(inbox)
  if not ok then
    return nil, dir_err
  end
  local entries, entries_err = maki.fs.dir(inbox, { depth = 1 })
  if not entries then
    return nil, entries_err
  end
  local pending = {}
  local now = os.time()
  for _, entry in ipairs(entries) do
    local name, kind = entry[1], entry[2]
    if kind == "file" and name:match("%.json$") then
      local path = path_join(inbox, name)
      -- One read, then decode those bytes. Reading twice would let a delete
      -- land between the two and turn a good message into an undeliverable one.
      local meta = maki.fs.metadata(path)
      if not meta or not meta.is_file then
        maki.log.warn("peer: could not stat " .. name)
      elseif meta.size and meta.size > MAX_RECORD_BYTES then
        drop_undeliverable(name, path, "record is too large")
      else
        local text, read_err = maki.fs.read(path)
        if not text then
          maki.log.warn("peer: could not read " .. name .. ": " .. tostring(read_err))
        else
          local message = maki.json.decode(text)
          if not valid_message(message, record.id) then
            drop_undeliverable(name, path, "unparsable or misfiled")
          elseif tonumber(message.expires) and tonumber(message.expires) <= now then
            remove_file(path)
          else
            pending[#pending + 1] = { path = path, value = message }
          end
        end
      end
    end
  end
  table.sort(pending, function(a, b)
    return (a.value.created or 0) < (b.value.created or 0)
  end)
  local overflow = #pending - MAX_INBOX
  if overflow > 0 then
    maki.log.warn("peer: " .. overflow .. " messages waited behind the inbox cap this cycle")
  end
  local delivery_errors = {}
  for index = 1, math.min(#pending, MAX_INBOX) do
    local item = pending[index]
    local state, deliver_err = deliver_message(item.path, item.value, session_id)
    if state == "delivered" then
      maki.api.exec_autocmds("PeerMessage", {
        pattern = item.value.from,
        data = { message = item.value, receipt = { state = "delivered" } },
      })
    elseif state == "dead" then
      maki.log.warn("peer: dropped " .. item.value.id .. " for " .. record.id .. ": " .. tostring(deliver_err))
      remove_file(item.path)
    elseif deliver_err then
      delivery_errors[#delivery_errors + 1] = deliver_err
    end
  end
  if #delivery_errors > 0 then
    return nil, table.concat(delivery_errors, "; ")
  end
  return true
end

-- Each live session reads its own inbox, so mail lands on the session it was
-- addressed to even while another session of this process is focused.
local function receive_messages()
  local failed = nil
  for session_id, record in pairs(runtime.sessions) do
    local ok, err = receive_inbox(session_id, record)
    if not ok and not failed then
      failed = err
    end
  end
  if failed then
    return nil, failed
  end
  return true
end

local function poll()
  -- The body runs inside a pcall and the next tick is scheduled after it, so
  -- a slow delivery cannot start a second poll on top of this one. Two
  -- overlapping polls would both read the same inbox and deliver twice, which
  -- is exactly what the opencode half hit in the field.
  local ok, err = pcall(function()
    local laid, layout_err = ensure_layout()
    if not laid then
      maki.log.warn("peer layout: " .. layout_err)
      return
    end
    runtime.ticks = runtime.ticks + 1
    -- Flush before refreshing. A refresh sets fields on records, and it
    -- cannot set a field on a record that does not exist yet, so the other
    -- order would silently drop whatever the first refresh learned.
    local _, flush_err = flush_sessions()
    if flush_err then
      maki.log.warn("peer flush: " .. flush_err)
    end
    runtime.read_ticks = runtime.read_ticks + 1
    if runtime.read_ticks >= OWNER_REFRESH_TICKS then
      runtime.read_ticks = 0
      request_refresh()
    end
    local _, receive_err = receive_messages()
    if receive_err then
      maki.log.warn("peer inbox: " .. receive_err)
    end
  end)
  -- Warn on a poll failure, but once per distinct message. A failure that
  -- persists is the same line twice a second, and a log nobody can read is its
  -- own kind of silence. A new failure still warns at once, and recovery clears
  -- it so a recurrence is not swallowed by the last one.
  if not ok then
    local msg = tostring(err)
    if msg ~= runtime.last_poll_err then
      runtime.last_poll_err = msg
      maki.log.warn("peer poll: " .. msg)
    end
  else
    runtime.last_poll_err = nil
  end
  maki.defer_fn(poll, POLL_MS)
end

local function register_status_autocmds()
  -- A session becomes a peer on the first event that names it, the same rule
  -- the opencode half follows, and unregistering is SessionEnd's job.
  maki.api.create_autocmd("SessionStatusChanged", {
    callback = function(ev)
      runtime.statuses[ev.data.session_id] = ev.data.status
      register_session(ev.data.session_id)
      runtime.dirty[ev.data.session_id] = true
    end,
  })
  maki.api.create_autocmd("SessionFocusChanged", {
    callback = function(ev)
      runtime.current_session = ev.data.session_id
      register_session(ev.data.session_id)
      runtime.dirty[ev.data.session_id] = true
    end,
  })
  maki.api.create_autocmd("ModelChanged", {
    callback = function(ev)
      local data = ev.data or {}
      local session_id = data.session_id or runtime.current_session
      local record = session_id and runtime.sessions[session_id]
      if record and type(data.model) == "table" and type(data.model.spec) == "string" then
        record.model = data.model.spec
        runtime.dirty[session_id] = true
      end
    end,
  })
  maki.api.create_autocmd("SessionEnd", {
    callback = function(ev)
      local session_id = ev.data.session_id
      runtime.statuses[session_id] = nil
      if runtime.current_session == session_id then
        runtime.current_session = nil
      end
      -- A reload hands the session to the next process under the same id, so
      -- the record keeps standing: its title, model and directory are still
      -- true of the resumed session, and the next process takes the record
      -- over instead of minting an empty one. Any other end takes both.
      if ev.data.reason == "reload" then
        runtime.sessions[session_id] = nil
        runtime.dirty[session_id] = nil
        return
      end
      unregister_session(session_id)
    end,
  })
end

local function common_prefix_len(a, b)
  if not a or not b then
    return 0
  end
  local common = 0
  while common < #a and common < #b and a:sub(common + 1, common + 1) == b:sub(common + 1, common + 1) do
    common = common + 1
  end
  return common
end

-- Like git abbreviating hashes: the shortest prefix of each id that still
-- separates it from every other live peer, never below MIN_ABBREV_CHARS.
-- Resolution accepts any unambiguous prefix, so a shortened list line stays a
-- valid handle, and an exited peer that shares the prefix cannot block a
-- match because live matches win.
local function abbreviate_ids(peers)
  local sorted = {}
  for index, peer in ipairs(peers) do
    sorted[index] = peer.id
  end
  table.sort(sorted)
  local widths = {}
  for index, id in ipairs(sorted) do
    local shared = math.max(common_prefix_len(id, sorted[index - 1]), common_prefix_len(id, sorted[index + 1]))
    local width = shared + 1
    if width < MIN_ABBREV_CHARS then
      width = MIN_ABBREV_CHARS
    end
    if width > #id then
      width = #id
    end
    widths[id] = width
  end
  return widths
end

-- The list is one line per peer and the title is the widest thing on it, so
-- the display cap is tighter than the stored cap. The ellipsis says cut; the
-- record still carries the full form.
local function list_title(record)
  if not record.title then
    return nil
  end
  local cut = utf8.offset(record.title, MAX_LIST_TITLE_RUNES + 1)
  if not cut then
    return record.title
  end
  return record.title:sub(1, cut - 1) .. "…"
end

local function float_title(record)
  if not record.title then
    return nil
  end
  local cut = utf8.offset(record.title, MAX_FLOAT_TITLE_RUNES + 1)
  if not cut then
    return record.title
  end
  return record.title:sub(1, cut - 1) .. "…"
end

local function list_cwd(record)
  if type(record.cwd) == "string" and record.cwd ~= "" then
    return record.cwd
  end
  return "-"
end

local function render_peer_line(peer, mine, widths, grouped, full_title)
  local id = peer.id:sub(1, widths[peer.id] or #peer.id)
  local line
  if grouped then
    line = string.format(
      "- %s  %s  %s  %s  via %s",
      id,
      peer.status,
      peer.model or "-",
      (full_title and float_title(peer)) or list_title(peer) or "-",
      host_of(peer)
    )
  else
    line = string.format(
      "- %s  %s  %s  %s  %s  via %s",
      id,
      peer.status,
      peer.model or "-",
      (full_title and float_title(peer)) or list_title(peer) or "-",
      list_cwd(peer),
      host_of(peer)
    )
  end
  if peer.id == mine.id then
    line = line .. "  (you)"
  end
  -- Untagged means the ordinary case: a local peer in the same directory as
  -- the session that asked. Only the exceptions earn a tag.
  if not grouped and mine.cwd ~= nil and type(peer.cwd) == "string" and not same_dir(peer, mine) then
    line = line .. "  (other dir)"
  end
  return line
end

local function peer_list_lines(self_session_id, full_title)
  local mine, mine_err = ensure_session(self_session_id)
  if not mine then
    return nil, mine_err
  end
  local peers, err = list_peers()
  if not peers then
    return nil, err
  end
  local widths = abbreviate_ids(peers)
  local lines = {}
  -- A shared service can publish dozens of sessions. Put the ones that need
  -- attention first and group the quiet ones by directory so the list is a
  -- set of choices rather than a wall of lines.
  if #peers > 4 then
    local active, idle = {}, {}
    for _, peer in ipairs(peers) do
      if peer.status == "idle" then
        idle[#idle + 1] = peer
      else
        active[#active + 1] = peer
      end
    end
    lines[1] = string.format("%d peers: %d active, %d idle.", #peers, #active, #idle)
    for _, peer in ipairs(active) do
      lines[#lines + 1] = render_peer_line(peer, mine, widths, true, full_title)
    end
    local dirs, groups = {}, {}
    for _, peer in ipairs(idle) do
      local dir = list_cwd(peer)
      if not groups[dir] then
        groups[dir] = {}
        dirs[#dirs + 1] = dir
      end
      groups[dir][#groups[dir] + 1] = peer
    end
    for _, dir in ipairs(dirs) do
      lines[#lines + 1] = dir .. ":"
      for _, peer in ipairs(groups[dir]) do
        lines[#lines + 1] = "  " .. render_peer_line(peer, mine, widths, true, full_title)
      end
    end
    return lines, nil
  end
  for _, peer in ipairs(peers) do
    lines[#lines + 1] = render_peer_line(peer, mine, widths, false, full_title)
  end
  if #lines == 0 then
    lines[1] = "No other local peers are registered."
  end
  return lines, nil
end

local function peer_list_output(self_session_id)
  local lines, err = peer_list_lines(self_session_id)
  if not lines then
    return nil, err
  end
  return table.concat(lines, "\n")
end

-- Full ids, not display abbreviations: a shortened id could name two peers.
local function peer_cwd_output(self_session_id)
  local mine, mine_err = ensure_session(self_session_id)
  if not mine then
    return nil, mine_err
  end
  local peers, err = list_peers()
  if not peers then
    return nil, err
  end
  local map = {}
  for _, peer in ipairs(peers) do
    map[peer.id] = type(peer.cwd) == "string" and peer.cwd ~= "" and peer.cwd or maki.NIL
  end
  local encoded, encode_err = maki.json.encode(map)
  if not encoded then
    return nil, encode_err or "could not encode peer directories"
  end
  return encoded
end

local PEER_WINDOW_MARGIN = 4
local PEER_WINDOW_MAX_WIDTH = 96

-- The float keeps the tool's plain lines as its source of truth. Only the
-- display builds spans, so the text a peer sees in a tool and in the float
-- stays identical while the float gains aligned columns and colour.
-- Theme styles can carry a background, which makes a whole row shout. Keep
-- the theme's foreground, but never its fill.
local function style_or(name, fallback)
  local style = maki.ui.theme_style(name)
  if not style then
    return fallback
  end
  return { fg = style.fg, bold = style.bold or true, dim = style.dim }
end

local function peer_styles()
  return {
    heading = style_or("heading", { bold = true }),
    section = style_or("keybind_section", { bold = true }),
    working = style_or("success", { bold = true, fg = "green" }),
    waiting = style_or("warning", { bold = true, fg = "yellow" }),
    dim = style_or("status_dim", { fg = "gray", dim = true }),
    you = style_or("accent", { bold = true }),
    tag = style_or("warning", { fg = "yellow" }),
  }
end

local MAX_MODEL_CELLS = 26

local function fit_cell(cell, width)
  if maki.ui.display_width(cell) <= width then
    return cell
  end
  local cut = maki.ui.truncate_text(cell, math.max(0, width - 1))
  return cut.head .. "…"
end

local function split_cells(line)
  local indent = line:match("^ +") or ""
  line = line:sub(#indent + 1)
  local cells, pos = {}, 1
  while true do
    local start, finish = line:find("  ", pos, true)
    if not start then
      cells[#cells + 1] = line:sub(pos)
      break
    end
    cells[#cells + 1] = line:sub(pos, start - 1)
    pos = finish + 1
  end
  return cells, indent
end

local function pad_cell(cell, width)
  local gap = width - maki.ui.display_width(cell)
  if gap <= 0 then
    return cell
  end
  return cell .. string.rep(" ", gap)
end

local function cell_style(cell, line, styles)
  if cell:sub(1, 2) == "- " then
    if line:find("(you)", 1, true) then
      return styles.you
    end
    return nil
  end
  if cell == "working" then
    return styles.working
  end
  if cell == "needs_input" then
    return styles.waiting
  end
  if cell == "idle" then
    return styles.dim
  end
  return nil
end

local function via_index(cells)
  for j, cell in ipairs(cells) do
    if cell:sub(1, 4) == "via " then
      return j
    end
  end
  return nil
end

-- Two lines per peer: the first carries the id, status and title, the second
-- the model, directory and host. Neither line has to fight for a narrow
-- column, so titles and directories keep their full text.
local function styled_list_lines(plain)
  local styles = peer_styles()
  local rows, indents = {}, {}
  local id_w, status_w, title_w, model_w = 0, 0, 0, 0
  for i, line in ipairs(plain) do
    local cells, indent = split_cells(line)
    rows[i], indents[i] = cells, indent
    if #cells > 1 then
      local via = via_index(cells)
      id_w = math.max(id_w, maki.ui.display_width(cells[1]))
      status_w = math.max(status_w, maki.ui.display_width(cells[2]))
      model_w = math.max(model_w, math.min(maki.ui.display_width(cells[3] or "-"), MAX_MODEL_CELLS))
      if via and via >= 5 then
        title_w = math.max(title_w, maki.ui.display_width(cells[4] or "-"))
      end
    end
  end
  local lines = {}
  for i, line in ipairs(plain) do
    local cells, indent = rows[i], indents[i]
    if #cells == 1 then
      local style = styles.section
      if line:match("^%d+ peers") then
        style = styles.heading
      end
      lines[#lines + 1] = { { line, style } }
    else
      local via = via_index(cells) or #cells
      local first = {}
      if indent ~= "" then
        first[#first + 1] = { indent }
      end
      first[#first + 1] = { pad_cell(cells[1], id_w), cell_style(cells[1], line, styles) }
      first[#first + 1] = { "  " }
      first[#first + 1] = { pad_cell(cells[2], status_w), cell_style(cells[2], line, styles) }
      first[#first + 1] = { "  " }
      first[#first + 1] = { pad_cell(cells[4] or "-", title_w) }
      for j = via + 1, #cells do
        first[#first + 1] = { "  " }
        first[#first + 1] = { cells[j], styles.tag }
      end
      lines[#lines + 1] = first

      local second = { { indent .. "  " } }
      second[#second + 1] = { pad_cell(fit_cell(cells[3] or "-", model_w), model_w), styles.dim }
      if via >= 5 then
        for j = 5, via - 1 do
          second[#second + 1] = { "  " }
          second[#second + 1] = { cells[j], styles.dim }
        end
      end
      second[#second + 1] = { "  " }
      second[#second + 1] = { cells[via] or "via -", styles.dim }
      lines[#lines + 1] = second
    end
  end
  return lines
end

-- A notice renders one line in the status bar, so the list goes into a float
-- instead and the command waits in recv until the user dismisses it.
local function show_peers()
  local lines, err = peer_list_lines(current_session(), true)
  if not lines then
    maki.notify(err or "could not list peers", "error", { title = "peer" })
    return
  end
  local styled = styled_list_lines(lines)
  local width = 0
  for _, line in ipairs(styled) do
    local line_width = 0
    for _, span in ipairs(line) do
      line_width = line_width + maki.ui.display_width(span[1])
    end
    width = math.max(width, line_width)
  end
  local terminal = maki.ui.terminal_size()
  local cols = terminal.cols
  local page_size = math.max(1, terminal.rows - 6)
  local total = #styled
  local first = 1
  local function slice()
    local rows = {}
    local last = math.min(total, first + page_size - 1)
    for i = first, last do
      rows[#rows + 1] = styled[i]
    end
    return rows
  end
  local buf = maki.ui.buf({ scratch = true })
  buf:lines(slice())
  local win = maki.ui.open_win(buf, {
    title = " Peers ",
    title_pos = "center",
    width = math.min(width + PEER_WINDOW_MARGIN, PEER_WINDOW_MAX_WIDTH, cols - PEER_WINDOW_MARGIN),
    height = math.min(total, page_size) + 2,
    border = "rounded",
    focus = true,
    footer = { { "PgUp/PgDn", "scroll" }, { "Esc", "close" } },
  })
  while true do
    local ev = win:recv()
    if not ev or ev.type == "close" or (ev.type == "key" and ev.key == "<Esc>") then
      break
    end
    if ev.type == "key" then
      local step = 0
      if ev.key == "<PageDown>" then
        step = page_size
      elseif ev.key == "<PageUp>" then
        step = -page_size
      elseif ev.key == "<Down>" then
        step = 1
      elseif ev.key == "<Up>" then
        step = -1
      end
      if step ~= 0 then
        local limit = math.max(1, total - page_size + 1)
        local next = math.max(1, math.min(limit, first + step))
        if next ~= first then
          first = next
          buf:set_lines(slice())
        end
      end
    end
  end
  win:close()
end

local function peer_picker_items(peers, mine)
  local widths = abbreviate_ids(peers)
  local targets = {}
  local function rank(peer)
    if peer.status == "working" then
      return 0
    elseif peer.status == "needs_input" then
      return 1
    end
    return 2
  end
  for _, peer in ipairs(peers) do
    if peer.id ~= mine.id then
      targets[#targets + 1] = peer
    end
  end
  table.sort(targets, function(a, b)
    local ra, rb = rank(a), rank(b)
    if ra ~= rb then
      return ra < rb
    end
    return a.id < b.id
  end)
  local items = {}
  for _, peer in ipairs(targets) do
    local short = peer.id:sub(1, widths[peer.id] or #peer.id)
    items[#items + 1] = {
      id = peer.id,
      peer = peer,
      label = string.format("%s  %s  %s", short, peer.name or peer.id, float_title(peer) or "-"),
      detail = string.format("%s  %s  %s  %s", peer.status or "idle", host_of(peer), peer.model or "-", list_cwd(peer)),
    }
  end
  return items
end

local function pick_peer(self_session_id)
  local mine, self_err = ensure_session(self_session_id)
  if not mine then
    return nil, self_err
  end
  local peers, list_err = list_peers()
  if not peers then
    return nil, list_err
  end
  local items = peer_picker_items(peers, mine)
  if #items == 0 then
    return nil, "No other local peers are registered."
  end
  local active = 0
  for _, item in ipairs(items) do
    if item.peer.status ~= "idle" then
      active = active + 1
    end
  end
  local event = ListPicker.open(items, {
    title = string.format(" Peers (%d): %d active, %d idle ", #items, active, #items - active),
    key = function(item)
      return item.id
    end,
    footer = { { "Enter", "message" }, { "Esc", "cancel" } },
  })
  if not event or event.type ~= "choice" then
    return nil
  end
  return event.item.peer
end

local function compose_peer_message(peer)
  local input = TextInput.new()
  local buf = maki.ui.buf()
  local terminal = maki.ui.terminal_size()
  local cols = math.max(20, terminal.cols or 80)
  local width = math.min(PEER_WINDOW_MAX_WIDTH, cols - PEER_WINDOW_MARGIN)
  local win = maki.ui.open_win(buf, {
    title = " Message " .. (float_title(peer) or peer.name or peer.id) .. " ",
    width = width,
    height = 3,
    border = "rounded",
    focus = true,
    footer = { { "Enter", "send" }, { "Esc", "cancel" } },
  })
  local function draw()
    local rendered = input:render("❯ ", 2, math.max(1, win.width - 2))
    win:set_config({ height = math.max(1, #rendered.lines) + 2 })
    buf:set_lines(rendered.lines)
    win:set_cursor(rendered.cursor_row)
  end
  draw()
  while true do
    local ev = win:recv()
    if not ev or ev.type == "close" then
      win:close()
      return nil
    end
    if ev.type == "paste" then
      input:insert_text(ev.text)
      draw()
    elseif ev.type == "resize" then
      draw()
    elseif ev.type == "key" then
      if ev.key == "<Esc>" or ev.key == "<C-c>" then
        win:close()
        return nil
      elseif ev.key == "<CR>" then
        local body = input:value()
        win:close()
        return body
      else
        input:handle_key(ev.key)
        draw()
      end
    end
  end
end

local function open_peer_picker(self_session_id)
  local peer, pick_err = pick_peer(self_session_id)
  if not peer then
    if pick_err then
      maki.notify(pick_err, "info", { title = "peer" })
    end
    return
  end
  local body = compose_peer_message(peer)
  if not body then
    return
  end
  body = body:match("^%s*(.-)%s*$")
  if body == "" then
    maki.notify("A peer message needs a body.", "warn", { title = "peer" })
    return
  end
  local receipt, err = send_message(peer.id, body, { session = peer.session_id }, self_session_id)
  if not receipt then
    maki.notify("Could not send peer message: " .. (err or "unknown error"), "error", { title = "peer" })
    return
  end
  maki.notify("Queued peer message " .. receipt.id .. " for " .. receipt.peer_id .. ".", "info", { title = "peer" })
end

local function start_peer(launcher, prompt, model, self_session_id)
  if type(prompt) ~= "string" or prompt:match("^%s*$") then
    return nil, "a non-blank prompt is required"
  end
  if model ~= nil then
    if type(model) ~= "string" or model:match("^%s*$") then
      return nil, "model must be a non-blank provider/model-id spec"
    end
    local slug = model:match("^(%S+)/%S+$")
    if not slug then
      return nil, "model must look like provider/model-id, for example zai/glm-5.3-flash"
    end
    local info, info_err = maki.model.info(model)
    if not info then
      return nil, "model " .. model .. " did not resolve: " .. tostring(info_err)
    end
  end
  if launcher ~= "tmux" then
    return nil, "only the tmux launcher is available in this build"
  end
  local mine, self_err = ensure_session(self_session_id)
  if not mine then
    return nil, self_err
  end
  local suffix = mine.id:sub(1, 8)
  local name = "maki-peer-" .. suffix .. "-" .. tostring(os.time())
  local argv = { "tmux", "new-session", "-d", "-s", name, "maki" }
  if model then
    argv[#argv + 1] = "--model"
    argv[#argv + 1] = model
  end
  argv[#argv + 1] = prompt
  local ok, job, spawn_err = pcall(maki.fn.jobstart, argv, {
    scope = "plugin",
    name = "peer-spawn-" .. name,
    on_exit = function(_, code)
      if code ~= 0 then
        maki.notify("The tmux peer launcher exited with code " .. tostring(code) .. ".", "error", { title = "peer" })
      end
    end,
  })
  if not ok then
    return nil, tostring(job)
  end
  if not job then
    return nil, spawn_err or "the tmux launcher did not start"
  end
  return name, nil
end

maki.api.register_prompt_hint({
  slot = "tool_usage",
  content = "- Use peer_list to discover local peers and their working directories, peer_cwd for the directories alone as JSON, peer_send to send an observation, peer_broadcast to reach every peer, peer_spawn to start an independent tmux peer, optionally on a chosen model spec, and peer_set_wake_after to set how many unread peer messages wake this host's sessions.",
})

maki.api.register_tool({
  name = "peer_list",
  kind = "other",
  description = "List peer instances registered",
  schema = {
    type = "object",
    properties = {},
  },
  permission = "fs_read",
  permission_scopes = function()
    return { scopes = { "peer_list" }, force_prompt = false }
  end,
  handler = function(_, ctx)
    local output, err = peer_list_output(ctx and ctx:session_id())
    if not output then
      return { llm_output = err or "could not list peers", is_error = true }
    end
    return output
  end,
})

maki.api.register_tool({
  name = "peer_cwd",
  kind = "other",
  description = "Report the working directory of each live peer as a JSON object from full peer id to path, or null when a peer reports no directory.",
  schema = {
    type = "object",
    properties = {},
  },
  permission = "fs_read",
  permission_scopes = function()
    return { scopes = { "peer_cwd" }, force_prompt = false }
  end,
  handler = function(_, ctx)
    local output, err = peer_cwd_output(ctx and ctx:session_id())
    if not output then
      return { llm_output = err or "could not report peer directories", is_error = true }
    end
    return output
  end,
})

maki.api.register_tool({
  name = "peer_set_wake_after",
  kind = "other",
  description = "Set how many unread peer messages wake a session on this host: once more than count sit unread, the next one starts a turn. Omit count to read the current threshold, 0 turns it off. Only Maki receivers honour it; other hosts resume or attach mail on their own rules.",
  schema = {
    type = "object",
    properties = {
      count = { type = "integer", description = "Wake once more than this many peer messages are unread; 0 disables" },
    },
  },
  handler = function(input)
    local laid_out, layout_err = ensure_layout()
    if not laid_out then
      return { llm_output = tostring(layout_err), is_error = true }
    end
    local count = input.count
    if count == nil then
      local threshold = wake_after()
      return threshold and ("wake threshold: more than " .. threshold .. " unread peer messages")
        or "wake threshold: off (only messages that set wake wake a session)"
    end
    if count ~= math.floor(count) or count < 0 then
      return { llm_output = "count must be a whole number of messages, 0 or more", is_error = true }
    end
    local written, write_err = set_wake_after(count)
    if not written then
      return { llm_output = tostring(write_err), is_error = true }
    end
    return count > 0 and ("wake threshold set: sessions wake after more than " .. count .. " unread peer messages")
      or "wake threshold off: only messages that set wake wake a session"
  end,
})

maki.api.register_tool({
  name = "peer_send",
  kind = "other",
  description = "Send an observation or status to one named peer, on either host, and to that peer only. This is the default way to reach another agent: prefer it to a broadcast unless you really do mean everyone. Two agents working closely together use this.",
  schema = {
    type = "object",
    properties = {
      peer_id = {
        type = "string",
        description = "Target peer id, name, or any suffix or prefix of either",
        required = true,
      },
      message = { type = "string", description = "Observation to deliver", required = true },
      topic = { type = "string", description = "Short subject of the message, shown before the body" },
      session = { type = "string", description = "Optional target session id" },
      kind = { type = "string", description = "observation or status" },
      wake = {
        type = "boolean",
        description = "Ask the receiving host to start a turn for this note when its session is idle. Only some hosts can do this; elsewhere the note waits for the next turn.",
      },
    },
  },
  handler = function(input, ctx)
    local kind_err = check_kind(input.kind)
    if kind_err then
      return { llm_output = kind_err, is_error = true }
    end
    local receipt, err = send_message(input.peer_id, input.message, {
      session = input.session,
      kind = input.kind,
      topic = input.topic,
      wake = input.wake == true,
    }, ctx and ctx:session_id())
    if not receipt then
      return { llm_output = err or "peer message was rejected", is_error = true }
    end
    return string.format("Queued peer message %s for %s.", receipt.id, receipt.peer_id)
  end,
})

maki.api.register_tool({
  name = "peer_broadcast",
  kind = "other",
  description = "Send an observation to EVERY peer on this machine, whatever its host, including sessions belonging to other work and to other people. Each recipient gets it as a message in their own session, so it lands in context you do not control. Broadcast when the whole machine should know, such as a system wide action or a change other people depend on, and use same_dir_only to reach the team working in one directory. Two agents working closely together should use peer_send.",
  schema = {
    type = "object",
    properties = {
      message = { type = "string", description = "Observation to deliver", required = true },
      topic = { type = "string", description = "Short subject of the message, shown before the body" },
      session = { type = "string", description = "Optional target session id" },
      kind = { type = "string", description = "observation or status" },
      same_dir_only = { type = "boolean", description = "Only peers reporting the same working directory" },
      wake = {
        type = "boolean",
        description = "Ask the receiving host to start a turn for this note when its session is idle. Only some hosts can do this; elsewhere the note waits for the next turn.",
      },
    },
  },
  handler = function(input, ctx)
    local kind_err = check_kind(input.kind)
    if kind_err then
      return { llm_output = kind_err, is_error = true }
    end
    local queued, err = broadcast_message(input.message, {
      session = input.session,
      kind = input.kind,
      topic = input.topic,
      same_dir_only = input.same_dir_only,
      wake = input.wake == true,
    }, ctx and ctx:session_id())
    if not queued then
      return { llm_output = err or "peer broadcast failed", is_error = true }
    end
    return "Queued " .. tostring(queued) .. " peer messages."
  end,
})

maki.api.register_tool({
  name = "peer_spawn",
  kind = "execute",
  description = "Spawn an independent Maki peer in a detached tmux session, optionally on a chosen model. The new peer joins the peer list, so it receives broadcasts as well, and it can broadcast to the others.",
  schema = {
    type = "object",
    properties = {
      launcher = { type = "string", description = "Launcher to use, currently tmux" },
      model = { type = "string", description = "Model spec provider/model-id for the peer, e.g. zai/glm-5.3-flash" },
      prompt = { type = "string", description = "Initial task for the peer", required = true },
    },
  },
  permission = "run",
  permission_scopes = function(input)
    return { scopes = { input.launcher or "tmux" }, force_prompt = true }
  end,
  handler = function(input, ctx)
    local name, err = start_peer(input.launcher or "tmux", input.prompt, input.model, ctx and ctx:session_id())
    if not name then
      return { llm_output = err or "peer spawn failed", is_error = true }
    end
    local model_note = input.model and (" on " .. input.model) or ""
    return "Spawned tmux peer session " .. name .. model_note .. "; it will register shortly."
  end,
})

maki.api.register_command({
  name = "/peer",
  description = "Pick a live peer and send it a message, list peers, or manage peer messages. A broadcast from here reaches every peer on the machine, so prefer send to one named peer.",
  nargs = "*",
  handler = function(opts)
    local args = opts.args or ""
    local subcommand, rest = args:match("^(%S+)%s*(.*)$")
    if not subcommand then
      open_peer_picker(current_session())
      return
    end
    if subcommand == "list" then
      show_peers()
    elseif subcommand == "help" then
      maki.notify(
        "Usage: /peer [list|send <peer> <message>|spawn [--model <provider/model-id>] [tmux] <prompt>|wake [off|<count>]]",
        "info",
        { title = "peer" }
      )
    elseif subcommand == "send" then
      local peer, message = rest:match("^(%S+)%s+(.+)$")
      if not peer then
        maki.notify("Usage: /peer send <peer> <message>", "warn", { title = "peer" })
        return
      end
      local receipt, err = send_message(peer, message, {}, current_session())
      if not receipt then
        maki.notify("Could not send peer message: " .. (err or "unknown error"), "error", { title = "peer" })
        return
      end
      maki.notify("Queued peer message " .. receipt.id .. " for " .. receipt.peer_id .. ".", "info", { title = "peer" })
    elseif subcommand == "spawn" then
      local model, prompt = rest:match("^%-%-model%s+(%S+)%s*(.*)$")
      if not model then
        prompt = rest
      end
      local without_tmux = prompt:match("^tmux%s+(.+)$")
      if without_tmux then
        prompt = without_tmux
      end
      local name, err = start_peer("tmux", prompt, model, current_session())
      if not name then
        maki.notify("Could not spawn peer: " .. (err or "unknown error"), "error", { title = "peer" })
        return
      end
      local model_note = model and (" on " .. model) or ""
      maki.notify(
        "Spawned tmux peer session " .. name .. model_note .. "; it will register shortly.",
        "info",
        { title = "peer" }
      )
    elseif subcommand == "wake" then
      local arg = rest:match("^%s*(%S+)") or ""
      if arg == "" then
        local threshold = wake_after()
        maki.notify(
          threshold and ("This host's sessions wake after more than " .. threshold .. " unread peer messages.")
            or "No wake threshold: only messages that set wake wake a session.",
          "info",
          { title = "peer" }
        )
        return
      end
      local count = arg ~= "off" and tonumber(arg)
      if arg ~= "off" and (not count or count < 0 or count ~= math.floor(count)) then
        maki.notify("Usage: /peer wake [off|<count>]", "warn", { title = "peer" })
        return
      end
      count = arg == "off" and 0 or count
      local laid_out, layout_err = ensure_layout()
      if not laid_out then
        maki.notify("Could not set the wake threshold: " .. tostring(layout_err), "error", { title = "peer" })
        return
      end
      local written, write_err = set_wake_after(count)
      if not written then
        maki.notify("Could not set the wake threshold: " .. tostring(write_err), "error", { title = "peer" })
        return
      end
      maki.notify(
        count > 0 and ("This host's sessions now wake after more than " .. count .. " unread peer messages.")
          or "Wake threshold off: only messages that set wake wake a session.",
        "info",
        { title = "peer" }
      )
    else
      maki.notify(
        "Usage: /peer [list|send <peer> <message>|spawn [--model <provider/model-id>] [tmux] <prompt>|wake [off|<count>]]",
        "warn",
        { title = "peer" }
      )
    end
  end,
})

register_status_autocmds()
maki.defer_fn(poll, 0)
