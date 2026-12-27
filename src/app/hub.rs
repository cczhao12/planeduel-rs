//! Hub：在线连接、邀请、房间（布阵 → 对局 → 亮牌）、观战、聊天、长轮询队列与定时裁决。
//!
//! 并发模型与 Go 原版一一对应：
//!   * `Hub::mu` 保护 clients / rooms / invites；
//!   * 每间 `Room` 自带 `Mutex<RoomInner>`；
//!   * 加锁顺序永远是 `Hub::mu` → `Room::inner` → `Client` 的内部字段（只短暂持有，绝不在持锁时再取别的锁）。

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime};

use rand::Rng;
use rand::SeedableRng;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{mpsc, watch, Notify};
use tokio::task::JoinHandle;

use super::config::random_token;
use super::session::{Session, SessionStore};
use super::ws::WsFrame;
use super::{board_plane_views, epoch_ms, now, now_ms, Mark, PlaneView};
use crate::game::shape::{cells as shape_cells, CellExt, ParseCell};
use crate::game::{Board, Match, Placement, Rules};

pub const INVITE_TTL: Duration = Duration::from_secs(20);
/// 掉线后 2 分钟内回来都算继续
pub const OFFLINE_GRACE: Duration = Duration::from_secs(120);
/// 布阵阶段时限，超时自动随机
pub const PLACE_WINDOW: Duration = Duration::from_secs(120);

/// 默认每回合 5 分钟
pub const DEFAULT_TURN_SEC: i32 = 300;
pub const MIN_TURN_SEC: i32 = 60;
pub const MAX_TURN_SEC: i32 = 900;
pub const IDLE_LIMIT: Duration = Duration::from_secs(150);
pub const ROOM_CODE_LEN: usize = 6;

/// 对局聊天：不落库、不写日志，房间没了就没了
pub const CHAT_MAX_RUNES: usize = 120;
pub const CHAT_BURST: i32 = 5;
pub const CHAT_WINDOW: Duration = Duration::from_secs(5);

pub const EV_BUF_MAX: usize = 256;
pub const POLL_MAX_WAIT: Duration = Duration::from_secs(25);

/// 房间码字母表：去掉 I L O 0 1，避免看错。
pub const ROOM_CODE_ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// ---------------------------------------------------------------- 长轮询队列

struct PollInner {
    seq: u64,
    buf: VecDeque<Vec<u8>>,
    closed: bool,
}

/// 长轮询帧队列：`push` 入队并打一个「可能有帧」的信号；`wait_frames` 取帧，没帧就等。
pub struct PollQueue {
    inner: Mutex<PollInner>,
    wake: Notify,
}

impl Default for PollQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl PollQueue {
    pub fn new() -> PollQueue {
        PollQueue {
            inner: Mutex::new(PollInner {
                seq: 0,
                buf: VecDeque::new(),
                closed: false,
            }),
            wake: Notify::new(),
        }
    }

    /// 把一帧放进队列；队列满了就丢最旧的（慢客户端由上层重连兜底）。
    pub fn push(&self, frame: Vec<u8>) {
        {
            let mut g = lock(&self.inner);
            if g.closed {
                return;
            }
            g.seq += 1;
            g.buf.push_back(frame);
            while g.buf.len() > EV_BUF_MAX {
                g.buf.pop_front();
            }
        }
        self.wake.notify_one();
    }

    /// 取走当前排队的全部帧。
    pub fn take(&self) -> (Vec<Vec<u8>>, bool) {
        let mut g = lock(&self.inner);
        if g.buf.is_empty() {
            return (Vec::new(), g.closed);
        }
        let out: Vec<Vec<u8>> = g.buf.drain(..).collect();
        (out, g.closed)
    }

    /// 标记断开并叫醒正在等帧的长轮询。
    pub fn close(&self) {
        {
            let mut g = lock(&self.inner);
            g.closed = true;
            g.buf.clear();
        }
        self.wake.notify_one();
    }

    /// 取帧；没帧就等到有帧 / 超时。
    ///
    /// 注意：wake 是「可能有帧」的信号，不是「一定有帧」。被残留信号唤醒后 take 为空
    /// 必须继续等，否则会给客户端返回一个立即的空轮。
    pub async fn wait_frames(&self, wait: Duration) -> (Vec<Vec<u8>>, bool) {
        let (frames, closed) = self.take();
        if !frames.is_empty() || closed {
            return (frames, closed);
        }
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let notified = self.wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let (frames, closed) = self.take();
            if !frames.is_empty() || closed {
                return (frames, closed);
            }
            tokio::select! {
                _ = &mut notified => { /* 残留信号或新帧：回到循环重新 take */ }
                _ = tokio::time::sleep_until(deadline) => { return self.take(); }
            }
        }
    }
}

// ---------------------------------------------------------------- 连接

pub type SendFn = Box<dyn Fn(Vec<u8>) -> bool + Send + Sync>;
pub type KillFn = Box<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct ChatState {
    win: Option<SystemTime>,
    n: i32,
}

/// 一条连接（一个已登录昵称 / 长轮询客户端）。
/// Token 用来判断「同一个玩家换了连接」——重连时据此接管原房间。
pub struct Client {
    pub nick: String,
    pub token: String,
    pub poll: bool,
    queue: Option<Arc<PollQueue>>,
    send_fn: SendFn,
    kill_fn: KillFn,
    room: Mutex<Option<Weak<Room>>>,
    spec_room: Mutex<Option<Weak<Room>>>,
    last_seen: Mutex<SystemTime>,
    chat: Mutex<ChatState>,
}

impl Client {
    /// 通用构造：发送与断开行为由外部注入（测试捕获、WS、长轮询各自实现）。
    pub fn new(nick: &str, token: &str, send_fn: SendFn, kill_fn: KillFn) -> Client {
        Client {
            nick: nick.to_string(),
            token: token.to_string(),
            poll: false,
            queue: None,
            send_fn,
            kill_fn,
            room: Mutex::new(None),
            spec_room: Mutex::new(None),
            last_seen: Mutex::new(now()),
            chat: Mutex::new(ChatState::default()),
        }
    }

    /// 长轮询连接：发送即入队，断开即 closePoll。
    pub fn new_poll(nick: &str, token: &str) -> Arc<Client> {
        let q = Arc::new(PollQueue::new());
        let q1 = q.clone();
        let q2 = q.clone();
        let mut c = Client::new(
            nick,
            token,
            Box::new(move |b| {
                q1.push(b);
                true
            }),
            Box::new(move || q2.close()),
        );
        c.poll = true;
        c.queue = Some(q);
        Arc::new(c)
    }

    /// WebSocket 连接：发送走写任务队列，断开 = 先送 Close 帧再通知读写任务收尾。
    pub fn new_ws(
        nick: &str,
        token: &str,
        tx: mpsc::UnboundedSender<WsFrame>,
        sd: watch::Sender<bool>,
    ) -> Arc<Client> {
        let tx2 = tx.clone();
        Arc::new(Client::new(
            nick,
            token,
            Box::new(move |b| {
                tx2.send(WsFrame {
                    opcode: 0x1,
                    data: b,
                })
                .is_ok()
            }),
            Box::new(move || {
                let _ = tx.send(WsFrame {
                    opcode: 0x8,
                    data: Vec::new(),
                });
                let _ = sd.send(true);
            }),
        ))
    }

