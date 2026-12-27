//! 应用层单测：对应 Go 版 internal/app/*_test.go。
//! 共享辅助（消息捕获、测试 Hub/Server、原始 HTTP / WebSocket 测试客户端）放在这里。

#![allow(dead_code)]

mod admin_reap;
mod chat_reveal;
mod config_env;
mod http_server;
mod hub_flow;
mod placing;
mod port_fallback;
mod reconnect_tick;
mod session_http;
mod solo_poll;
mod spectator;
mod ws_e2e;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use axum::Router;
use base64::Engine;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use super::config::ConfigStore;
use super::hub::{Client, Hub, KillFn, RoomView, SendFn, SpectateView};
use super::port::PortManager;
use super::server::{Channel, Server};
use super::session::Session;
use super::solo::SoloStore;
use super::ws::{self, WsFrame};
use crate::game::shape::UP;
use crate::game::Placement;

// ---------------------------------------------------------------- 消息捕获

/// 一个测试用「连接」：把服务端发出的每一帧 JSON 收集起来，方便断言。
#[derive(Clone, Default)]
pub struct Capture {
    msgs: Arc<Mutex<Vec<Value>>>,
}

impl Capture {
    pub fn new() -> Capture {
        Capture::default()
    }

    pub fn send_fn(&self) -> SendFn {
        let msgs = self.msgs.clone();
        Box::new(move |b: Vec<u8>| {
            let v: Value = serde_json::from_slice(&b).expect("capture: 帧不是 JSON");
            msgs.lock().unwrap().push(v);
            true
        })
    }

    pub fn all(&self) -> Vec<Value> {
        self.msgs.lock().unwrap().clone()
    }

    pub fn last_of(&self, t: &str) -> Option<Value> {
        self.msgs
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|m| m.get("t").and_then(|v| v.as_str()) == Some(t))
            .cloned()
    }

    pub fn count_of(&self, t: &str) -> usize {
        self.msgs
            .lock()
            .unwrap()
            .iter()
            .filter(|m| m.get("t").and_then(|v| v.as_str()) == Some(t))
            .count()
    }

    /// 取出的所有 room 消息（原始 JSON，方便检查字段是否存在）。
    pub fn room_msgs(&self) -> Vec<Value> {
        self.all()
            .into_iter()
            .filter(|m| m["t"] == "room")
            .collect()
    }
}

// ---------------------------------------------------------------- Hub 测试辅助

pub fn join(h: &Hub, nick: &str) -> (Arc<Client>, Capture) {
    join_tok(h, nick, "")
}

/// 模拟一个已登录的连接加入 hub（直接登记，不发 welcome / players，与 Go 版 join 一致）。
pub fn join_tok(h: &Hub, nick: &str, tok: &str) -> (Arc<Client>, Capture) {
    let cap = Capture::new();
    let kill: KillFn = Box::new(|| {});
    let c = Arc::new(Client::new(nick, tok, cap.send_fn(), kill));
    h.mu.lock()
        .unwrap()
        .clients
        .insert(nick.to_string(), c.clone());
    (c, cap)
}

pub fn do_send(h: &Hub, c: &Arc<Client>, v: Value) {
    h.handle(c, v.to_string().as_bytes());
}

pub async fn new_test_hub() -> Arc<Hub> {
    let h = Hub::new(
        Arc::new(super::session::SessionStore::new(Duration::from_secs(3600))),
        1,
    );
    h.set_dice_fn(|| (6, 1)); // 老用例默认甲先手；测随机性的用例自己改回来
    h
}

/// 三架互不重叠的合法布阵（机头朝上）。
pub fn sample_placements() -> Vec<Placement> {
    vec![
        Placement {
            row: 0,
            col: 0,
            orient: UP,
        },
        Placement {
            row: 0,
            col: 5,
            orient: UP,
        },
        Placement {
            row: 5,
            col: 0,
            orient: UP,
        },
    ]
}

