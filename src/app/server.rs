//! HTTP 服务：会话、设置（热开关独立端口）、在线玩家、单人练习、WebSocket、长轮询与内嵌前端。
//!
//! 同一个 Router 挂在三个入口上，用 `Extension<Channel>` 标记来源：
//!   * gateway —— 飞牛统一网关（已通过 NAS 登录校验，默认管理员，自动建「管理员」身份）
//!   * admin   —— 本机回环管理口（故障恢复用）
//!   * port    —— 独立端口（对外，游客可直达，永远没有管理权限）

use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, RawQuery, Request, State};
use axum::http::header::{self, HeaderMap, HeaderValue};
use axum::http::{Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Extension, Router};
use chrono::Utc;
use http_body_util::BodyExt;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, watch};

use super::config::ConfigStore;
use super::hub::{self, Client, Hub};
use super::port::{PortManager, PortStatus, FALLBACK_ATTEMPTS};
use super::session::{Session, SessionError, SessionStore};
use super::solo::{SoloError, SoloStore};
use super::ws::{self, WsFrame};
use crate::game::shape::ParseCell;
use crate::game::{GameError, Rules};

// ---------------------------------------------------------------- 内嵌前端资源

const INDEX_HTML: &[u8] = include_bytes!("web/index.html");
const APP_JS: &[u8] = include_bytes!("web/app.js");
const STYLE_CSS: &[u8] = include_bytes!("web/style.css");
const ICON_32: &[u8] = include_bytes!("web/icon-32.png");
const ICON_180: &[u8] = include_bytes!("web/icon-180.png");
const ICON_192: &[u8] = include_bytes!("web/icon-192.png");

fn static_asset(path: &str) -> Option<(&'static [u8], &'static str)> {
    match path {
        "" | "/" | "index.html" => Some((INDEX_HTML, "text/html; charset=utf-8")),
        "app.js" => Some((APP_JS, "text/javascript; charset=utf-8")),
        "style.css" => Some((STYLE_CSS, "text/css; charset=utf-8")),
        "icon-32.png" => Some((ICON_32, "image/png")),
        "icon-180.png" => Some((ICON_180, "image/png")),
        "icon-192.png" => Some((ICON_192, "image/png")),
        _ => None,
    }
}

// ---------------------------------------------------------------- 通道

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Channel {
    Gateway,
    Admin,
    Port,
}

impl Channel {
    pub fn as_str(&self) -> &'static str {
        match self {
            Channel::Gateway => "gateway",
            Channel::Admin => "admin",
            Channel::Port => "port",
        }
    }
}

/// 管理通道（127.0.0.1）沿用 pd_sid。
pub const COOKIE_NAME: &str = "pd_sid";
pub const COOKIE_MAX_AGE: i64 = 180 * 24 * 3600;

/// 按通道区分 Cookie 名。
/// 关键：Cookie 不区分端口，如果网关和端口共用 pd_sid，同一个浏览器打开两边
/// 就会拿到同一个身份（互相顶号）。
pub fn cookie_name_for(ch: Channel) -> &'static str {
    match ch {
        Channel::Gateway => "pd_sid_gw",
        Channel::Port => "pd_sid_port",
        Channel::Admin => COOKIE_NAME,
    }
}

/// 管理权限只由「入口」决定：独立端口（对外）永远不是管理员。
pub fn is_admin(ch: Channel) -> bool {
    ch != Channel::Port
}

// ---------------------------------------------------------------- 响应工具

fn json_response(status: StatusCode, v: &Value) -> Response {
    let body = serde_json::to_vec(v).unwrap_or_else(|_| b"{}".to_vec());
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
        .body(Body::from(body))
        .expect("valid response")
}

fn fail(status: StatusCode, msg: &str) -> Response {
    json_response(status, &json!({ "error": msg }))
}

/// 等价于 Go 的 `http.Error`：纯文本 + 换行 + nosniff。
fn text_error(status: StatusCode, msg: &str) -> Response {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .header("x-content-type-options", "nosniff")
        .body(Body::from(format!("{msg}\n")))
        .expect("valid response")
}