    pub fn send(&self, data: Vec<u8>) -> bool {
        (self.send_fn)(data)
    }

    /// 告诉被顶替的连接：同一个身份在别处连上了，别再自动重连。
    pub fn notify_replaced(&self) {
        let msg = json!({"t":"replaced","msg":"这个身份已在另一处重新连上（可能是你刷新了页面或另开了窗口）"});
        if let Ok(b) = serde_json::to_vec(&msg) {
            self.send(b);
        }
    }

    /// 断开连接（幂等）。
    pub fn kill(&self) {
        (self.kill_fn)();
    }

    pub fn touch(&self) {
        *lock(&self.last_seen) = now();
    }

    pub fn last_seen(&self) -> SystemTime {
        *lock(&self.last_seen)
    }

    pub fn set_last_seen(&self, t: SystemTime) {
        *lock(&self.last_seen) = t;
    }

    pub fn room(&self) -> Option<Arc<Room>> {
        lock(&self.room).as_ref().and_then(|w| w.upgrade())
    }

    pub fn set_room(&self, r: Option<&Arc<Room>>) {
        *lock(&self.room) = r.map(Arc::downgrade);
    }

    pub fn spec_room(&self) -> Option<Arc<Room>> {
        lock(&self.spec_room).as_ref().and_then(|w| w.upgrade())
    }

    pub fn set_spec_room(&self, r: Option<&Arc<Room>>) {
        *lock(&self.spec_room) = r.map(Arc::downgrade);
    }

    /// 长轮询：取走队列里的帧（非长轮询连接返回空）。
    pub fn take(&self) -> (Vec<Vec<u8>>, bool) {
        match &self.queue {
            Some(q) => q.take(),
            None => (Vec::new(), false),
        }
    }

    /// 长轮询：等待帧（没帧等到超时 / 被关闭）。
    pub async fn wait_frames(&self, wait: Duration) -> (Vec<Vec<u8>>, bool) {
        match &self.queue {
            Some(q) => q.wait_frames(wait).await,
            None => (Vec::new(), false),
        }
    }

    /// 关闭长轮询队列（非长轮询连接无操作）。
    pub fn close_poll(&self) {
        if let Some(q) = &self.queue {
            q.close();
        }
    }

    /// 简单的滑动窗口限频：5 秒内最多 5 条。
    fn allow_chat(&self, now: SystemTime) -> bool {
        let mut cs = lock(&self.chat);
        let expired = match cs.win {
            None => true,
            Some(w) => now
                .duration_since(w)
                .map(|d| d > CHAT_WINDOW)
                .unwrap_or(false),
        };
        if expired {
            cs.win = Some(now);
            cs.n = 0;
        }
        cs.n += 1;
        cs.n <= CHAT_BURST
    }
}

#[derive(Clone, Debug)]
pub struct Invite {
    pub id: String,
    pub from: String,
    pub to: String,
    pub turn_sec: i32,
    pub continue_on_hit: bool,
    pub expires: SystemTime,
}

/// 一间双人对局房的全部可变状态（由 `Room::inner` 保护）。
pub struct RoomInner {
    pub clients: [Option<Arc<Client>>; 2],
    pub tokens: [String; 2],
    pub specs: Vec<Arc<Client>>,
    pub names: [String; 2],
    pub gone_at: [Option<SystemTime>; 2],
    pub m: Option<Match>,
    /// 每回合时限（3 或 5 分钟），每次换手重新计时
    pub turn_limit: Duration,
    /// waiting / placing / playing / done
    pub state: String,
    /// 开局掷出的点数（0/1 号位各一个）
    pub dice: [i32; 2],
    /// 每方已确认的布阵（服务端权威）
    pub placed: [Vec<Placement>; 2],
    /// 每方是否已按「开始」（按下后布阵锁定）
    pub ready: [bool; 2],
    /// 布阵阶段倒计时
    pub place_deadline: Option<SystemTime>,
    pub winner: i32,
    /// win / timeout / offline / leave
    pub end_reason: String,
    pub deadline: Option<SystemTime>,
    pub rules: Rules,
}

/// 一间双人对局房。玩家按 token 绑定，断线重连后自动接管自己的座位。
pub struct Room {
    pub id: String,
    pub code: String,
    pub inner: Mutex<RoomInner>,
}

impl Room {
    /// 让新连接接管同一 token 的旧座位（断线重连用）。
    /// 只在「正在对局 / 布阵」时生效：已结束 / 等待中的房间不应该把玩家重新拉回去。
    pub fn bind(self: &Arc<Self>, c: &Arc<Client>) -> bool {
        let mut g = lock(&self.inner);
        if g.state != "playing" && g.state != "placing" {
            return false;
        }
        for i in 0..2 {
            if !g.tokens[i].is_empty() && g.tokens[i] == c.token {
                g.clients[i] = Some(c.clone());
                g.names[i] = c.nick.clone();
                g.gone_at[i] = None;
                c.set_room(Some(self));
                return true;
            }
        }
        false
    }
}

/// 返回该连接在房间里的座位号（不在房间里返回 None）。调用方需持有锁。
fn seat_of(g: &RoomInner, c: &Arc<Client>) -> Option<usize> {
    (0..2).find(|&i| {
        g.clients[i]
            .as_ref()
            .map(|x| Arc::ptr_eq(x, c))
            .unwrap_or(false)
    })
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlayerInfo {
    pub nick: String,
    pub online: bool,
    pub me: bool,
    pub busy: bool,
}

pub struct HubInner {
    pub clients: HashMap<String, Arc<Client>>,
    pub rooms: HashMap<String, Arc<Room>>,
    pub invites: HashMap<String, Invite>,
}

pub type DiceFn = Box<dyn Fn() -> (i32, i32) + Send + Sync>;

pub struct Hub {
    pub mu: Mutex<HubInner>,
    store: Arc<SessionStore>,
    rng: Mutex<rand::rngs::StdRng>,
    dice_fn: Mutex<DiceFn>,
    reap_task: Mutex<Option<JoinHandle<()>>>,
}

/// 用系统随机源掷两颗骰子（1~6），点数大的先手；平局重掷。
pub fn random_dice() -> (i32, i32) {
    let mut rng = rand::rngs::OsRng;
    loop {
        let a = rng.gen_range(1..=6);
        let b = rng.gen_range(1..=6);
        if a != b {
            return (a, b);
        }
    }
}

fn random_room_code(n: usize) -> String {
    let mut rng = rand::rngs::OsRng;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let v: u8 = rng.gen();
        out.push(ROOM_CODE_ALPHABET[v as usize % ROOM_CODE_ALPHABET.len()]);
    }
    String::from_utf8(out).expect("alphabet is ascii")
}