/// 把房间从「布阵」推进到「对局」：双方随机布阵并按下「开始」。
pub fn begin_playing(h: &Hub, a: &Arc<Client>, b: &Arc<Client>) {
    for c in [a, b] {
        do_send(h, c, json!({"t": "placing.rand"}));
        do_send(h, c, json!({"t": "placing.ready", "ready": true}));
    }
}

/// 邀请 → 接受。
pub fn invite_and_accept(h: &Hub, a: &Arc<Client>, cap_b: &Capture, b: &Arc<Client>, extra: Value) {
    let mut m = json!({"t": "invite", "to": "乙"});
    if let (Some(dst), Some(src)) = (m.as_object_mut(), extra.as_object()) {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    }
    do_send(h, a, m);
    let inv = cap_b.last_of("invite").expect("乙没有收到邀请");
    do_send(
        h,
        b,
        json!({"t": "invite.reply", "id": inv["id"], "accept": true}),
    );
}

pub fn as_room(v: &Value) -> RoomView {
    serde_json::from_value(v["room"].clone()).expect("房间消息解析失败")
}

pub fn as_spectate(v: &Value) -> SpectateView {
    serde_json::from_value(v["spectate"].clone()).expect("观战消息解析失败")
}

/// 按「打机头」策略把房间打到结束。
pub fn play_to_finish(
    h: &Hub,
    a: &Arc<Client>,
    b: &Arc<Client>,
    room: &Arc<super::hub::Room>,
    max_steps: usize,
) {
    let clients = [a, b];
    for _ in 0..max_steps {
        let target = {
            let g = room.inner.lock().unwrap();
            let Some(m) = &g.m else { break };
            if m.finished() {
                break;
            }
            let turn = m.turn() as usize;
            let bd = m.board(1 - turn);
            let mut found = None;
            for i in 0..bd.count() {
                let hc = bd.plane(i).expect("plane").head;
                if !m.shot(turn, hc) {
                    found = Some(hc);
                    break;
                }
            }
            found
        };
        let Some(hc) = target else { break };
        let turn = room
            .inner
            .lock()
            .unwrap()
            .m
            .as_ref()
            .map(|m| m.turn())
            .unwrap_or(0);
        do_send(
            h,
            clients[turn as usize],
            json!({"t": "shot", "cell": crate::game::shape::CellExt::name(hc)}),
        );
    }
}

// ---------------------------------------------------------------- Server 测试辅助

static TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);

pub fn temp_dir() -> PathBuf {
    let n = TEMP_SEQ.fetch_add(1, Ordering::SeqCst);
    let p = std::env::temp_dir().join(format!(
        "planeduel-test-{}-{}-{}",
        std::process::id(),
        n,
        super::now_ms()
    ));
    std::fs::create_dir_all(&p).expect("create temp dir");
    p
}

pub fn new_test_server_with_gateway(gateway: &str) -> (Arc<Server>, PathBuf) {
    let dir = temp_dir();
    // 与改环境变量的用例互斥：避免读到别的测试临时设置的 PD_* 变量
    let cfg = {
        let _env_lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        Arc::new(ConfigStore::load(dir.join("config.json")).expect("加载配置失败"))
    };
    let sessions = Arc::new(super::session::SessionStore::new(Duration::from_secs(
        24 * 3600,
    )));
    let hub = Hub::new(sessions.clone(), 1);
    hub.set_dice_fn(|| (6, 1));
    let s = Server::new(
        cfg,
        sessions,
        Arc::new(SoloStore::new(1)),
        hub,
        Arc::new(PortManager::new()),
        gateway,
    );
    (s, dir)
}

pub async fn new_test_server() -> (Arc<Server>, PathBuf) {
    new_test_server_with_gateway("")
}

/// 等一个端口真正关闭（监听任务被取消需要调度一轮）：最多等 1 秒，返回是否已拒绝连接。
pub async fn eventually_refused(addr: SocketAddr) -> bool {
    for _ in 0..40 {
        if TcpStream::connect(addr).await.is_err() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    false
}

/// 在随机端口上把 Router 跑起来，返回监听地址。
pub async fn serve(router: Router) -> SocketAddr {
    let ln = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = ln.local_addr().expect("local_addr");
    tokio::spawn(async move {
        let _ = axum::serve(ln, router).await;
    });
    addr
}

pub fn free_port() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    l.local_addr().expect("addr").port()
}