fn parse_json_body<T: for<'de> Deserialize<'de> + Default>(body: &[u8]) -> Result<T, String> {
    if body.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(T::default());
    }
    serde_json::from_slice(body).map_err(|e| e.to_string())
}

// ---------------------------------------------------------------- 会话解析

fn query_get(query: Option<&str>, key: &str) -> Option<String> {
    let q = query?;
    for pair in q.split('&') {
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""),
        };
        if k == key {
            return Some(v.to_string());
        }
    }
    None
}

/// 依次从「本标签页 token（X-Session）」→ 查询参数 sid → 按通道隔离的 Cookie 里取身份。
pub fn session_token_from(headers: &HeaderMap, query: Option<&str>, ch: Channel) -> String {
    if let Some(t) = headers.get("x-session").and_then(|v| v.to_str().ok()) {
        if !t.is_empty() {
            return t.to_string();
        }
    }
    if let Some(t) = query_get(query, "sid") {
        if !t.is_empty() {
            return t;
        }
    }
    let want = cookie_name_for(ch);
    if let Some(c) = headers.get(header::COOKIE).and_then(|v| v.to_str().ok()) {
        for part in c.split(';') {
            if let Some((k, v)) = part.trim().split_once('=') {
                if k.trim() == want {
                    return v.trim().to_string();
                }
            }
        }
    }
    String::new()
}

fn header_string(headers: &HeaderMap, name: &str) -> String {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string()
}

// ---------------------------------------------------------------- Server

pub struct Server {
    pub cfg: Arc<ConfigStore>,
    pub sessions: Arc<SessionStore>,
    pub solo: Arc<SoloStore>,
    pub hub: Arc<Hub>,
    pub ports: Arc<PortManager>,
    /// 网关前缀，例如 /app/planeduel；为空时只服务根路径
    pub gateway: String,
}

impl Server {
    pub fn new(
        cfg: Arc<ConfigStore>,
        sessions: Arc<SessionStore>,
        solo: Arc<SoloStore>,
        hub: Arc<Hub>,
        ports: Arc<PortManager>,
        gateway_prefix: &str,
    ) -> Arc<Server> {
        Arc::new(Server {
            cfg,
            sessions,
            solo,
            hub,
            ports,
            gateway: gateway_prefix.to_string(),
        })
    }

    /// 带网关前缀兼容的处理器：同一份路由同时服务
    ///   * 端口直连： /api/...
    ///   * 飞牛统一网关： /app/planeduel/api/...
    pub fn handler(self: &Arc<Self>) -> Router {
        let r = Router::new()
            .route("/api/healthz", get(handle_healthz))
            .route(
                "/api/session",
                get(handle_get_session).post(handle_create_session),
            )
            .route(
                "/api/admin/settings",
                get(handle_get_settings).put(handle_put_settings),
            )
            .route("/api/players", get(handle_players))
            .route("/api/solo", post(handle_solo_new))
            .route("/api/solo/fire", post(handle_solo_fire))
            .route("/ws", get(handle_ws))
            .route("/api/poll", get(handle_poll))
            .route("/api/wsmsg", post(handle_wsmsg))
            .route("/", get(static_index))
            .route("/{*path}", get(static_file))
            .with_state(self.clone());
        let prefix = self.gateway.trim_end_matches('/');
        if prefix.is_empty() {
            return r;
        }
        let nested = r.clone();
        // 前缀本身（不带尾斜杠）等价于剥掉前缀后的 "/" → 首页；
        // 带尾斜杠的 "/前缀/..." 交给 nest 处理。
        Router::new()
            .merge(r)
            .nest(&format!("{prefix}/"), nested)
            .route(prefix, get(static_index))
    }

    /// 把同一套路由绑定到某个入口通道上。
    pub fn channeled(self: &Arc<Self>, channel: Channel) -> Router {
        let router = self.handler().layer(Extension(channel));
        if channel == Channel::Gateway {
            router.layer(middleware::from_fn_with_state(
                self.clone(),
                gateway_session,
            ))
        } else {
            router
        }
    }