/// 把回合时限夹到 1-15 分钟，默认 5 分钟。
pub fn clamp_turn(sec: i32) -> i32 {
    if sec <= 0 {
        return DEFAULT_TURN_SEC;
    }
    sec.clamp(MIN_TURN_SEC, MAX_TURN_SEC)
}

impl Hub {
    pub fn new(store: Arc<SessionStore>, seed: i64) -> Arc<Hub> {
        let hub = Arc::new(Hub {
            mu: Mutex::new(HubInner {
                clients: HashMap::new(),
                rooms: HashMap::new(),
                invites: HashMap::new(),
            }),
            store,
            rng: Mutex::new(rand::rngs::StdRng::seed_from_u64(seed as u64)),
            dice_fn: Mutex::new(Box::new(random_dice)),
            reap_task: Mutex::new(None),
        });
        // reapLoop：定期清扫静默连接（长轮询没有「连接关闭」事件，主要补这一路）。
        let h2 = hub.clone();
        let handle = tokio::spawn(async move {
            let period = Duration::from_secs(30);
            let mut t = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
            loop {
                t.tick().await;
                h2.reap_stale();
            }
        });
        *lock(&hub.reap_task) = Some(handle);
        hub
    }

    /// 停掉清扫任务（单测用；进程退出时无所谓）。
    pub fn close(&self) {
        if let Some(h) = lock(&self.reap_task).take() {
            h.abort();
        }
    }

    pub fn store(&self) -> &Arc<SessionStore> {
        &self.store
    }

    /// 单测可替换掷骰子函数。
    pub fn set_dice_fn(&self, f: impl Fn() -> (i32, i32) + Send + Sync + 'static) {
        *lock(&self.dice_fn) = Box::new(f);
    }

    /// 该身份当前是否有活跃的连接。
    pub fn token_online(&self, token: &str) -> bool {
        if token.is_empty() {
            return false;
        }
        let inner = lock(&self.mu);
        inner.clients.values().any(|cl| cl.token == token)
    }

    /// 该身份是否正在对局或观战中（这类昵称不能回收）。
    pub fn token_busy(&self, token: &str) -> bool {
        if token.is_empty() {
            return false;
        }
        let inner = lock(&self.mu);
        inner
            .clients
            .values()
            .any(|cl| cl.token == token && (cl.room().is_some() || cl.spec_room().is_some()))
    }

    /// 把一条连接注册进 hub（WS 与长轮询共用）。
    /// 同一昵称已经有连接时一律由新连接接管：
    ///   * 同 token（刷新 / 关掉再开 / 旧连接僵死没断干净）→ 顶替旧连接并通知它
    ///   * 不同 token（两个窗口抢同一昵称）→ 直接关掉旧的
    pub fn attach_client(&self, cl: Arc<Client>) {
        let (displaced, resumed) = {
            let mut inner = lock(&self.mu);
            let displaced = inner.clients.insert(cl.nick.clone(), cl.clone());
            let rooms: Vec<Arc<Room>> = inner.rooms.values().cloned().collect();
            let mut resumed = None;
            for rm in rooms {
                if rm.bind(&cl) {
                    resumed = Some(rm);
                    break;
                }
            }
            (displaced, resumed)
        };

        if let Some(d) = displaced {
            if !Arc::ptr_eq(&d, &cl) {
                if d.token == cl.token {
                    d.notify_replaced();
                }
                d.kill();
            }
        }

        self.broadcast_players();
        self.send(&cl, json!({"t":"welcome","nick": cl.nick}));
        if let Some(r) = resumed {
            self.send_room(&r, Some(&cl));
        }
    }

    /// 断开时清理：只删自己占的那条，不影响已被顶替后的新连接。
    pub fn detach_client(&self, cl: &Arc<Client>) {
        {
            let mut inner = lock(&self.mu);
            let remove = inner
                .clients
                .get(&cl.nick)
                .map(|cur| Arc::ptr_eq(cur, cl))
                .unwrap_or(false);
            if remove {
                inner.clients.remove(&cl.nick);
            }
            self.mark_gone(&mut inner, cl);
        }
        self.broadcast_players();
    }

    /// 刷新连接的活跃时间（WS 上行 / 长轮询上行都会调用）。
    pub fn touch(&self, cl: &Arc<Client>) {
        cl.touch();
    }

    /// 按 token 找长轮询连接，没有就新建一条并 attach。
    /// `fresh=true` 表示「新开页面 / 刚刷新」的第一次 poll：不复用旧连接，直接新建并 attach。
    pub fn client_for(&self, tok: &str, sess: &Session, fresh: bool) -> Arc<Client> {
        self.reap_stale();
        if !fresh {
            let inner = lock(&self.mu);
            for c in inner.clients.values() {
                // 只复用长轮询连接：同 token 的 WS 连接会被下面的 attach 顶掉
                if c.token == tok && c.poll {
                    c.touch();
                    return c.clone();
                }
            }
        }
        let cl = Client::new_poll(&sess.nick, tok);
        self.attach_client(cl.clone());
        cl
    }

    /// 清掉长时间没来轮询的连接：长轮询没有「连接关闭」事件，
    /// 玩家关掉页面后必须靠这个把座位标记成掉线，否则对手要一直等到回合超时。
    pub fn reap_stale(&self) {
        let mut dead: Vec<Arc<Client>> = Vec::new();
        {
            let mut inner = lock(&self.mu);
            let now = now();
            let stale: Vec<String> = inner
                .clients
                .iter()
                .filter(|(_, c)| {
                    now.duration_since(c.last_seen())
                        .map(|d| d > IDLE_LIMIT)
                        .unwrap_or(false)
                })
                .map(|(nick, _)| nick.clone())
                .collect();
            for nick in stale {
                if let Some(c) = inner.clients.remove(&nick) {
                    dead.push(c);
                }
            }
            for c in &dead {
                self.mark_gone(&mut inner, c);
            }
        }
        for c in &dead {
            c.kill();
        }
        if !dead.is_empty() {
            self.broadcast_players();
        }
    }

    /// 标记连接断开：只记时间，不立刻判负 —— 给重连留宽限。调用方需持有 `Hub::mu`。
    pub(crate) fn mark_gone(&self, inner: &mut HubInner, c: &Arc<Client>) {
        if let Some(sr) = c.spec_room() {
            {
                let mut g = lock(&sr.inner);
                g.specs.retain(|sp| !Arc::ptr_eq(sp, c));
            }
            c.set_spec_room(None);
        }
        let Some(r) = c.room() else { return };
        {
            let mut g = lock(&r.inner);
            for i in 0..2 {
                if g.clients[i]
                    .as_ref()
                    .map(|x| Arc::ptr_eq(x, c))
                    .unwrap_or(false)
                {
                    g.clients[i] = None;
                    g.gone_at[i] = Some(now());
                }
            }
            let empty = g.clients[0].is_none() && g.clients[1].is_none();
            if g.state == "waiting" || empty {
                g.state = "done".to_string();
                inner.rooms.remove(&r.id);
            }
        }
        c.set_room(None);
    }

