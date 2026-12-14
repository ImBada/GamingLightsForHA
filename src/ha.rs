//! Home Assistant WebSocket client.
//!
//! One persistent connection: authenticates, subscribes to the light's state with
//! `subscribe_entities`, and streams `light.turn_on` calls handed over by the engine
//! (latest wins, rate limited, one call in flight). Restores the light when a session ends.

use std::collections::VecDeque;
use std::io::ErrorKind;
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

use crate::config::Config;
use crate::log;
use crate::mapper::LightTarget;
use crate::shared::{lock, ConnState, Shared};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);
const INFLIGHT_TIMEOUT: Duration = Duration::from_millis(1500);
const PING_EVERY: Duration = Duration::from_secs(20);
const PING_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the client sleeps between socket polls while a session runs / while idle.
const FAST_POLL: Duration = Duration::from_millis(25);
const IDLE_POLL: Duration = Duration::from_millis(500);
const QUIT_GRACE: Duration = Duration::from_secs(2);
/// After a restore, Zigbee needs a moment before HA shows the restored state.
const RESTORE_SETTLE: Duration = Duration::from_secs(3);

// ---------------------------------------------------------------------------------------------
// Address handling

#[derive(Debug, PartialEq)]
pub struct Endpoint {
    pub url: String,
    pub host: String,
    pub port: u16,
}

/// Turns what the user typed (`http://homeassistant.local:8123`, `https://x.duckdns.org`,
/// `192.168.0.10:8123`, ...) into the WebSocket API endpoint.
pub fn endpoint(base: &str) -> Result<Endpoint, String> {
    let s = base.trim();
    let (scheme, rest) = match s.split_once("://") {
        Some((scheme, rest)) => (Some(scheme.to_ascii_lowercase()), rest),
        None => (None, s),
    };
    let secure = match scheme.as_deref() {
        None | Some("http") | Some("ws") => false,
        Some("https") | Some("wss") => true,
        Some(other) => return Err(format!("지원하지 않는 주소 형식입니다: {other}://")),
    };
    let rest = rest.split(['?', '#']).next().unwrap_or("");
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    if authority.is_empty() {
        return Err("Home Assistant 주소를 입력하세요".into());
    }
    let scheme_port = if secure { 443 } else { 80 };
    let default_port = if scheme.is_none() { 8123 } else { scheme_port };
    let (host, port) = split_host_port(authority, default_port)?;

    let mut path = path.trim_end_matches('/').to_string();
    if !path.ends_with("/api/websocket") {
        path.push_str("/api/websocket");
    }
    let host_part = if host.contains(':') { format!("[{host}]") } else { host.clone() };
    let port_part = if port == scheme_port { String::new() } else { format!(":{port}") };
    let url = format!("{}://{host_part}{port_part}{path}", if secure { "wss" } else { "ws" });
    Ok(Endpoint { url, host, port })
}

fn split_host_port(authority: &str, default_port: u16) -> Result<(String, u16), String> {
    let parse_port = |p: &str| p.parse::<u16>().map_err(|_| format!("포트 번호가 올바르지 않습니다: {p}"));
    if let Some(rest) = authority.strip_prefix('[') {
        let end = rest.find(']').ok_or("IPv6 주소가 올바르지 않습니다")?;
        let port = match rest[end + 1..].strip_prefix(':') {
            Some(p) => parse_port(p)?,
            None => default_port,
        };
        return Ok((rest[..end].to_string(), port));
    }
    match authority.rsplit_once(':') {
        Some((h, p)) if !h.contains(':') => Ok((h.to_string(), parse_port(p)?)),
        _ => Ok((authority.to_string(), default_port)),
    }
}

// ---------------------------------------------------------------------------------------------
// Entity state (compressed `subscribe_entities` format)

#[derive(Clone, Debug, Default, PartialEq)]
pub struct EntityState {
    pub state: String,
    pub attrs: Map<String, Value>,
}

impl EntityState {
    fn from_compressed(v: &Value) -> Option<Self> {
        Some(Self {
            state: v.get("s")?.as_str()?.to_string(),
            attrs: v.get("a").and_then(Value::as_object).cloned().unwrap_or_default(),
        })
    }

    fn apply_diff(&mut self, diff: &Value) {
        if let Some(add) = diff.get("+") {
            if let Some(s) = add.get("s").and_then(Value::as_str) {
                self.state = s.to_string();
            }
            if let Some(attrs) = add.get("a").and_then(Value::as_object) {
                for (k, v) in attrs {
                    self.attrs.insert(k.clone(), v.clone());
                }
            }
        }
        if let Some(removed) = diff.get("-").and_then(|r| r.get("a")).and_then(Value::as_array) {
            for k in removed.iter().filter_map(Value::as_str) {
                self.attrs.remove(k);
            }
        }
    }

    pub fn is_on(&self) -> Option<bool> {
        match self.state.as_str() {
            "on" => Some(true),
            "off" => Some(false),
            _ => None,
        }
    }
}

/// Applies one `subscribe_entities` event to the tracked entity. Returns true if it concerned it.
fn apply_entity_event(entity: &mut Option<EntityState>, event: &Value, entity_id: &str) -> bool {
    let mut touched = false;
    if let Some(added) = event.get("a").and_then(|a| a.get(entity_id)) {
        *entity = EntityState::from_compressed(added);
        touched = true;
    }
    if let Some(diff) = event.get("c").and_then(|c| c.get(entity_id)) {
        if let Some(e) = entity.as_mut() {
            e.apply_diff(diff);
        }
        touched = true;
    }
    if let Some(removed) = event.get("r").and_then(Value::as_array) {
        if removed.iter().any(|r| r.as_str() == Some(entity_id)) {
            *entity = None;
            touched = true;
        }
    }
    touched
}