    /// 「独立端口」入口专用的处理器：热重开监听时也必须用它，否则通道标记会丢失。
    pub fn port_handler(self: &Arc<Self>) -> Router {
        self.handler().layer(Extension(Channel::Port))
    }

    pub fn session_from(
        &self,
        headers: &HeaderMap,
        query: Option<&str>,
        ch: Channel,
    ) -> Option<Session> {
        let tok = session_token_from(headers, query, ch);
        if tok.is_empty() {
            return None;
        }
        self.sessions.get(&tok)
    }

    /// 按配置开启端口：被占用时自动顺延，实在找不到就回滚为关闭。
    /// 返回监听状态、实际端口、原端口（0 表示没换）、以及给面板的提示文案。
    pub fn apply_port_config_values(
        self: &Arc<Self>,
        enabled: bool,
        port: i32,
    ) -> (PortStatus, i32, i32, String) {
        if !enabled {
            let _ = self.ports.apply(false, port, Router::new());
            return (self.ports.status(), port, 0, String::new());
        }
        match self
            .ports
            .apply_with_fallback(true, port, self.port_handler(), FALLBACK_ATTEMPTS)
        {
            Ok((actual, switched)) => {
                if switched > 0 {
                    let _ = self.cfg.update(|c| c.public_port = actual);
                    return (
                        self.ports.status(),
                        actual,
                        switched,
                        format!("端口 {switched} 已被占用，已自动改用 {actual}"),
                    );
                }
                (self.ports.status(), actual, 0, String::new())
            }
            Err(err) => {
                // 彻底失败：把开关回滚成关闭，避免面板显示「已开启」却没在监听
                let _ = self.ports.apply(false, port, Router::new());
                let _ = self.cfg.update(|c| c.public_port_enabled = false);
                (
                    self.ports.status(),
                    port,
                    0,
                    format!("{err}；对外访问已自动关闭"),
                )
            }
        }
    }

    /// 供启动时调用：按当前配置开启端口（同样带顺延与回滚）。
    pub fn apply_port_config(self: &Arc<Self>) -> (PortStatus, i32, i32, String) {
        let cfg = self.cfg.get();
        self.apply_port_config_values(cfg.public_port_enabled, cfg.public_port)
    }

    /// 定期清理「离线超过 grace 且不在对局中」的会话。
    pub fn reap_idle_sessions(&self, grace: Duration) -> usize {
        let online = |tok: &str| self.hub.token_online(tok);
        let busy = |tok: &str| self.hub.token_busy(tok);
        self.sessions
            .reap_idle_sessions(grace, Some(&online), Some(&busy))
    }
}

// ---------------------------------------------------------------- 网关自动会话

/// 从飞牛网关进来时，身份固定为「管理员」——不读 NAS 账号名，也不依赖任何请求头。
/// 只在 /api/session 上自动建档，避免静态资源请求也创建会话。
async fn gateway_session(State(s): State<Arc<Server>>, mut req: Request, next: Next) -> Response {
    let path = req.uri().path().trim_end_matches('/').to_string();
    if req.method() != Method::GET || !path.ends_with("/api/session") {
        return next.run(req).await;
    }
    let query = req.uri().query().map(|q| q.to_string());
    if s.session_from(req.headers(), query.as_deref(), Channel::Gateway)
        .is_some()
    {
        return next.run(req).await;
    }
    let mut set_cookie: Option<String> = None;
    if let Ok(sess) = s
        .sessions
        .create_admin(Some(&|tok: &str| s.hub.token_online(tok)))
    {
        let name = cookie_name_for(Channel::Gateway);
        set_cookie = Some(format!(
            "{name}={}; Path=/; Max-Age={COOKIE_MAX_AGE}; HttpOnly; SameSite=Lax",
            sess.token
        ));
        if let Ok(v) = HeaderValue::from_str(&format!("{name}={}", sess.token)) {
            req.headers_mut().append(header::COOKIE, v);
        }
    }
    let mut resp = next.run(req).await;
    if let Some(c) = set_cookie {
        if let Ok(v) = HeaderValue::from_str(&c) {
            resp.headers_mut().append(header::SET_COOKIE, v);
        }
    }
    resp
}