    // ---------------------------------------------------------------- 聊天

    fn do_chat(&self, c: &Arc<Client>, raw: &str) {
        let text = raw.trim();
        if text.is_empty() {
            return;
        }
        let text: String = text.chars().take(CHAT_MAX_RUNES).collect();
        if !c.allow_chat(now()) {
            self.send_err(c, "发得太快了，歇一下再发");
            return;
        }
        let r = c.room().or_else(|| c.spec_room());
        let Some(r) = r else {
            self.send_err(c, "先进入对局或观战才能聊天");
            return;
        };
        self.broadcast_chat(&r, c, text);
    }

    /// 把一条消息发给房间里的两名玩家和所有观战者。
    /// by 由服务端按座位算（观战为 -1），不接受客户端自报，避免冒充对手。
    fn broadcast_chat(&self, r: &Arc<Room>, from: &Arc<Client>, text: String) {
        let (by, targets) = {
            let g = lock(&r.inner);
            let mut by = -1;
            let mut targets: Vec<Arc<Client>> = Vec::with_capacity(2 + g.specs.len());
            for (i, slot) in g.clients.iter().enumerate() {
                if let Some(cl) = slot {
                    if Arc::ptr_eq(cl, from) {
                        by = i as i32;
                    }
                    targets.push(cl.clone());
                }
            }
            targets.extend(g.specs.iter().cloned());
            (by, targets)
        };
        let msg = json!({"t":"chat","by": by, "name": from.nick, "text": text, "at": now_ms()});
        for t in targets {
            self.send(&t, msg.clone());
        }
    }

    // ---------------------------------------------------------------- 消息入口

    pub fn handle(&self, c: &Arc<Client>, data: &[u8]) {
        let msg: InMsg = match serde_json::from_slice(data) {
            Ok(m) => m,
            Err(_) => {
                self.send_err(c, "消息格式不对");
                return;
            }
        };
        match msg.t.unwrap_or_default().as_str() {
            "ping" => self.send(c, json!({"t":"pong"})),
            "invite" => self.do_invite(
                c,
                msg.to.unwrap_or_default(),
                msg.turn_sec.unwrap_or(0),
                msg.continue_on_hit,
            ),
            "invite.reply" => {
                self.do_invite_reply(c, msg.id.unwrap_or_default(), msg.accept.unwrap_or(false))
            }
            "room.create" => self.do_create(c, msg.turn_sec.unwrap_or(0), msg.continue_on_hit),
            "room.join" => self.do_join(c, &msg.code.unwrap_or_default()),
            "room.spectate" => self.do_spectate(c, &msg.code.unwrap_or_default()),
            "room.leave" => self.do_leave(c),
            "shot" => self.do_shot(c, &msg.cell.unwrap_or_default()),
            "placing.set" => self.do_placing_set(c, msg.placements.unwrap_or_default()),
            "placing.ready" => self.do_placing_ready(c, msg.ready.unwrap_or(false)),
            "placing.rand" => self.do_placing_rand(c),
            "chat" => self.do_chat(c, &msg.text.unwrap_or_default()),
            _ => {}
        }
    }

    /// 释放「上一局已结束但还没点离开」的占位。调用方必须持有 `Hub::mu`。
    fn free_if_done_locked(&self, inner: &mut HubInner, c: &Arc<Client>) {
        if let Some(sr) = c.spec_room() {
            {
                let mut g = lock(&sr.inner);
                g.specs.retain(|sp| !Arc::ptr_eq(sp, c));
            }
            c.set_spec_room(None);
        }
        let Some(r) = c.room() else { return };
        {
            let mut g = lock(&r.inner);
            if g.state == "playing" || g.state == "placing" {
                return; // 正在打或正在布阵，绝不释放
            }
            for i in 0..2 {
                if g.clients[i]
                    .as_ref()
                    .map(|x| Arc::ptr_eq(x, c))
                    .unwrap_or(false)
                {
                    g.clients[i] = None;
                    g.tokens[i].clear();
                }
            }
            if g.clients[0].is_none() && g.clients[1].is_none() {
                inner.rooms.remove(&r.id);
            }
        }
        c.set_room(None);
    }

    fn do_invite(&self, c: &Arc<Client>, to: String, turn_sec: i32, cont: Option<bool>) {
        if to.is_empty() || to == c.nick {
            self.send_err(c, "选一个对手吧");
            return;
        }
        let (id, target) = {
            let mut inner = lock(&self.mu);
            self.free_if_done_locked(&mut inner, c);
            let Some(target) = inner.clients.get(&to).cloned() else {
                drop(inner);
                self.send_err(c, "对方不在线");
                return;
            };
            self.free_if_done_locked(&mut inner, &target);
            if c.room().is_some() || target.room().is_some() {
                drop(inner);
                self.send_err(c, "你或对方正在对局中");
                return;
            }
            let id = random_token(6);
            inner.invites.insert(
                id.clone(),
                Invite {
                    id: id.clone(),
                    from: c.nick.clone(),
                    to: to.clone(),
                    turn_sec: clamp_turn(turn_sec),
                    continue_on_hit: cont.unwrap_or(false),
                    expires: now() + INVITE_TTL,
                },
            );
            (id, target)
        };
        self.send(&target, json!({"t":"invite","id": id, "from": c.nick}));
        self.send(c, json!({"t":"invite.sent","to": to}));
    }

    fn do_invite_reply(&self, c: &Arc<Client>, id: String, accept: bool) {
        let mut inner = lock(&self.mu);
        self.free_if_done_locked(&mut inner, c);
        let inv = match inner.invites.get(&id) {
            Some(i) if i.to == c.nick => i.clone(),
            _ => {
                drop(inner);
                self.send_err(c, "邀请已失效");
                return;
            }
        };
        inner.invites.remove(&id);
        let from = inner.clients.get(&inv.from).cloned();
        if let Some(f) = &from {
            self.free_if_done_locked(&mut inner, f);
        }

        if !accept {
            drop(inner);
            if let Some(f) = from {
                self.send(&f, json!({"t":"invite.declined","by": c.nick}));
            }
            return;
        }
        let Some(from) = from else {
            drop(inner);
            self.send_err(c, "对方已经离线了");
            return;
        };
        if from.room().is_some() || c.room().is_some() {
            drop(inner);
            self.send_err(c, "有人已经在别的房间里了");
            return;
        }
        let r = self.new_room_locked(&mut inner, &from, Some(c));
        {
            let mut g = lock(&r.inner);
            g.turn_limit = Duration::from_secs(clamp_turn(inv.turn_sec) as u64);
            g.rules.continue_on_hit = inv.continue_on_hit;
        }
        drop(inner);
        self.begin_placing(&r);
    }