pub fn fake_session(nick: &str) -> Session {
    let now = super::now();
    Session {
        token: "tok".to_string(),
        nick: nick.to_string(),
        key: nick.to_lowercase(),
        created: now,
        seen: now,
    }
}

// ---------------------------------------------------------------- 原始 HTTP 客户端

#[derive(Debug, Clone)]
pub struct HttpResp {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl HttpResp {
    pub fn header(&self, name: &str) -> Option<&str> {
        let want = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(k, _)| *k == want)
            .map(|(_, v)| v.as_str())
    }

    pub fn json(&self) -> Value {
        serde_json::from_str(&self.body)
            .unwrap_or_else(|e| panic!("响应不是 JSON: {e} ({})", self.body))
    }

    /// 响应里的 Set-Cookie 拆成 `name=value`（不含属性）。
    pub fn cookies(&self) -> Vec<String> {
        self.headers
            .iter()
            .filter(|(k, _)| k == "set-cookie")
            .map(|(_, v)| v.split(';').next().unwrap_or("").trim().to_string())
            .collect()
    }
}

/// 发一个最简单的 HTTP/1.1 请求（Connection: close），读完整个响应。
pub async fn http_req(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> HttpResp {
    let mut stream = TcpStream::connect(addr).await.expect("connect");
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    let bytes = body.map(|b| b.as_bytes().to_vec()).unwrap_or_default();
    if body.is_some() {
        req.push_str(&format!("Content-Length: {}\r\n", bytes.len()));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).await.expect("write");
    if !bytes.is_empty() {
        stream.write_all(&bytes).await.expect("write body");
    }
    stream.flush().await.expect("flush");
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.expect("read");
    parse_http_response(&buf)
}

fn parse_http_response(buf: &[u8]) -> HttpResp {
    let text = String::from_utf8_lossy(buf).to_string();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((text.as_str(), ""));
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    let mut headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
    }
    HttpResp {
        status,
        headers,
        body: body.to_string(),
    }
}

pub async fn http_get(addr: SocketAddr, path: &str, headers: &[(&str, &str)]) -> HttpResp {
    http_req(addr, "GET", path, headers, None).await
}

pub async fn http_post(
    addr: SocketAddr,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> HttpResp {
    http_req(addr, "POST", path, headers, Some(body)).await
}

pub async fn http_put(
    addr: SocketAddr,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> HttpResp {
    http_req(addr, "PUT", path, headers, Some(body)).await
}

/// 走一遍 GET /api/poll，返回 (帧列表, closed)。
pub async fn poll_http(addr: SocketAddr, token: &str) -> (Vec<Value>, bool) {
    let r = http_get(addr, "/api/poll", &[("X-Session", token)]).await;
    assert_eq!(r.status, 200, "poll 应 200：{}", r.body);
    let v = r.json();
    let events = v["events"].as_array().cloned().unwrap_or_default();
    (events, v["closed"].as_bool().unwrap_or(false))
}

pub fn has_frame(frames: &[Value], typ: &str) -> bool {
    frames.iter().any(|f| f["t"] == typ)
}

pub fn frame_of<'a>(frames: &'a [Value], typ: &str) -> Option<&'a Value> {
    frames.iter().find(|f| f["t"] == typ)
}

// ---------------------------------------------------------------- 最小 WS 测试客户端

pub struct WsClient {
    pub stream: TcpStream,
}

impl WsClient {
    /// 用 Cookie（管理通道的 pd_sid）发起标准 WS 握手。
    pub async fn dial(addr: SocketAddr, path: &str, token: &str) -> WsClient {
        let cookie = format!("pd_sid={token}");
        WsClient::dial_with(addr, path, &[("Cookie", cookie.as_str())]).await
    }