// ---------------------------------------------------------------- 基础接口

async fn handle_healthz() -> Response {
    let time = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true);
    json_response(StatusCode::OK, &json!({ "ok": true, "time": time }))
}

async fn handle_get_session(
    State(s): State<Arc<Server>>,
    Extension(ch): Extension<Channel>,
    headers: HeaderMap,
    RawQuery(q): RawQuery,
) -> Response {
    let sess = s.session_from(&headers, q.as_deref(), ch);
    let mut resp = json!({
        "channel": ch.as_str(),
        "can_admin": is_admin(ch),
    });
    match sess {
        None => {
            resp["nick"] = json!("");
            resp["authenticated"] = json!(false);
        }
        Some(sess) => {
            resp["nick"] = json!(sess.nick);
            resp["authenticated"] = json!(true);
            resp["token"] = json!(sess.token); // 前端存到 sessionStorage，实现「一个标签一个身份」
        }
    }
    json_response(StatusCode::OK, &resp)
}

#[derive(Deserialize, Default)]
struct CreateSessionReq {
    #[serde(default)]
    nick: Option<String>,
}

async fn handle_create_session(
    State(s): State<Arc<Server>>,
    Extension(ch): Extension<Channel>,
    headers: HeaderMap,
    RawQuery(q): RawQuery,
    body: Bytes,
) -> Response {
    let req: CreateSessionReq = match parse_json_body(&body) {
        Ok(v) => v,
        Err(e) => return fail(StatusCode::BAD_REQUEST, &e),
    };
    let nick = req.nick.unwrap_or_default();
    let result = if nick.trim().is_empty() {
        // 没填昵称（外网访客）：自动分配「打飞机 + 随机后缀」
        s.sessions.create_guest()
    } else if let Some(cur) = s.session_from(&headers, q.as_deref(), ch) {
        // 已经有身份就改名（保留 token，避免留下占位的僵尸昵称）
        s.sessions.rename(&cur.token, &nick)
    } else {
        s.sessions.create(&nick)
    };
    match result {
        Err(SessionError::NickTaken) => {
            fail(StatusCode::CONFLICT, &SessionError::NickTaken.to_string())
        }
        Err(e) => fail(StatusCode::BAD_REQUEST, &e.to_string()),
        Ok(sess) => {
            let cookie = format!(
                "{}={}; Path=/; Max-Age={COOKIE_MAX_AGE}; HttpOnly; SameSite=Lax",
                cookie_name_for(ch),
                sess.token
            );
            let mut resp = json_response(
                StatusCode::OK,
                &json!({ "nick": sess.nick, "authenticated": true, "token": sess.token }),
            );
            if let Ok(v) = HeaderValue::from_str(&cookie) {
                resp.headers_mut().append(header::SET_COOKIE, v);
            }
            resp
        }
    }
}

// ---------------------------------------------------------------- 长轮询通道