    fn do_create(&self, c: &Arc<Client>, turn_sec: i32, cont: Option<bool>) {
        let r = {
            let mut inner = lock(&self.mu);
            self.free_if_done_locked(&mut inner, c);
            if c.room().is_some() {
                drop(inner);
                self.send_err(c, "你已经在房间里了");
                return;
            }
            let r = self.new_room_locked(&mut inner, c, None);
            {
                let mut g = lock(&r.inner);
                g.turn_limit = Duration::from_secs(clamp_turn(turn_sec) as u64);
                g.rules.continue_on_hit = cont.unwrap_or(false);
            }
            r
        };
        self.send_room(&r, Some(c));
    }

    fn do_join(&self, c: &Arc<Client>, code: &str) {
        let want = code.trim().to_uppercase();
        let (room, waiting) = {
            let mut inner = lock(&self.mu);
            self.free_if_done_locked(&mut inner, c);
            if c.room().is_some() {
                drop(inner);
                self.send_err(c, "你已经在房间里了");
                return;
            }
            let room = inner
                .rooms
                .values()
                .find(|r| r.code.eq_ignore_ascii_case(&want))
                .cloned();
            let Some(room) = room else {
                drop(inner);
                self.send_err(c, "房间不存在，检查一下房间码");
                return;
            };
            let waiting = {
                let mut g = lock(&room.inner);
                let waiting = g.state == "waiting";
                if waiting {
                    g.clients[1] = Some(c.clone());
                    g.tokens[1] = c.token.clone();
                    g.names[1] = c.nick.clone();
                }
                waiting
            };
            (room, waiting)
        };

        if !waiting {
            // 房间满 2 人（或已结束）：直接转为旁观，不再让用户手动点按钮
            self.send(
                c,
                json!({"t":"info","msg":"这局已经开局（2 人满），已自动进入旁观"}),
            );
            self.do_spectate(c, &want);
            return;
        }
        c.set_room(Some(&room));
        self.begin_placing(&room);
    }

    fn do_leave(&self, c: &Arc<Client>) {
        // 观战者退出：只把自己从观战列表里摘掉
        if let Some(sr) = c.spec_room() {
            {
                let mut g = lock(&sr.inner);
                g.specs.retain(|sp| !Arc::ptr_eq(sp, c));
            }
            c.set_spec_room(None);
            self.send(c, json!({"t":"room.left"}));
            self.broadcast_spectate(&sr);
            return;
        }
        let (r_opt, other) = {
            let mut inner = lock(&self.mu);
            let r_opt = c.room();
            let mut other = None;
            if let Some(r) = &r_opt {
                {
                    let mut g = lock(&r.inner);
                    let idx = g
                        .clients
                        .iter()
                        .position(|x| x.as_ref().map(|x| Arc::ptr_eq(x, c)).unwrap_or(false));
                    if let Some(i) = idx {
                        if g.state == "playing" || g.state == "placing" {
                            g.state = "done".to_string();
                            g.winner = 1 - i as i32; // 主动退出算认输
                            g.end_reason = "leave".to_string();
                        }
                        other = g.clients[1 - i].clone();
                        g.clients[i] = None;
                        g.tokens[i].clear();
                    }
                }
                inner.rooms.remove(&r.id);
                c.set_room(None);
            }
            (r_opt, other)
        };
        if let (Some(r), Some(o)) = (&r_opt, &other) {
            self.send(o, json!({"t":"error","msg":"对手离开了房间"}));
            self.send_room(r, Some(o));
        }
        self.broadcast_players();
        self.send(c, json!({"t":"room.left"}));
    }

    fn do_shot(&self, c: &Arc<Client>, cell_name: &str) {
        let Some(room) = c.room() else {
            if c.spec_room().is_some() {
                self.send_err(c, "观战者不能出手，等这局结束再上桌");
            } else {
                self.send_err(c, "你还没有进入房间");
            }
            return;
        };
        let cell = match ParseCell::parse(cell_name) {
            Ok(c) => c,
            Err(e) => {
                self.send_err(c, &e.to_string());
                return;
            }
        };
        let other = {
            let mut g = lock(&room.inner);
            if g.state != "playing" || g.m.is_none() {
                drop(g);
                self.send_err(c, "对局还没开始或已结束");
                return;
            }
            let Some(me) = seat_of(&g, c) else {
                drop(g);
                self.send_err(c, "你不在这个房间里");
                return;
            };
            let turn = g.m.as_ref().map(|m| m.turn()).unwrap_or(0);
            if turn != me as i32 {
                drop(g);
                self.send_err(c, "还没轮到你");
                return;
            }
            let res = match g.m.as_mut().expect("checked above").fire(me as i32, cell) {
                Ok(r) => r,
                Err(e) => {
                    drop(g);
                    self.send_err(c, &e.to_string());
                    return;
                }
            };
            // 每一发（含连击）都重新计时：换手后对方也有完整时限
            g.deadline = Some(now() + g.turn_limit);
            if res.finished {
                g.state = "done".to_string();
                g.winner = res.winner;
                g.end_reason = "win".to_string();
            }
            g.clients[1 - me].clone()
        };

        self.send_room(&room, Some(c));
        if let Some(o) = &other {
            self.send_room(&room, Some(o));
        }
        self.broadcast_spectate(&room);
    }

    // ---------------------------------------------------------------- 房间与推送

    fn new_room_locked(
        &self,
        inner: &mut HubInner,
        a: &Arc<Client>,
        b: Option<&Arc<Client>>,
    ) -> Arc<Room> {
        let id = random_token(8);
        let mut code = random_room_code(ROOM_CODE_LEN);
        while inner.rooms.values().any(|r| r.code == code) {
            code = random_room_code(ROOM_CODE_LEN);
        }
        // 默认每发换人；想要连击的开局时选
        let rules = Rules {
            continue_on_hit: false,
            ..Rules::default()
        };
        let room = Arc::new(Room {
            id: id.clone(),
            code,
            inner: Mutex::new(RoomInner {
                clients: [Some(a.clone()), b.cloned()],
                tokens: [
                    a.token.clone(),
                    b.map(|x| x.token.clone()).unwrap_or_default(),
                ],
                specs: Vec::new(),
                names: [
                    a.nick.clone(),
                    b.map(|x| x.nick.clone()).unwrap_or_default(),
                ],
                gone_at: [None, None],
                m: None,
                turn_limit: Duration::from_secs(DEFAULT_TURN_SEC as u64),
                state: "waiting".to_string(),
                dice: [0, 0],
                placed: [Vec::new(), Vec::new()],
                ready: [false, false],
                place_deadline: None,
                winner: -1,
                end_reason: String::new(),
                deadline: None,
                rules,
            }),
        });
        a.set_room(Some(&room));
        if let Some(b) = b {
            b.set_room(Some(&room));
        }
        inner.rooms.insert(id, room.clone());
        room
    }