    pub async fn dial_with(addr: SocketAddr, path: &str, headers: &[(&str, &str)]) -> WsClient {
        let mut stream = TcpStream::connect(addr).await.expect("connect");
        let key = base64::engine::general_purpose::STANDARD.encode(b"0123456789abcdef");
        let mut req = format!(
            "GET {path} HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n"
        );
        for (k, v) in headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        req.push_str("\r\n");
        stream
            .write_all(req.as_bytes())
            .await
            .expect("发送握手失败");

        let mut buf = Vec::new();
        let mut b = [0u8; 1];
        while !buf.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut b).await.expect("读响应失败");
            buf.push(b[0]);
            assert!(buf.len() < 8192, "握手响应过长");
        }
        let head = String::from_utf8_lossy(&buf).to_string();
        assert!(
            head.contains(" 101 "),
            "握手失败: {}",
            head.lines().next().unwrap_or("")
        );
        let want = ws::accept_key(&key);
        let lower = head.to_ascii_lowercase();
        assert!(
            lower.contains(&format!(
                "sec-websocket-accept: {}",
                want.to_ascii_lowercase()
            )),
            "Sec-WebSocket-Accept 不匹配：{head}"
        );
        WsClient { stream }
    }

    /// 发送一个带掩码的文本帧（客户端 → 服务端必须掩码）。
    pub async fn send_text(&mut self, payload: &str) {
        let data = payload.as_bytes();
        let mut frame: Vec<u8> = Vec::with_capacity(data.len() + 14);
        frame.push(0x81); // FIN + text
        let n = data.len();
        if n < 126 {
            frame.push(0x80 | n as u8);
        } else if n < (1 << 16) {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(n as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(n as u64).to_be_bytes());
        }
        let mask = [0x12u8, 0x34, 0x56, 0x78];
        frame.extend_from_slice(&mask);
        for (i, b) in data.iter().enumerate() {
            frame.push(b ^ mask[i % 4]);
        }
        self.stream.write_all(&frame).await.expect("写帧失败");
        self.stream.flush().await.expect("flush");
    }

    pub async fn read(&mut self, dur: Duration) -> Option<WsFrame> {
        tokio::time::timeout(dur, ws::read_frame(&mut self.stream))
            .await
            .ok()
            .and_then(|r| r.ok())
    }

    /// 跳过中间消息，等指定类型。
    pub async fn wait_for(&mut self, typ: &str, max: usize) -> Value {
        for _ in 0..max {
            let f = self
                .read(Duration::from_secs(3))
                .await
                .unwrap_or_else(|| panic!("等不到消息类型 {typ:?}"));
            let v: Value = serde_json::from_slice(&f.data).unwrap_or_else(|_| {
                panic!("载荷不是 JSON: {:?}", String::from_utf8_lossy(&f.data))
            });
            if v["t"] == typ {
                return v;
            }
        }
        panic!("等不到消息类型 {typ:?}");
    }

    /// 在给定时间内连接是否被服务端关闭（EOF / 读错误 / Close 帧）。
    pub async fn closed_within(&mut self, dur: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + dur;
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return false;
            }
            match tokio::time::timeout(left, ws::read_frame(&mut self.stream)).await {
                Err(_) => return false,
                Ok(Ok(f)) => {
                    if f.opcode == 0x8 {
                        return true;
                    }
                }
                Ok(Err(_)) => return true,
            }
        }
    }
}

// ---------------------------------------------------------------- 环境变量守卫

pub static ENV_LOCK: Mutex<()> = Mutex::new(());

/// 临时设置环境变量，Drop 时恢复原值。
pub struct EnvGuard {
    saved: Vec<(String, Option<String>)>,
}

impl EnvGuard {
    pub fn set(vars: &[(&str, Option<&str>)]) -> EnvGuard {
        let mut saved = Vec::new();
        for (k, v) in vars {
            saved.push((k.to_string(), std::env::var(k).ok()));
            match v {
                Some(val) => std::env::set_var(k, val),
                None => std::env::remove_var(k),
            }
        }
        EnvGuard { saved }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (k, v) in self.saved.drain(..) {
            match v {
                Some(val) => std::env::set_var(&k, val),
                None => std::env::remove_var(&k),
            }
        }
    }
}

pub fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

pub fn ago(d: Duration) -> SystemTime {
    SystemTime::now() - d
}