// ---------------------------------------------------------------------------------------------
// Service calls

fn secs(t: f32) -> Value {
    json!((t.max(0.0) * 100.0).round() / 100.0)
}

pub fn target_call(t: &LightTarget, transition: f32) -> (&'static str, Value) {
    let mut data = match *t {
        LightTarget::Color { rgb, brightness } => json!({ "rgb_color": rgb, "brightness": brightness }),
        LightTarget::White { kelvin, brightness } => json!({ "color_temp_kelvin": kelvin, "brightness": brightness }),
    };
    data["transition"] = secs(transition);
    ("turn_on", data)
}

/// The call that puts the light back the way `s` describes. `None` if the state is unknown.
pub fn restore_call(s: &EntityState, transition: f32) -> Option<(&'static str, Value)> {
    match s.state.as_str() {
        "off" => Some(("turn_off", json!({ "transition": secs(transition) }))),
        "on" => {
            let mut data = Map::new();
            data.insert("transition".into(), secs(transition));
            let pick = |key: &str| s.attrs.get(key).filter(|v| !v.is_null()).cloned();
            if let Some(b) = pick("brightness").filter(Value::is_number) {
                data.insert("brightness".into(), b);
            }
            match s.attrs.get("color_mode").and_then(Value::as_str).unwrap_or("") {
                "color_temp" => {
                    if let Some(k) = pick("color_temp_kelvin") {
                        data.insert("color_temp_kelvin".into(), k);
                    }
                }
                "xy" | "hs" | "rgb" | "rgbw" | "rgbww" => {
                    if let Some((key, v)) = ["xy_color", "hs_color", "rgb_color"]
                        .into_iter()
                        .find_map(|k| pick(k).map(|v| (k, v)))
                    {
                        data.insert(key.into(), v);
                    }
                }
                // "unknown"/null: Z2M had not reported yet. Brightness alone is still worth restoring.
                _ => {}
            }
            Some(("turn_on", Value::Object(data)))
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------------------------
// Controller: decides what to send. Pure logic, independent of the socket.

#[derive(Clone, Copy, Debug)]
pub struct TickCfg {
    pub min_interval: Duration,
    pub transition: f32,
    pub restore_on_stop: bool,
    pub pause_on_external_off: bool,
}

impl TickCfg {
    pub fn from_config(cfg: &Config) -> Self {
        Self {
            min_interval: Duration::from_secs_f32(1.0 / cfg.max_rate_hz.max(1) as f32),
            transition: cfg.transition_secs(),
            restore_on_stop: cfg.restore_on_stop,
            pause_on_external_off: cfg.pause_on_external_off,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CallKind {
    Target(LightTarget),
    Restore,
    ForceOff,
}

#[derive(Debug)]
pub struct Call {
    pub service: &'static str,
    pub data: Value,
    pub kind: CallKind,
}

#[derive(Default)]
pub struct Controller {
    pub entity: Option<EntityState>,
    session: Option<u64>,
    /// Light state from before the session, for restoring.
    snapshot: Option<EntityState>,
    /// A restore that is due but has not been sent yet.
    pending_restore: Option<EntityState>,
    /// The last restore sent, while HA may still be catching up with it.
    restored: Option<(EntityState, Instant)>,
    /// State changes before this instant are our own restore settling, not somebody else.
    quiet_until: Option<Instant>,
    external_off: bool,
    sent_any: bool,
    last_sent: Option<(LightTarget, Instant)>,
    inflight: Option<(u64, Instant)>,
    sends: VecDeque<Instant>,
}

impl Controller {
    pub fn in_session(&self) -> bool {
        self.session.is_some()
    }

    pub fn last_sent(&self) -> Option<LightTarget> {
        self.last_sent.map(|(t, _)| t)
    }

    /// Nothing left to wait for (used when quitting).
    pub fn idle(&self, now: Instant) -> bool {
        self.session.is_none()
            && self.pending_restore.is_none()
            && self.inflight.is_none_or(|(_, t)| now.duration_since(t) >= INFLIGHT_TIMEOUT)
    }

    pub fn tick(&mut self, session: Option<u64>, target: Option<LightTarget>, cfg: &TickCfg, now: Instant) -> Vec<Call> {
        let mut calls = Vec::new();
        if self.session != session {
            if self.session.is_some() {
                let snapshot = self.snapshot.take();
                if !self.external_off && cfg.restore_on_stop && self.sent_any {
                    self.pending_restore = snapshot;
                }
                self.external_off = false;
                self.sent_any = false;
                self.last_sent = None;
            }
            if session.is_some() {
                // If the previous restore never went out, the light still shows our colors:
                // keep the original state rather than the current one, and restore it later.
                let recent_restore = self.restored.take().filter(|(_, t)| now.duration_since(*t) < RESTORE_SETTLE);
                match (self.pending_restore.take(), recent_restore) {
                    (Some(original), _) => {
                        self.snapshot = Some(original);
                        self.sent_any = true;
                    }
                    (None, Some((original, sent_at))) => {
                        self.snapshot = Some(original);
                        self.sent_any = true;
                        self.quiet_until = Some(sent_at + RESTORE_SETTLE);
                    }
                    (None, None) => self.snapshot = self.entity.clone(),
                }
            }
            self.session = session;
        }

        if self.session.is_none() {
            if let Some(snapshot) = self.pending_restore.take() {
                if let Some((service, data)) = restore_call(&snapshot, cfg.transition.max(0.5)) {
                    calls.push(Call { service, data, kind: CallKind::Restore });
                    self.restored = Some((snapshot, now));
                }
            }
            return calls;
        }
        if self.external_off {
            return calls;
        }
        let Some(target) = target else { return calls };
        if self.inflight.is_some_and(|(_, t)| now.duration_since(t) < INFLIGHT_TIMEOUT) {
            return calls;
        }
        if let Some((last, t)) = self.last_sent {
            if now.duration_since(t) < cfg.min_interval || !last.differs_noticeably(&target) {
                return calls;
            }
        }
        let (service, data) = target_call(&target, cfg.transition);
        calls.push(Call { service, data, kind: CallKind::Target(target) });
        calls
    }

    pub fn on_sent(&mut self, id: u64, kind: &CallKind, now: Instant) {
        match *kind {
            CallKind::Target(t) => {
                self.last_sent = Some((t, now));
                self.inflight = Some((id, now));
                self.sent_any = true;
                self.sends.push_back(now);
            }
            CallKind::Restore => self.inflight = Some((id, now)),
            CallKind::ForceOff => {}
        }
    }

    pub fn on_result(&mut self, id: u64) {
        if self.inflight.is_some_and(|(i, _)| i == id) {
            self.inflight = None;
        }
    }

    /// Tracks a new entity state. Returns true when it means "somebody else switched the light
    /// off during the session" and the session should pause.
    pub fn on_entity(&mut self, new: Option<EntityState>, cfg: &TickCfg, now: Instant) -> bool {
        let was_on = self.entity.as_ref().and_then(EntityState::is_on);
        let now_on = new.as_ref().and_then(EntityState::is_on);
        self.entity = new;
        if self.session.is_some()
            && !self.external_off
            && cfg.pause_on_external_off
            && self.quiet_until.is_none_or(|t| now >= t)
            && was_on == Some(true)
            && now_on == Some(false)
        {
            self.external_off = true;
            return true;
        }
        false
    }

    /// Commands per second over the last two seconds.
    pub fn send_rate(&mut self, now: Instant) -> f32 {
        while self.sends.front().is_some_and(|t| now.duration_since(*t) > Duration::from_secs(2)) {
            self.sends.pop_front();
        }
        self.sends.len() as f32 / 2.0
    }
}

// ---------------------------------------------------------------------------------------------
// Connection

type Socket = WebSocket<MaybeTlsStream<TcpStream>>;

enum OpenError {
    Auth(String),
    Other(String),
}

struct Connection {
    ws: Socket,
    next_id: u64,
}

/// Result of a non-blocking read.
enum Incoming {
    Json(Value),
    /// A control frame or something that is not JSON: keep reading.
    Other,
    /// Nothing more to read right now.
    Empty,
}

impl Connection {
    /// Connects and authenticates. Returns the connection and the HA version.
    fn open(cfg: &Config) -> Result<(Self, String), OpenError> {
        use OpenError::Other;
        let ep = endpoint(&cfg.ha_url).map_err(Other)?;
        let addrs: Vec<_> = (ep.host.as_str(), ep.port)
            .to_socket_addrs()
            .map_err(|e| Other(format!("{} 주소를 찾을 수 없습니다 ({e})", ep.host)))?
            .collect();
        let mut last_err = String::from("주소 없음");
        let stream = addrs
            .iter()
            .find_map(|a| TcpStream::connect_timeout(a, CONNECT_TIMEOUT).map_err(|e| last_err = e.to_string()).ok())
            .ok_or_else(|| Other(format!("{}:{}에 연결할 수 없습니다 ({last_err})", ep.host, ep.port)))?;
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(REPLY_TIMEOUT));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

        let (ws, _) = tungstenite::client_tls_with_config(ep.url.as_str(), stream, None, None)
            .map_err(|e| Other(format!("WebSocket 연결 실패: {e}")))?;
        let mut conn = Connection { ws, next_id: 1 };

        let hello = conn.read_reply().map_err(Other)?;
        if hello["type"] != "auth_required" {
            return Err(Other("Home Assistant 응답이 아닙니다".into()));
        }
        let version = hello["ha_version"].as_str().unwrap_or("?").to_string();
        conn.send(&json!({ "type": "auth", "access_token": cfg.token.trim() })).map_err(Other)?;
        let reply = conn.read_reply().map_err(Other)?;
        match reply["type"].as_str() {
            Some("auth_ok") => {
                // From here on the socket is polled without blocking. Receive timeouts are not
                // used for polling: on Windows a timed-out receive may lose data.
                if let Some(tcp) = conn.tcp() {
                    tcp.set_nonblocking(true).map_err(|e| Other(format!("소켓 설정 실패: {e}")))?;
                }
                Ok((conn, version))
            }
            Some("auth_invalid") => Err(OpenError::Auth(reply["message"].as_str().unwrap_or("").to_string())),
            _ => Err(Other("예상하지 못한 인증 응답".into())),
        }
    }

    fn tcp(&self) -> Option<&TcpStream> {
        match self.ws.get_ref() {
            MaybeTlsStream::Plain(s) => Some(s),
            MaybeTlsStream::NativeTls(s) => Some(s.get_ref()),
            _ => None,
        }
    }

    fn send(&mut self, v: &Value) -> Result<(), String> {
        match self.ws.send(Message::text(v.to_string())) {
            // Queued inside tungstenite; `flush` sends it later.
            Err(tungstenite::Error::Io(e)) if e.kind() == ErrorKind::WouldBlock => Ok(()),
            r => r.map_err(|e| format!("전송 실패: {e}")),
        }
    }

    fn flush(&mut self) -> Result<(), String> {
        match self.ws.flush() {
            Err(tungstenite::Error::Io(e)) if e.kind() == ErrorKind::WouldBlock => Ok(()),
            r => r.map_err(|e| format!("전송 실패: {e}")),
        }
    }

    fn request(&mut self, mut v: Value) -> Result<u64, String> {
        let id = self.next_id;
        self.next_id += 1;
        v["id"] = json!(id);
        self.send(&v)?;
        Ok(id)
    }

    fn call_service(&mut self, entity_id: &str, service: &str, data: Value) -> Result<u64, String> {
        self.request(json!({
            "type": "call_service",
            "domain": "light",
            "service": service,
            "target": { "entity_id": entity_id },
            "service_data": data,
        }))
    }

    /// Reads one message. Never waits once the socket is non-blocking.
    fn read(&mut self) -> Result<Incoming, String> {
        match self.ws.read() {
            Ok(Message::Text(text)) => Ok(serde_json::from_str(text.as_str()).map_or(Incoming::Other, Incoming::Json)),
            Ok(Message::Close(_)) => Err("Home Assistant가 연결을 닫았습니다".into()),
            Ok(_) => Ok(Incoming::Other),
            Err(tungstenite::Error::Io(e)) if e.kind() == ErrorKind::WouldBlock => Ok(Incoming::Empty),
            Err(e) => Err(format!("연결 끊김: {e}")),
        }
    }

    /// Blocking read used during authentication (the socket still has a receive timeout then;
    /// a timeout aborts the connection attempt, so nothing is lost by it).
    fn read_reply(&mut self) -> Result<Value, String> {
        let deadline = Instant::now() + REPLY_TIMEOUT;
        while Instant::now() < deadline {
            match self.ws.read() {
                Ok(Message::Text(text)) => {
                    if let Ok(v) = serde_json::from_str(text.as_str()) {
                        return Ok(v);
                    }
                }
                Ok(Message::Close(_)) => return Err("Home Assistant가 연결을 닫았습니다".into()),
                Ok(_) => {}
                Err(tungstenite::Error::Io(e)) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => break,
                Err(e) => return Err(format!("연결 끊김: {e}")),
            }
        }
        Err("Home Assistant 응답 시간 초과".into())
    }

    fn close(mut self) {
        let _ = self.ws.close(None);
        let _ = self.ws.flush();
    }
}

// ---------------------------------------------------------------------------------------------
// Thread

enum End {
    Quit,
    Reconfigure,
    Lost(String),
}

pub fn run(shared: Arc<Shared>) {
    let mut ctrl = Controller::default();
    let mut backoff = Duration::from_secs(1);
    while !shared.quitting() {
        let cfg = shared.config();
        let rev = shared.conn_rev.load(Ordering::SeqCst);
        if cfg.token.trim().is_empty() || cfg.entity_id.trim().is_empty() {
            shared.update_status(|s| s.conn = ConnState::NotConfigured);
            shared.ha_signal.wait(Duration::from_secs(5));
            continue;
        }
        shared.update_status(|s| s.conn = ConnState::Connecting);
        let wait = match Connection::open(&cfg) {
            Ok((conn, version)) => {
                log!("Home Assistant {version}에 연결됨 ({})", cfg.ha_url);
                shared.update_status(|s| s.ha_version = version);
                backoff = Duration::from_secs(1);
                match serve(&shared, &mut ctrl, conn, rev, cfg.entity_id.trim()) {
                    End::Quit => break,
                    End::Reconfigure => continue,
                    End::Lost(e) => {
                        log!("Home Assistant 연결 끊김: {e}");
                        shared.update_status(|s| s.conn = ConnState::Error(e));
                        backoff
                    }
                }
            }
            Err(OpenError::Auth(e)) => {
                log!("Home Assistant 인증 실패: {e}");
                shared.update_status(|s| s.conn = ConnState::AuthFailed);
                Duration::from_secs(60)
            }
            Err(OpenError::Other(e)) => {
                log!("Home Assistant 연결 실패: {e}");
                shared.update_status(|s| s.conn = ConnState::Error(e));
                backoff
            }
        };
        backoff = (backoff * 2).min(Duration::from_secs(30));
        let deadline = Instant::now() + wait;
        while !shared.quitting() && shared.conn_rev.load(Ordering::SeqCst) == rev {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            shared.ha_signal.wait(left);
        }
    }
    shared.ha_done.store(true, Ordering::SeqCst);
}

fn error_message(msg: &Value) -> String {
    msg["error"]["message"].as_str().unwrap_or("알 수 없는 오류").to_string()
}

fn serve(shared: &Shared, ctrl: &mut Controller, mut conn: Connection, rev: u64, entity_id: &str) -> End {
    let sub_id = match conn.request(json!({ "type": "subscribe_entities", "entity_ids": [entity_id] })) {
        Ok(id) => id,
        Err(e) => return End::Lost(e),
    };
    let mut subscribed = false;
    let mut cfg_rev = u64::MAX;
    let mut tcfg = TickCfg::from_config(&shared.config());
    let mut last_ping = Instant::now();
    let mut ping: Option<(u64, Instant)> = None;
    let mut quit_since: Option<Instant> = None;

    loop {
        let now = Instant::now();
        if shared.conn_rev.load(Ordering::SeqCst) != rev {
            conn.close();
            return End::Reconfigure;
        }
        let r = shared.config_rev.load(Ordering::SeqCst);
        if r != cfg_rev {
            cfg_rev = r;
            tcfg = TickCfg::from_config(&shared.config());
        }

        if subscribed {
            let (session, target) = {
                let c = lock(&shared.ctl);
                (c.session, c.target)
            };
            for call in ctrl.tick(session, target, &tcfg, now) {
                match conn.call_service(entity_id, call.service, call.data) {
                    Ok(id) => ctrl.on_sent(id, &call.kind, now),
                    Err(e) => return End::Lost(e),
                }
                if call.kind == CallKind::Restore {
                    log!("세션 종료: 조명 상태 복원");
                }
            }
            let (last, rate) = (ctrl.last_sent(), ctrl.send_rate(now));
            shared.update_status(|s| {
                if last.is_some() {
                    s.last_sent = last;
                }
                s.send_rate = rate;
            });
        }

        if shared.quitting() {
            let since = *quit_since.get_or_insert(now);
            let engine_done = shared.engine_done.load(Ordering::SeqCst);
            if (engine_done && (!subscribed || ctrl.idle(now))) || now.duration_since(since) > QUIT_GRACE {
                conn.close();
                return End::Quit;
            }
        }

        if ping.is_some_and(|(_, t)| now.duration_since(t) > PING_TIMEOUT) {
            return End::Lost("Home Assistant 응답 없음".into());
        }
        if ping.is_none() && now.duration_since(last_ping) > PING_EVERY {
            match conn.request(json!({ "type": "ping" })) {
                Ok(id) => ping = Some((id, now)),
                Err(e) => return End::Lost(e),
            }
            last_ping = now;
        }

        if let Err(e) = conn.flush() {
            return End::Lost(e);
        }

        // Drain everything that has arrived, then sleep until the next poll (or a wake-up).
        let mut received = false;
        loop {
            let msg = match conn.read() {
                Ok(Incoming::Json(m)) => m,
                Ok(Incoming::Other) => continue,
                Ok(Incoming::Empty) => break,
                Err(e) => return End::Lost(e),
            };
            received = true;
            let msgs = match msg {
                Value::Array(v) => v,
                v => vec![v],
            };
            for m in msgs {
                let id = m["id"].as_u64();
                match m["type"].as_str() {
                    Some("pong") => {
                        if ping.is_some_and(|(p, _)| Some(p) == id) {
                            ping = None;
                        }
                    }
                    Some("result") if id == Some(sub_id) => {
                        if m["success"] != true {
                            return End::Lost(format!("상태 구독 실패: {}", error_message(&m)));
                        }
                    }
                    Some("result") => {
                        if let Some(id) = id {
                            ctrl.on_result(id);
                        }
                        if m["success"] == true {
                            shared.update_status(|s| s.service_error = None);
                        } else {
                            let e = error_message(&m);
                            log!("light 서비스 호출 실패: {e}");
                            shared.update_status(|s| s.service_error = Some(e));
                        }
                    }
                    Some("event") if id == Some(sub_id) => {
                        let mut entity = ctrl.entity.clone();
                        if !apply_entity_event(&mut entity, &m["event"], entity_id) && subscribed {
                            continue;
                        }
                        let first = !subscribed;
                        subscribed = true;
                        let external_off = if first {
                            ctrl.entity = entity.clone();
                            false
                        } else {
                            ctrl.on_entity(entity.clone(), &tcfg, Instant::now())
                        };
                        if external_off {
                            log!("조명이 다른 곳에서 꺼져 연동을 일시정지합니다");
                            lock(&shared.ctl).external_off = true;
                            shared.engine_signal.notify();
                            // A command of ours may still be on its way and switch it back on; make sure it stays off.
                            let call = Call { service: "turn_off", data: json!({}), kind: CallKind::ForceOff };
                            if let Err(e) = conn.call_service(entity_id, call.service, call.data) {
                                return End::Lost(e);
                            }
                        }
                        let found = entity.is_some();
                        let light_on = entity.as_ref().and_then(EntityState::is_on);
                        shared.update_status(|s| {
                            s.conn = if found { ConnState::Connected } else { ConnState::EntityMissing };
                            s.light_on = light_on;
                        });
                        if first {
                            shared.engine_signal.notify();
                        }
                    }
                    _ => {}
                }
            }
        }
        if !received {
            let busy = ctrl.in_session() || shared.quitting() || !subscribed;
            shared.ha_signal.wait(if busy { FAST_POLL } else { IDLE_POLL });
        }
    }
}

// ---------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoints() {
        let e = endpoint("http://homeassistant.local:8123").unwrap();
        assert_eq!(e.url, "ws://homeassistant.local:8123/api/websocket");
        assert_eq!((e.host.as_str(), e.port), ("homeassistant.local", 8123));
        assert_eq!(endpoint("https://teoritta.duckdns.org/").unwrap().url, "wss://teoritta.duckdns.org/api/websocket");
        assert_eq!(endpoint("https://teoritta.duckdns.org").unwrap().port, 443);
        assert_eq!(endpoint("192.168.0.5").unwrap().url, "ws://192.168.0.5:8123/api/websocket");
        assert_eq!(endpoint("ws://h:8123/api/websocket").unwrap().url, "ws://h:8123/api/websocket");
        assert_eq!(endpoint("http://[fe80::1]:8123").unwrap().url, "ws://[fe80::1]:8123/api/websocket");
        assert!(endpoint("ftp://x").is_err());
        assert!(endpoint("  ").is_err());
        assert!(endpoint("http://h:99999").is_err());
    }

    fn state(v: Value) -> EntityState {
        EntityState::from_compressed(&v).unwrap()
    }

    #[test]
    fn compressed_diffs() {
        let mut e = Some(state(json!({"s": "on", "a": {"brightness": 64, "color_mode": "color_temp", "effect": null}})));
        assert!(apply_entity_event(
            &mut e,
            &json!({"c": {"light.x": {"+": {"s": "off", "a": {"brightness": null}}, "-": {"a": ["effect"]}}}}),
            "light.x"
        ));
        let e2 = e.clone().unwrap();
        assert_eq!(e2.state, "off");
        assert_eq!(e2.attrs["brightness"], Value::Null);
        assert!(!e2.attrs.contains_key("effect"));
        assert!(!apply_entity_event(&mut e, &json!({"c": {"light.other": {"+": {"s": "on"}}}}), "light.x"));
        assert!(apply_entity_event(&mut e, &json!({"r": ["light.x"]}), "light.x"));
        assert!(e.is_none());
    }

    #[test]
    fn restore_calls() {
        let ct = state(json!({"s": "on", "a": {"brightness": 64, "color_mode": "color_temp", "color_temp_kelvin": 2702, "xy_color": [0.5, 0.4]}}));
        let (svc, data) = restore_call(&ct, 1.0).unwrap();
        assert_eq!(svc, "turn_on");
        assert_eq!(data, json!({"transition": 1.0, "brightness": 64, "color_temp_kelvin": 2702}));

        let xy = state(json!({"s": "on", "a": {"brightness": 200, "color_mode": "xy", "xy_color": [0.6, 0.3], "hs_color": [0, 100]}}));
        assert_eq!(restore_call(&xy, 0.5).unwrap().1, json!({"transition": 0.5, "brightness": 200, "xy_color": [0.6, 0.3]}));

        let unknown = state(json!({"s": "on", "a": {"brightness": null, "color_mode": null}}));
        assert_eq!(restore_call(&unknown, 0.5).unwrap().1, json!({"transition": 0.5}));

        assert_eq!(restore_call(&state(json!({"s": "off", "a": {}})), 0.5).unwrap().0, "turn_off");
        assert!(restore_call(&state(json!({"s": "unavailable", "a": {}})), 0.5).is_none());
    }

    fn tcfg() -> TickCfg {
        TickCfg { min_interval: Duration::from_millis(250), transition: 0.3, restore_on_stop: true, pause_on_external_off: true }
    }

    const RED: LightTarget = LightTarget::Color { rgb: [255, 0, 0], brightness: 128 };
    const BLUE: LightTarget = LightTarget::Color { rgb: [0, 0, 255], brightness: 128 };

    #[test]
    fn rate_limit_inflight_and_dedupe() {
        let t0 = Instant::now();
        let mut c = Controller { entity: Some(state(json!({"s": "on", "a": {}}))), ..Default::default() };
        let cfg = tcfg();
        let calls = c.tick(Some(1), Some(RED), &cfg, t0);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].data["rgb_color"], json!([255, 0, 0]));
        c.on_sent(10, &calls[0].kind, t0);
        // In flight and too soon.
        assert!(c.tick(Some(1), Some(BLUE), &cfg, t0 + Duration::from_millis(100)).is_empty());
        c.on_result(10);
        assert!(c.tick(Some(1), Some(BLUE), &cfg, t0 + Duration::from_millis(200)).is_empty());
        let calls = c.tick(Some(1), Some(BLUE), &cfg, t0 + Duration::from_millis(260));
        assert_eq!(calls.len(), 1);
        c.on_sent(11, &calls[0].kind, t0 + Duration::from_millis(260));
        c.on_result(11);
        // Same color again: nothing to do.
        assert!(c.tick(Some(1), Some(BLUE), &cfg, t0 + Duration::from_secs(2)).is_empty());
        // Lost result: retried after the in-flight timeout.
        let calls = c.tick(Some(1), Some(RED), &cfg, t0 + Duration::from_secs(3));
        c.on_sent(12, &calls[0].kind, t0 + Duration::from_secs(3));
        assert!(c.tick(Some(1), Some(BLUE), &cfg, t0 + Duration::from_secs(4)).is_empty());
        assert_eq!(c.tick(Some(1), Some(BLUE), &cfg, t0 + Duration::from_secs(5)).len(), 1);
    }

    #[test]
    fn session_end_restores_original_state() {
        let t0 = Instant::now();
        let original = state(json!({"s": "on", "a": {"brightness": 64, "color_mode": "color_temp", "color_temp_kelvin": 2702}}));
        let mut c = Controller { entity: Some(original), ..Default::default() };
        let cfg = tcfg();
        let calls = c.tick(Some(1), Some(RED), &cfg, t0);
        c.on_sent(1, &calls[0].kind, t0);
        c.on_result(1);
        c.on_entity(Some(state(json!({"s": "on", "a": {"brightness": 128, "color_mode": "xy"}}))), &cfg, t0);
        let calls = c.tick(None, None, &cfg, t0 + Duration::from_secs(1));
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].kind, CallKind::Restore);
        assert_eq!(calls[0].data["color_temp_kelvin"], 2702);
        assert!(c.tick(None, None, &cfg, t0 + Duration::from_secs(2)).is_empty());
    }

    #[test]
    fn no_restore_when_disabled_or_nothing_sent() {
        let t0 = Instant::now();
        let mut c = Controller { entity: Some(state(json!({"s": "off", "a": {}}))), ..Default::default() };
        assert!(c.tick(Some(1), None, &tcfg(), t0).is_empty());
        assert!(c.tick(None, None, &tcfg(), t0).is_empty());

        let cfg = TickCfg { restore_on_stop: false, ..tcfg() };
        let calls = c.tick(Some(2), Some(RED), &cfg, t0);
        c.on_sent(1, &calls[0].kind, t0);
        assert!(c.tick(None, None, &cfg, t0).is_empty());
    }

    #[test]
    fn external_off_pauses_and_skips_restore() {
        let t0 = Instant::now();
        let mut c = Controller { entity: Some(state(json!({"s": "off", "a": {}}))), ..Default::default() };
        let cfg = tcfg();
        let calls = c.tick(Some(1), Some(RED), &cfg, t0);
        c.on_sent(1, &calls[0].kind, t0);
        c.on_result(1);
        assert!(!c.on_entity(Some(state(json!({"s": "on", "a": {}}))), &cfg, t0));
        assert!(c.on_entity(Some(state(json!({"s": "off", "a": {}}))), &cfg, t0));
        assert!(c.tick(Some(1), Some(BLUE), &cfg, t0 + Duration::from_secs(1)).is_empty());
        assert!(c.tick(None, None, &cfg, t0 + Duration::from_secs(2)).is_empty());
    }

    #[test]
    fn restart_before_restore_keeps_original_snapshot() {
        let t0 = Instant::now();
        let original = state(json!({"s": "on", "a": {"brightness": 64, "color_mode": "color_temp", "color_temp_kelvin": 2702}}));
        let mut c = Controller { entity: Some(original), ..Default::default() };
        let cfg = tcfg();
        let calls = c.tick(Some(1), Some(RED), &cfg, t0);
        c.on_sent(1, &calls[0].kind, t0);
        c.on_result(1);
        c.on_entity(Some(state(json!({"s": "on", "a": {"color_mode": "xy"}}))), &cfg, t0);
        // Session 1 ends and session 2 starts before the next tick could send the restore.
        assert!(c.tick(Some(2), Some(BLUE), &cfg, t0 + Duration::from_secs(1)).len() == 1);
        let calls = c.tick(None, None, &cfg, t0 + Duration::from_secs(2));
        assert_eq!(calls[0].data["color_temp_kelvin"], 2702);
    }

    #[test]
    fn quick_restart_after_restore_is_not_an_external_off() {
        let t0 = Instant::now();
        let mut c = Controller { entity: Some(state(json!({"s": "off", "a": {}}))), ..Default::default() };
        let cfg = tcfg();
        let calls = c.tick(Some(1), Some(RED), &cfg, t0);
        c.on_sent(1, &calls[0].kind, t0);
        c.on_result(1);
        c.on_entity(Some(state(json!({"s": "on", "a": {}}))), &cfg, t0);
        // Session ends: restore = turn_off. A new session starts before HA reports "off".
        let t1 = t0 + Duration::from_secs(5);
        let calls = c.tick(None, None, &cfg, t1);
        assert_eq!(calls[0].service, "turn_off");
        c.on_sent(2, &calls[0].kind, t1);
        c.on_result(2);
        let t2 = t1 + Duration::from_millis(500);
        assert_eq!(c.tick(Some(2), Some(BLUE), &cfg, t2).len(), 1);
        // Our own turn_off lands now: not a reason to pause.
        assert!(!c.on_entity(Some(state(json!({"s": "off", "a": {}}))), &cfg, t2 + Duration::from_millis(200)));
        // And the original state (off) is still what gets restored at the end.
        let calls = c.tick(None, None, &cfg, t2 + Duration::from_secs(10));
        assert_eq!(calls[0].service, "turn_off");
    }

    // -- End-to-end against a fake Home Assistant ---------------------------------------------

    use std::net::TcpListener;
    use std::sync::mpsc;

    use crate::shared::EngineState;

    struct FakeHa {
        received: mpsc::Receiver<Value>,
        push: mpsc::Sender<Value>,
        port: u16,
    }

    fn fake_ha(token: &'static str) -> FakeHa {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (rx_tx, received) = mpsc::channel();
        let (push, push_rx) = mpsc::channel::<Value>();
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_millis(10))).unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            let send = |ws: &mut WebSocket<TcpStream>, v: Value| ws.send(Message::text(v.to_string())).unwrap();
            send(&mut ws, json!({"type": "auth_required", "ha_version": "2026.12.2"}));
            loop {
                while let Ok(v) = push_rx.try_recv() {
                    send(&mut ws, v);
                }
                let msg = match ws.read() {
                    Ok(Message::Text(t)) => serde_json::from_str::<Value>(t.as_str()).unwrap(),
                    Ok(Message::Close(_)) | Err(tungstenite::Error::ConnectionClosed) => return,
                    Ok(_) => continue,
                    Err(tungstenite::Error::Io(e)) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => continue,
                    Err(_) => return,
                };
                match msg["type"].as_str().unwrap() {
                    "auth" => {
                        let ok = msg["access_token"] == token;
                        send(&mut ws, json!({"type": if ok { "auth_ok" } else { "auth_invalid" }, "message": "bad"}));
                    }
                    "subscribe_entities" => {
                        let id = msg["id"].clone();
                        send(&mut ws, json!({"id": id, "type": "result", "success": true, "result": null}));
                        send(&mut ws, json!({"id": id, "type": "event", "event": {"a": {"light.test": {
                            "s": "on", "a": {"brightness": 64, "color_mode": "color_temp", "color_temp_kelvin": 2702}, "c": "x", "lc": 1.0}}}}));
                    }
                    "call_service" | "ping" => {
                        let t = if msg["type"] == "ping" { "pong" } else { "result" };
                        send(&mut ws, json!({"id": msg["id"], "type": t, "success": true, "result": {}}));
                    }
                    _ => {}
                }
                rx_tx.send(msg).unwrap();
            }
        });
        FakeHa { received, push, port }
    }

    fn wait_for(rx: &mpsc::Receiver<Value>, what: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let v = rx.recv_timeout(left).expect("timed out waiting for message");
            if what(&v) {
                return v;
            }
        }
    }

    fn wait_status(shared: &Shared, what: impl Fn(&crate::shared::Status) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !what(&shared.status()) {
            assert!(Instant::now() < deadline, "status never matched: {:?}", shared.status());
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn shared_for(port: u16, token: &str) -> Arc<Shared> {
        let cfg = Config {
            ha_url: format!("http://127.0.0.1:{port}"),
            token: token.into(),
            entity_id: "light.test".into(),
            ..Config::default()
        };
        Arc::new(Shared::new(cfg))
    }

    #[test]
    fn end_to_end_session() {
        let ha = fake_ha("tok");
        let shared = shared_for(ha.port, "tok");
        let worker = {
            let s = shared.clone();
            std::thread::spawn(move || run(s))
        };
        wait_for(&ha.received, |m| m["type"] == "subscribe_entities");
        wait_status(&shared, |s| s.conn == ConnState::Connected && s.light_on == Some(true));
        assert_eq!(shared.status().ha_version, "2026.12.2");

        // Session with two colors.
        {
            let mut c = lock(&shared.ctl);
            c.session = Some(1);
            c.target = Some(RED);
        }
        let m = wait_for(&ha.received, |m| m["type"] == "call_service");
        assert_eq!(m["service"], "turn_on");
        assert_eq!(m["target"]["entity_id"], "light.test");
        assert_eq!(m["service_data"]["rgb_color"], json!([255, 0, 0]));
        lock(&shared.ctl).target = Some(BLUE);
        let m = wait_for(&ha.received, |m| m["type"] == "call_service");
        assert_eq!(m["service_data"]["rgb_color"], json!([0, 0, 255]));

        // End of session restores the color temperature the light had before.
        {
            let mut c = lock(&shared.ctl);
            c.session = None;
            c.target = None;
        }
        let m = wait_for(&ha.received, |m| m["type"] == "call_service");
        assert_eq!(m["service_data"]["color_temp_kelvin"], 2702);
        assert_eq!(m["service_data"]["brightness"], 64);

        // A second session, then somebody switches the light off from elsewhere.
        {
            let mut c = lock(&shared.ctl);
            c.session = Some(2);
            c.target = Some(RED);
        }
        wait_for(&ha.received, |m| m["type"] == "call_service" && m["service_data"]["rgb_color"] == json!([255, 0, 0]));
        // State changes right after our own restore are ignored; this one comes later.
        std::thread::sleep(RESTORE_SETTLE);
        ha.push.send(json!({"id": 1, "type": "event", "event": {"c": {"light.test": {"+": {"s": "off"}}}}})).unwrap();
        let m = wait_for(&ha.received, |m| m["type"] == "call_service");
        assert_eq!(m["service"], "turn_off");
        assert!(lock(&shared.ctl).external_off);
        wait_status(&shared, |s| s.light_on == Some(false));
        let _ = EngineState::Waiting;

        // Quit: the client closes cleanly without restoring (the light was switched off on purpose).
        lock(&shared.ctl).session = None;
        shared.quit.store(true, Ordering::SeqCst);
        shared.engine_done.store(true, Ordering::SeqCst);
        shared.ha_signal.notify();
        worker.join().unwrap();
        assert!(shared.ha_done.load(Ordering::SeqCst));
        while let Ok(m) = ha.received.try_recv() {
            assert_ne!(m["type"], "call_service", "unexpected call after external off: {m}");
        }
    }

    #[test]
    fn bad_token_reports_auth_failure() {
        let ha = fake_ha("right");
        let shared = shared_for(ha.port, "wrong");
        let worker = {
            let s = shared.clone();
            std::thread::spawn(move || run(s))
        };
        wait_status(&shared, |s| s.conn == ConnState::AuthFailed);
        shared.quit.store(true, Ordering::SeqCst);
        shared.ha_signal.notify();
        worker.join().unwrap();
    }
}