    /// 两人就位后进入布阵阶段：棋盘默认空白，飞机由玩家自己摆。
    fn begin_placing(&self, r: &Arc<Room>) {
        let (c0, c1) = {
            let mut g = lock(&r.inner);
            if g.clients[0].is_none() || g.clients[1].is_none() {
                return;
            }
            g.state = "placing".to_string();
            g.placed = [Vec::new(), Vec::new()];
            g.ready = [false, false];
            g.m = None;
            g.winner = -1;
            g.end_reason.clear();
            g.deadline = None;
            g.place_deadline = Some(now() + PLACE_WINDOW);
            (g.clients[0].clone(), g.clients[1].clone())
        };
        self.send_room(r, c0.as_ref());
        self.send_room(r, c1.as_ref());
        self.broadcast_spectate(r);
        self.broadcast_players();
    }

    /// 接收整份布阵（幂等）。按下「开始」后布阵锁定，这里会拒绝修改。
    fn do_placing_set(&self, c: &Arc<Client>, ps: Vec<Placement>) {
        let Some(r) = c.room() else {
            self.send_err(c, "你还没有进入房间");
            return;
        };
        let mut g = lock(&r.inner);
        let Some(me) = seat_of(&g, c) else {
            drop(g);
            self.send_err(c, "你不在这个房间里");
            return;
        };
        if g.state != "placing" {
            drop(g);
            self.send_err(c, "现在不是布阵阶段");
            return;
        }
        if g.ready[me] {
            drop(g);
            self.send_err(c, "布阵已锁定，不能再修改");
            return;
        }
        // 服务端复算校验：既防作弊，也防前端算错。允许「还没摆完」。
        if let Err(e) = Board::validate_placements(g.rules, &ps) {
            let msg = e.to_string();
            drop(g);
            self.send_err(c, &msg);
            self.send_room(&r, Some(c));
            return;
        }
        g.placed[me] = ps;
        drop(g);
        self.send_room(&r, Some(c));
    }

    /// 按「开始」：本局布阵锁定；双方都按下后开局。
    fn do_placing_ready(&self, c: &Arc<Client>, ready: bool) {
        let Some(r) = c.room() else {
            self.send_err(c, "你还没有进入房间");
            return;
        };
        let (c0, c1, both) = {
            let mut g = lock(&r.inner);
            let Some(me) = seat_of(&g, c) else {
                drop(g);
                self.send_err(c, "你不在这个房间里");
                return;
            };
            if g.state != "placing" {
                drop(g);
                self.send_err(c, "现在不是布阵阶段");
                return;
            }
            if ready && g.placed[me].len() as i32 != g.rules.planes {
                let msg = format!("先把 {} 架飞机都放好", g.rules.planes);
                drop(g);
                self.send_err(c, &msg);
                return;
            }
            g.ready[me] = ready;
            let both = g.ready[0] && g.ready[1];
            (g.clients[0].clone(), g.clients[1].clone(), both)
        };
        self.send_room(&r, c0.as_ref());
        self.send_room(&r, c1.as_ref());
        if both {
            self.start_match(&r);
        }
    }

    /// 由服务端生成一份随机布阵（与开局随机同一套算法）。
    fn do_placing_rand(&self, c: &Arc<Client>) {
        let Some(r) = c.room() else {
            self.send_err(c, "你还没有进入房间");
            return;
        };
        let mut g = lock(&r.inner);
        let Some(me) = seat_of(&g, c) else {
            drop(g);
            self.send_err(c, "你不在这个房间里");
            return;
        };
        if g.state != "placing" {
            drop(g);
            self.send_err(c, "现在不是布阵阶段");
            return;
        }
        if g.ready[me] {
            drop(g);
            self.send_err(c, "布阵已锁定，不能再修改");
            return;
        }
        let ps = {
            let mut rng = lock(&self.rng);
            Board::random_placements(g.rules, &mut *rng)
        };
        match ps {
            Ok(ps) => g.placed[me] = ps,
            Err(e) => {
                let msg = e.to_string();
                drop(g);
                self.send_err(c, &msg);
                return;
            }
        }
        drop(g);
        self.send_room(&r, Some(c));
    }

    fn start_match(&self, r: &Arc<Room>) {
        let mut g = lock(&r.inner);
        if g.clients[0].is_none() || g.clients[1].is_none() {
            return;
        }
        let rules = g.rules;
        let mut boards: Vec<Board> = Vec::new();
        let mut err: Option<String> = None;
        {
            let mut rng = lock(&self.rng);
            for slot in g.placed.iter_mut() {
                if slot.is_empty() {
                    // 超时没布阵的，服务端补一份随机，保证一定能开局
                    match Board::random_placements(rules, &mut *rng) {
                        Ok(ps) => *slot = ps,
                        Err(e) => {
                            err = Some(e.to_string());
                            break;
                        }
                    }
                }
                match Board::build_from(rules, slot) {
                    Ok(b) => boards.push(b),
                    Err(e) => {
                        err = Some(e.to_string());
                        break;
                    }
                }
            }
        }
        // 掷骰子争先手：点数大的先手，平局在服务端重掷（玩家看不到）。
        // 点数随原有 room 消息一起下发，不多发一条。
        let (d0, d1) = {
            let f = lock(&self.dice_fn);
            f()
        };
        let first = if d1 > d0 { 1 } else { 0 };
        g.dice = [d0, d1];
        let mut m_opt: Option<Match> = None;
        if err.is_none() {
            if boards.len() == 2 {
                let mut it = boards.into_iter();
                let b0 = it.next().expect("len 2");
                let b1 = it.next().expect("len 2");
                match Match::new(rules, b0, b1, first) {
                    Ok(m) => m_opt = Some(m),
                    Err(e) => err = Some(e.to_string()),
                }
            } else {
                err = Some("建局失败".to_string());
            }
        }
        if err.is_none() {
            g.m = m_opt;
            g.state = "playing".to_string();
            g.place_deadline = None;
            g.deadline = Some(now() + g.turn_limit); // 开局计时
        }
        let c0 = g.clients[0].clone();
        let c1 = g.clients[1].clone();
        drop(g);

        if let Some(msg) = err {
            // 兜底：布阵是校验过的，正常不会到这里；万一失败就解锁让玩家重摆
            {
                let mut g = lock(&r.inner);
                g.ready = [false, false];
            }
            for ci in [&c0, &c1].into_iter().flatten() {
                self.send_err(ci, &format!("开局失败：{msg}"));
                self.send_room(r, Some(ci));
            }
            return;
        }
        self.send_room(r, c0.as_ref());
        self.send_room(r, c1.as_ref());
        self.broadcast_spectate(r);
        self.broadcast_players();
    }