/// 下行：把该会话排队的帧一次性取走；没有就 hold 最多 25 秒。
async fn handle_poll(
    State(s): State<Arc<Server>>,
    Extension(ch): Extension<Channel>,
    headers: HeaderMap,
    RawQuery(q): RawQuery,
) -> Response {
    let tok = session_token_from(&headers, q.as_deref(), ch);
    let Some(sess) = s.sessions.get(&tok) else {
        return fail(StatusCode::UNAUTHORIZED, "登录已过期，请刷新页面");
    };
    // fresh=1：新开页面 / 刷新后的第一次 poll，必须重新 attach 才能接管座位并重推房间
    let fresh = query_get(q.as_deref(), "fresh").as_deref() == Some("1");
    let cl = s.hub.client_for(&tok, &sess, fresh);
    let (frames, closed) = cl.wait_frames(hub::POLL_MAX_WAIT).await;

    let mut body = String::from("{\"events\":[");
    for (i, f) in frames.iter().enumerate() {
        if i > 0 {
            body.push(',');
        }
        body.push_str(&String::from_utf8_lossy(f));
    }
    body.push_str(if closed {
        "],\"closed\":true}"
    } else {
        "],\"closed\":false}"
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
        .body(Body::from(body))
        .expect("valid response")
}

/// 上行：body 就是原来 WS 的帧，直接走同一个分发入口。
async fn handle_wsmsg(
    State(s): State<Arc<Server>>,
    Extension(ch): Extension<Channel>,
    headers: HeaderMap,
    RawQuery(q): RawQuery,
    body: Body,
) -> Response {
    let tok = session_token_from(&headers, q.as_deref(), ch);
    let Some(sess) = s.sessions.get(&tok) else {
        return fail(StatusCode::UNAUTHORIZED, "登录已过期，请刷新页面");
    };
    // 与 Go 的 io.LimitReader(r.Body, 4<<10) 一致：最多读 4KB，超出部分截断
    const MAX_BODY: usize = 4 << 10;
    let mut buf: Vec<u8> = Vec::new();
    let mut body = body;
    while buf.len() < MAX_BODY {
        match body.frame().await {
            None => break,
            Some(Err(_)) => return fail(StatusCode::BAD_REQUEST, "读取失败"),
            Some(Ok(frame)) => {
                if let Ok(data) = frame.into_data() {
                    let need = MAX_BODY - buf.len();
                    let take = data.len().min(need);
                    buf.extend_from_slice(&data[..take]);
                }
            }
        }
    }
    let cl = s.hub.client_for(&tok, &sess, false);
    s.hub.touch(&cl);
    s.hub.handle(&cl, &buf);
    Response::builder()
        .status(StatusCode::NO_CONTENT)
        .body(Body::empty())
        .expect("valid response")
}

// ---------------------------------------------------------------- 管理（端口开关）

fn settings_json(
    s: &Server,
    cfg: &super::config::Config,
    switched_from: i32,
    notice: &str,
) -> Value {
    let mut v = json!({
        "public_port_enabled": cfg.public_port_enabled,
        "public_port": cfg.public_port,
        "status": s.ports.status(),
        "gateway_mode": !s.gateway.is_empty(),
        "sessions": s.sessions.count(),
        "rules": Rules::default(),
    });
    if switched_from > 0 {
        v["switched_from"] = json!(switched_from);
    }
    if !notice.is_empty() {
        v["notice"] = json!(notice);
    }
    v
}

fn admin_guard(ch: Channel) -> Option<Response> {
    if ch == Channel::Port {
        // 独立端口是对外通道，永远不给管理能力（前端也不展示面板）
        return Some(fail(
            StatusCode::FORBIDDEN,
            "设置面板只能在飞牛网关或本机管理入口使用",
        ));
    }
    if !is_admin(ch) {
        return Some(fail(
            StatusCode::FORBIDDEN,
            "需要管理员身份（飞牛网关管理员，或有效的管理口令）",
        ));
    }
    None
}

async fn handle_get_settings(
    State(s): State<Arc<Server>>,
    Extension(ch): Extension<Channel>,
) -> Response {
    if let Some(resp) = admin_guard(ch) {
        return resp;
    }
    let cfg = s.cfg.get();
    json_response(StatusCode::OK, &settings_json(&s, &cfg, 0, ""))
}

#[derive(Deserialize, Default)]
struct PutSettingsReq {
    #[serde(default)]
    public_port_enabled: Option<bool>,
    #[serde(default)]
    public_port: Option<i32>,
}

async fn handle_put_settings(
    State(s): State<Arc<Server>>,
    Extension(ch): Extension<Channel>,
    body: Bytes,
) -> Response {
    if let Some(resp) = admin_guard(ch) {
        return resp;
    }
    let req: PutSettingsReq = match parse_json_body(&body) {
        Ok(v) => v,
        Err(e) => return fail(StatusCode::BAD_REQUEST, &e),
    };
    if let Some(p) = req.public_port {
        if !(1..=65535).contains(&p) {
            return fail(StatusCode::BAD_REQUEST, "端口号必须在 1-65535 之间");
        }
    }
    let cfg = match s.cfg.update(|c| {
        if let Some(e) = req.public_port_enabled {
            c.public_port_enabled = e;
        }
        if let Some(p) = req.public_port {
            c.public_port = p;
        }
    }) {
        Ok(c) => c,
        Err(e) => return fail(StatusCode::INTERNAL_SERVER_ERROR, &e),
    };
    let (_status, _actual, switched, notice) =
        s.apply_port_config_values(cfg.public_port_enabled, cfg.public_port);
    let cfg = s.cfg.get(); // 端口可能被顺延，开关可能被回滚
    json_response(StatusCode::OK, &settings_json(&s, &cfg, switched, &notice))
}

// ---------------------------------------------------------------- 在线玩家

async fn handle_players(
    State(s): State<Arc<Server>>,
    Extension(ch): Extension<Channel>,
    headers: HeaderMap,
    RawQuery(q): RawQuery,
) -> Response {
    let me = s
        .session_from(&headers, q.as_deref(), ch)
        .map(|sess| sess.nick)
        .unwrap_or_default();
    let players = s.sessions.list(Duration::from_secs(5 * 60), &me);
    let total = s.sessions.count();
    json_response(
        StatusCode::OK,
        &json!({ "players": players, "total": total }),
    )
}

// ---------------------------------------------------------------- 单人视角对局

async fn handle_solo_new(
    State(s): State<Arc<Server>>,
    Extension(ch): Extension<Channel>,
    headers: HeaderMap,
    RawQuery(q): RawQuery,
) -> Response {
    let me = s
        .session_from(&headers, q.as_deref(), ch)
        .map(|sess| sess.nick)
        .unwrap_or_else(|| "玩家".to_string());
    match s.solo.new_solo(Rules::default(), &me) {
        Ok(solo) => json_response(StatusCode::OK, &json!(solo.view())),
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct SoloFireReq {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    cell: Option<String>,
}

async fn handle_solo_fire(State(s): State<Arc<Server>>, body: Bytes) -> Response {
    let req: SoloFireReq = match parse_json_body(&body) {
        Ok(v) => v,
        Err(e) => return fail(StatusCode::BAD_REQUEST, &e),
    };
    let Some(solo) = s.solo.get(&req.id.unwrap_or_default()) else {
        return fail(StatusCode::NOT_FOUND, "对局不存在或已过期");
    };
    let cell_name = req.cell.unwrap_or_default();
    let cell = match ParseCell::parse(cell_name.trim()) {
        Ok(c) => c,
        Err(e) => return fail(StatusCode::BAD_REQUEST, &e.to_string()),
    };
    match solo.fire(cell) {
        Ok(view) => json_response(StatusCode::OK, &json!(view)),
        Err(SoloError::Finished) => fail(StatusCode::CONFLICT, "对局已经结束了"),
        Err(SoloError::Game(e)) => {
            let code = match e {
                GameError::NotYourTurn | GameError::Repeated => StatusCode::CONFLICT,
                _ => StatusCode::BAD_REQUEST,
            };
            fail(code, &e.to_string())
        }
    }
}

// ---------------------------------------------------------------- WebSocket

fn ws_upgrade_fail(detail: &str) -> Response {
    text_error(
        StatusCode::BAD_REQUEST,
        &format!("WebSocket 升级失败: {detail}"),
    )
}

async fn handle_ws(
    State(s): State<Arc<Server>>,
    Extension(ch): Extension<Channel>,
    mut req: Request,
) -> Response {
    let tok = session_token_from(req.headers(), req.uri().query(), ch);
    if tok.is_empty() {
        return text_error(StatusCode::UNAUTHORIZED, "请先设置昵称再对战");
    }
    let Some(sess) = s.sessions.get(&tok) else {
        return text_error(StatusCode::UNAUTHORIZED, "登录已过期，请刷新页面");
    };

    let upgrade = header_string(req.headers(), "upgrade");
    if !upgrade.eq_ignore_ascii_case("websocket") {
        return ws_upgrade_fail("不是 WebSocket 请求");
    }
    let conn = header_string(req.headers(), "connection");
    if !ws::header_has_token(&conn, "upgrade") {
        return ws_upgrade_fail("不是 WebSocket 请求");
    }
    let key = header_string(req.headers(), "sec-websocket-key");
    if key.is_empty() {
        return ws_upgrade_fail("不是 WebSocket 请求");
    }
    let ver = header_string(req.headers(), "sec-websocket-version");
    if ver != "13" {
        return ws_upgrade_fail(&format!("只支持 WebSocket 13，收到 \"{ver}\""));
    }

    let accept = ws::accept_key(&key);
    let on_upgrade = hyper::upgrade::on(&mut req);
    let hub = s.hub.clone();
    tokio::spawn(async move {
        let Ok(upgraded) = on_upgrade.await else {
            return;
        };
        serve_ws(upgraded, hub, sess.nick, tok).await;
    });

    Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header(header::UPGRADE, "websocket")
        .header(header::CONNECTION, "Upgrade")
        .header("sec-websocket-accept", accept)
        .body(Body::empty())
        .expect("valid response")
}

/// 一条 WS 连接的完整生命周期：写任务 + 读循环。
async fn serve_ws(upgraded: hyper::upgrade::Upgraded, hub: Arc<Hub>, nick: String, tok: String) {
    let io = hyper_util::rt::TokioIo::new(upgraded);
    let (mut rd, mut wr) = tokio::io::split(io);
    let (tx, mut rx) = mpsc::unbounded_channel::<WsFrame>();
    let (sd_tx, mut sd_rx) = watch::channel(false);
    let mut rd_sd = sd_tx.subscribe();
    let cl = Client::new_ws(&nick, &tok, tx.clone(), sd_tx);

    let mut writer = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                msg = rx.recv() => match msg {
                    Some(f) => {
                        if ws::write_frame(&mut wr, f.opcode, &f.data).await.is_err() {
                            break;
                        }
                        if f.opcode == 0x8 {
                            break;
                        }
                    }
                    None => break,
                },
                _ = sd_rx.changed() => {
                    // 断开（被顶替 / 服务端踢线）：把已排队的帧（如 replaced 文案）写完再收尾
                    while let Ok(f) = rx.try_recv() {
                        let _ = ws::write_frame(&mut wr, f.opcode, &f.data).await;
                        if f.opcode == 0x8 {
                            let _ = wr.shutdown().await;
                            return;
                        }
                    }
                    break;
                }
            }
        }
        let _ = wr.shutdown().await;
    });

    hub.attach_client(cl.clone());

    loop {
        tokio::select! {
            biased;
            _ = rd_sd.changed() => break,
            r = tokio::time::timeout(hub::IDLE_LIMIT, ws::read_frame(&mut rd)) => match r {
                Err(_) => break, // 读超时：连接静默太久
                Ok(Err(_)) => break,
                Ok(Ok(f)) => match f.opcode {
                    0x8 => break, // close
                    0x9 => {
                        // ping → pong（与 Go 版一致，把载荷原样带回）
                        let _ = tx.send(WsFrame { opcode: 0xA, data: f.data });
                    }
                    0xA => {} // pong，忽略
                    0x1 => {
                        hub.touch(&cl);
                        hub.handle(&cl, &f.data);
                    }
                    _ => {}
                },
            },
        }
    }

    hub.detach_client(&cl);
    // 收尾写任务（给它一点时间把 replaced / close 帧写出去）
    let _ = tokio::time::timeout(Duration::from_secs(1), &mut writer).await;
    writer.abort();
}

// ---------------------------------------------------------------- 静态资源

fn static_response(path: &str) -> Response {
    match static_asset(path) {
        Some((data, ct)) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, ct)
            .header(header::CACHE_CONTROL, "no-cache, must-revalidate")
            .body(Body::from(data))
            .expect("valid response"),
        None => Response::builder()
            .status(StatusCode::NOT_FOUND)
            .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
            .header(header::CACHE_CONTROL, "no-cache, must-revalidate")
            .body(Body::from("404 page not found\n"))
            .expect("valid response"),
    }
}

async fn static_index() -> Response {
    static_response("/")
}

async fn static_file(AxumPath(path): AxumPath<String>) -> Response {
    static_response(&path)
}