    /// 给某个座位推一份房间快照（按视角裁剪：对局中永远不带对方布阵）。
    pub fn send_room(&self, r: &Arc<Room>, c: Option<&Arc<Client>>) {
        let Some(c) = c else { return };
        let view = {
            let g = lock(&r.inner);
            let Some(me) = seat_of(&g, c) else { return };
            let mut v = RoomView {
                id: r.id.clone(),
                code: r.code.clone(),
                state: g.state.clone(),
                me: me as i32,
                names: g.names.clone(),
                winner: g.winner,
                reason: g.end_reason.clone(),
                turn_sec: g.turn_limit.as_secs() as i32,
                continue_on_hit: g.rules.continue_on_hit,
                placed: g.placed[me].clone(),
                my_ready: g.ready[me],
                opp_ready: g.ready[1 - me],
                ..RoomView::default()
            };
            if g.dice[0] > 0 {
                v.my_dice = g.dice[me];
                v.opp_dice = g.dice[1 - me];
            }
            if let Some(d) = g.deadline {
                v.deadline_ms = epoch_ms(d);
            }
            if g.state == "placing" {
                if let Some(pd) = g.place_deadline {
                    v.place_deadline_ms = epoch_ms(pd);
                }
            }
            // 布阵阶段：按已确认的布阵展开每架飞机的格子（还没布阵就是空）
            if g.m.is_none() {
                v.my_planes = plane_views(&g.placed[me], None);
                for p in &v.my_planes {
                    v.my_cells.extend(p.cells.iter().cloned());
                }
            }
            if let Some(m) = &g.m {
                v.turn = m.turn();
                v.finished = m.finished();
                v.alive = [m.alive(0), m.alive(1)];
                let mine = m.board(me);
                let mut alive: Vec<bool> = Vec::with_capacity(mine.count());
                for i in 0..mine.count() {
                    let p = mine.plane(i).expect("index in range");
                    alive.push(!p.dead());
                    for &cell in p.cells.iter() {
                        v.my_cells.push(cell.name());
                    }
                }
                v.my_planes = plane_views(&g.placed[me], Some(&alive));
                for mv in m.moves() {
                    let mk = Mark {
                        cell: mv.cell.name(),
                        fb: mv.fb.as_str().to_string(),
                        by: mv.by,
                    };
                    if mv.by == me as i32 {
                        v.enemy_marks.push(mk);
                    } else {
                        v.my_marks.push(mk);
                    }
                }
                if let Some(last) = m.moves().last() {
                    v.last_shot = Some(Mark {
                        cell: last.cell.name(),
                        fb: last.fb.as_str().to_string(),
                        by: last.by,
                    });
                }
                // 对局结束（打赢 / 超时 / 掉线 / 对手退出）就亮牌。
                // 只在 state=done 时填充，对局中的任何一帧都不带这个字段。
                if g.state == "done" {
                    v.opp_planes = board_plane_views(m.board(1 - me));
                }
            }
            v
        };

        self.send(c, json!({"t":"room","room": view}));
    }

    pub fn send(&self, c: &Arc<Client>, payload: Value) {
        if let Ok(b) = serde_json::to_vec(&payload) {
            c.send(b);
        }
    }

    pub fn send_err(&self, c: &Arc<Client>, msg: &str) {
        self.send(c, json!({"t":"error","msg": msg}));
    }

    fn broadcast_players(&self) {
        let (mut list, targets) = {
            let inner = lock(&self.mu);
            let list: Vec<PlayerInfo> = inner
                .clients
                .values()
                .map(|c| PlayerInfo {
                    nick: c.nick.clone(),
                    online: true,
                    me: false,
                    busy: c.room().is_some(),
                })
                .collect();
            let targets: Vec<Arc<Client>> = inner.clients.values().cloned().collect();
            (list, targets)
        };
        // 在线列表按昵称排序，稳定一些
        list.sort_by(|a, b| a.nick.cmp(&b.nick));
        for c in targets {
            let cp: Vec<PlayerInfo> = list
                .iter()
                .map(|p| PlayerInfo {
                    me: p.nick == c.nick,
                    ..p.clone()
                })
                .collect();
            self.send(&c, json!({"t":"players","list": cp}));
        }
    }

    /// 处理邀请过期、掉线宽限期、布阵超时与回合超时，由 main 每秒调用一次。
    pub fn tick(&self) {
        let now = now();
        let rooms: Vec<Arc<Room>> = {
            let mut inner = lock(&self.mu);
            let expired: Vec<String> = inner
                .invites
                .iter()
                .filter(|(_, inv)| now > inv.expires)
                .map(|(id, _)| id.clone())
                .collect();
            for id in expired {
                if let Some(inv) = inner.invites.remove(&id) {
                    if let Some(from) = inner.clients.get(&inv.from) {
                        self.send(from, json!({"t":"invite.expired","to": inv.to}));
                    }
                }
            }
            inner.rooms.values().cloned().collect()
        };

        for r in rooms {
            let mut g = lock(&r.inner);
            let mut changed = false;
            let mut reason = "";
            let mut start_now = false;

            if g.state == "playing" {
                // 1) 掉线超过宽限期 → 判负
                for i in 0..2 {
                    if g.clients[i].is_none() {
                        if let Some(gt) = g.gone_at[i] {
                            if now
                                .duration_since(gt)
                                .map(|d| d > OFFLINE_GRACE)
                                .unwrap_or(false)
                            {
                                g.state = "done".to_string();
                                g.winner = 1 - i as i32;
                                g.end_reason = "offline".to_string();
                                changed = true;
                                reason = "offline";
                            }
                        }
                    }
                }
                // 2) 回合超时 → 当前出手方判负
                if !changed {
                    if let Some(dl) = g.deadline {
                        if now > dl {
                            let turn = g.m.as_ref().map(|m| m.turn()).unwrap_or(0);
                            g.state = "done".to_string();
                            g.winner = 1 - turn;
                            g.end_reason = "timeout".to_string();
                            g.deadline = None;
                            changed = true;
                            reason = "timeout";
                        }
                    }
                }
            }
            if g.state == "placing" {
                // 1) 掉线超过宽限期 → 判负（和开局后一致）
                for i in 0..2 {
                    if g.clients[i].is_none() {
                        if let Some(gt) = g.gone_at[i] {
                            if now
                                .duration_since(gt)
                                .map(|d| d > OFFLINE_GRACE)
                                .unwrap_or(false)
                            {
                                g.state = "done".to_string();
                                g.winner = 1 - i as i32;
                                g.end_reason = "offline".to_string();
                                changed = true;
                                reason = "offline";
                            }
                        }
                    }
                }
                // 2) 布阵超时：没按「开始」的一方自动随机布阵，避免房间卡死
                if g.state == "placing" {
                    if let Some(pd) = g.place_deadline {
                        if now > pd {
                            for i in 0..2 {
                                if g.ready[i] {
                                    continue;
                                }
                                let rules = g.rules;
                                let ps = {
                                    let mut rng = lock(&self.rng);
                                    Board::random_placements(rules, &mut *rng)
                                };
                                if let Ok(ps) = ps {
                                    if g.placed[i].is_empty() {
                                        g.placed[i] = ps;
                                    }
                                    g.ready[i] = true;
                                }
                            }
                            g.place_deadline = None;
                            start_now = g.ready[0] && g.ready[1];
                        }
                    }
                }
            }
            let c0 = g.clients[0].clone();
            let c1 = g.clients[1].clone();
            let empty = c0.is_none() && c1.is_none();
            let dead = g.state == "done" && empty;
            let winner = g.winner;
            drop(g);

            if start_now {
                self.start_match(&r);
                continue;
            }
            if changed {
                let msg = json!({"t":"timeout","reason": reason, "winner": winner});
                for ci in [&c0, &c1].into_iter().flatten() {
                    self.send(ci, msg.clone());
                    self.send_room(&r, Some(ci));
                }
            }
            if dead {
                lock(&self.mu).rooms.remove(&r.id);
            }
        }
    }

    // ---------------------------------------------------------------- 观战

    fn do_spectate(&self, c: &Arc<Client>, code: &str) {
        let want = code.trim().to_uppercase();
        if want.is_empty() {
            self.send_err(c, "请输入房间码");
            return;
        }
        let room = {
            let inner = lock(&self.mu);
            let found = inner
                .rooms
                .values()
                .find(|r| r.code.eq_ignore_ascii_case(&want))
                .cloned();
            let Some(room) = found else {
                drop(inner);
                self.send_err(c, "找不到这个房间（可能已经结束）");
                return;
            };
            {
                let mut g = lock(&room.inner);
                if g.specs.len() >= 20 {
                    drop(g);
                    drop(inner);
                    self.send_err(c, "观战人数已满");
                    return;
                }
                g.specs.push(c.clone());
            }
            room
        };
        c.set_spec_room(Some(&room));
        self.broadcast_spectate(&room); // 新观战者也在列表里，一次广播即可
    }

    fn broadcast_spectate(&self, r: &Arc<Room>) {
        let specs: Vec<Arc<Client>> = {
            let g = lock(&r.inner);
            g.specs.clone()
        };
        for sp in specs {
            self.send_spectate(r, &sp);
        }
    }

    fn send_spectate(&self, r: &Arc<Room>, c: &Arc<Client>) {
        let v = {
            let g = lock(&r.inner);
            let mut v = SpectateView {
                code: r.code.clone(),
                names: g.names.clone(),
                state: g.state.clone(),
                turn: -1,
                winner: g.winner,
                viewers: g.specs.len() as i32,
                ..SpectateView::default()
            };
            if let Some(m) = &g.m {
                v.turn = m.turn();
                v.finished = m.finished();
                v.alive = [m.alive(0), m.alive(1)];
                for mv in m.moves() {
                    v.shots.push(Mark {
                        cell: mv.cell.name(),
                        fb: mv.fb.as_str().to_string(),
                        by: mv.by,
                    });
                }
                if m.finished() {
                    for (p, reveal) in v.reveal.iter_mut().enumerate() {
                        let b = m.board(p);
                        for pl in b.planes() {
                            for &cell in pl.cells.iter() {
                                reveal.push(cell.name());
                            }
                        }
                    }
                }
            } else {
                v.alive = [3, 3];
            }
            v
        };
        self.send(c, json!({"t":"spectate","spectate": v}));
    }
}

fn plane_views(ps: &[Placement], alive: Option<&[bool]>) -> Vec<PlaneView> {
    let mut out = Vec::with_capacity(ps.len());
    for (i, p) in ps.iter().enumerate() {
        let Ok(cells) = shape_cells(p.row, p.col, p.orient) else {
            continue;
        };
        let mut pv = PlaneView {
            cells: cells.iter().map(|c| c.name()).collect(),
            head: cells[0].name(),
            alive: true,
        };
        if let Some(a) = alive {
            if i < a.len() {
                pv.alive = a[i];
            }
        }
        out.push(pv);
    }
    out
}

// ---------------------------------------------------------------- 视图 / 入站消息

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}
fn is_zero_i32(v: &i32) -> bool {
    *v == 0
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct RoomView {
    pub id: String,
    pub code: String,
    pub state: String,
    pub me: i32,
    pub names: [String; 2],
    pub turn: i32,
    pub finished: bool,
    pub winner: i32,
    pub alive: [i32; 2],
    pub my_cells: Vec<String>,
    pub my_marks: Vec<Mark>,
    pub enemy_marks: Vec<Mark>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_shot: Option<Mark>,
    pub deadline_ms: i64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reason: String,
    pub turn_sec: i32,
    pub continue_on_hit: bool,

    // 布阵阶段
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub placed: Vec<Placement>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub my_planes: Vec<PlaneView>,
    pub my_ready: bool,
    pub opp_ready: bool,
    #[serde(skip_serializing_if = "is_zero_i64")]
    pub place_deadline_ms: i64,

    // 开局掷骰子（开局动画用，按视角给点数）
    #[serde(skip_serializing_if = "is_zero_i32")]
    pub my_dice: i32,
    #[serde(skip_serializing_if = "is_zero_i32")]
    pub opp_dice: i32,

    // 亮牌：只有对局结束后才有值，对局中永远为空（不能提前泄露布阵）
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub opp_planes: Vec<PlaneView>,
}

impl Default for RoomView {
    fn default() -> Self {
        RoomView {
            id: String::new(),
            code: String::new(),
            state: String::new(),
            me: 0,
            names: [String::new(), String::new()],
            turn: -1,
            finished: false,
            winner: -1,
            alive: [0, 0],
            my_cells: Vec::new(),
            my_marks: Vec::new(),
            enemy_marks: Vec::new(),
            last_shot: None,
            deadline_ms: 0,
            reason: String::new(),
            turn_sec: 0,
            continue_on_hit: false,
            placed: Vec::new(),
            my_planes: Vec::new(),
            my_ready: false,
            opp_ready: false,
            place_deadline_ms: 0,
            my_dice: 0,
            opp_dice: 0,
            opp_planes: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct SpectateView {
    pub code: String,
    pub names: [String; 2],
    pub state: String,
    pub turn: i32,
    pub finished: bool,
    pub winner: i32,
    pub alive: [i32; 2],
    /// 公共信息：谁打了哪格、结果
    pub shots: Vec<Mark>,
    /// 结束后才给出双方布阵
    pub reveal: [Vec<String>; 2],
    pub viewers: i32,
}

impl Default for SpectateView {
    fn default() -> Self {
        SpectateView {
            code: String::new(),
            names: [String::new(), String::new()],
            state: String::new(),
            turn: -1,
            finished: false,
            winner: -1,
            alive: [0, 0],
            shots: Vec::new(),
            reveal: [Vec::new(), Vec::new()],
            viewers: 0,
        }
    }
}

/// 入站消息（与 Go 版内联 struct 的字段一一对应；缺省 / null 都退化为零值）。
#[derive(Deserialize, Default)]
struct InMsg {
    #[serde(default)]
    t: Option<String>,
    #[serde(default)]
    to: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    cell: Option<String>,
    #[serde(default)]
    accept: Option<bool>,
    #[serde(default)]
    turn_sec: Option<i32>,
    #[serde(default)]
    continue_on_hit: Option<bool>,
    #[serde(default)]
    placements: Option<Vec<Placement>>,
    #[serde(default)]
    ready: Option<bool>,
    #[serde(default)]
    text: Option<String>,
}
