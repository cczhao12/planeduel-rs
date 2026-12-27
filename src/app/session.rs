//! 游客会话与昵称占位：昵称全局唯一，靠 Cookie / X-Session 里的 token 认人。

use std::collections::HashMap;
use std::fmt;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use rand::RngCore;
use serde::Serialize;

use super::config::random_token;
use super::now;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionError {
    NickTaken,
    NickInvalid,
    Expired,
}

impl fmt::Display for SessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SessionError::NickTaken => f.write_str("这个昵称已经有人用了，换一个吧"),
            SessionError::NickInvalid => {
                f.write_str("昵称只能 2-12 个字，可用中英文、数字、下划线和短横线")
            }
            SessionError::Expired => f.write_str("会话已过期，请重新设置昵称"),
        }
    }
}

impl std::error::Error for SessionError {}

const RESERVED_NICKS: &[&str] = &[
    "admin",
    "administrator",
    "root",
    "system",
    "sys",
    "管理员",
    "系统",
    "官方",
    "客服",
    "匿名",
    "游客",
];

/// 飞牛网关进来的固定昵称（用户仍可自行改名）。
pub const ADMIN_NICK: &str = "管理员";

/// 飞牛网关用户被占位时的昵称兜底。
const FNOS_FALLBACK_NICK: &str = "飞牛用户";

/// 一个游客身份：昵称全局唯一，靠 token 认人。
#[derive(Clone, Debug)]
pub struct Session {
    pub token: String,
    pub nick: String,
    pub key: String, // 归一化后的唯一键
    pub created: SystemTime,
    pub seen: SystemTime,
}

pub(crate) struct Inner {
    pub(crate) by_tok: HashMap<String, Session>,
    pub(crate) by_key: HashMap<String, String>, // 唯一键 → token
    pub(crate) by_fnos: HashMap<String, String>, // 飞牛用户名 → token（网关自动登录复用同一个身份）
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn nick_chars_ok(nick: &str) -> bool {
    nick.chars()
        .all(|r| r.is_alphabetic() || r.is_numeric() || r == '_' || r == '-')
}

/// 归一化昵称，返回展示名与唯一键。
pub fn normalize_nick(raw: &str) -> Result<(String, String), SessionError> {
    normalize_nick_ex(raw, false)
}

/// `allow_reserved=true` 时允许使用保留词（网关固定昵称用）。
pub fn normalize_nick_ex(
    raw: &str,
    allow_reserved: bool,
) -> Result<(String, String), SessionError> {
    let nick = raw.trim();
    let n = nick.chars().count();
    if !(2..=12).contains(&n) {
        return Err(SessionError::NickInvalid);
    }
    if !nick_chars_ok(nick) {
        return Err(SessionError::NickInvalid);
    }
    let key = nick.to_lowercase();
    if !allow_reserved && RESERVED_NICKS.contains(&key.as_str()) {
        return Err(SessionError::NickInvalid);
    }
    Ok((nick.to_string(), key))
}

pub struct SessionStore {
    pub(crate) mu: Mutex<Inner>,
    ttl: Duration,
}

impl SessionStore {
    pub fn new(ttl: Duration) -> SessionStore {
        let ttl = if ttl.is_zero() {
            Duration::from_secs(30 * 24 * 3600)
        } else {
            ttl
        };
        SessionStore {
            mu: Mutex::new(Inner {
                by_tok: HashMap::new(),
                by_key: HashMap::new(),
                by_fnos: HashMap::new(),
            }),
            ttl,
        }
    }

    fn ttl(&self) -> Duration {
        self.ttl
    }

    fn gc_locked(&self, inner: &mut Inner) {
        let cut = SystemTime::now().checked_sub(self.ttl());
        let expired: Vec<String> = inner
            .by_tok
            .iter()
            .filter(|(_, s)| cut.is_none_or(|c| s.seen < c))
            .map(|(tok, _)| tok.clone())
            .collect();
        for tok in expired {
            if let Some(sess) = inner.by_tok.remove(&tok) {
                if inner
                    .by_key
                    .get(&sess.key)
                    .map(|t| t == &tok)
                    .unwrap_or(false)
                {
                    inner.by_key.remove(&sess.key);
                }
                inner.by_fnos.retain(|_, t| t != &tok);
            }
        }
    }

    fn create_locked(inner: &mut Inner, nick: &str) -> Result<Session, SessionError> {
        let (disp, key) = normalize_nick(nick)?;
        if inner.by_key.contains_key(&key) {
            return Err(SessionError::NickTaken);
        }
        let now = now();
        let sess = Session {
            token: random_token(24),
            nick: disp,
            key: key.clone(),
            created: now,
            seen: now,
        };
        inner.by_tok.insert(sess.token.clone(), sess.clone());
        inner.by_key.insert(key, sess.token.clone());
        Ok(sess)
    }

    pub fn create(&self, nick: &str) -> Result<Session, SessionError> {
        let mut inner = lock(&self.mu);
        self.gc_locked(&mut inner);
        Self::create_locked(&mut inner, nick)
    }

    /// 按 token 取会话（顺带刷新活跃时间）。
    pub fn get(&self, token: &str) -> Option<Session> {
        if token.is_empty() {
            return None;
        }
        let mut inner = lock(&self.mu);
        let sess = inner.by_tok.get_mut(token)?;
        sess.seen = now();
        Some(sess.clone())
    }

    pub fn rename(&self, token: &str, nick: &str) -> Result<Session, SessionError> {
        let (disp, key) = normalize_nick(nick)?;
        let mut inner = lock(&self.mu);
        self.gc_locked(&mut inner);
        if !inner.by_tok.contains_key(token) {
            return Err(SessionError::Expired);
        }
        if let Some(owner) = inner.by_key.get(&key) {
            if owner != token {
                return Err(SessionError::NickTaken);
            }
        }
        let old_key = inner
            .by_tok
            .get(token)
            .map(|s| s.key.clone())
            .unwrap_or_default();
        if inner
            .by_key
            .get(&old_key)
            .map(|t| t == token)
            .unwrap_or(false)
        {
            inner.by_key.remove(&old_key);
        }
        let sess = inner.by_tok.get_mut(token).expect("checked above");
        sess.nick = disp;
        sess.key = key.clone();
        sess.seen = now();
        let out = sess.clone();
        inner.by_key.insert(key, token.to_string());
        Ok(out)
    }

    pub fn count(&self) -> usize {
        let mut inner = lock(&self.mu);
        self.gc_locked(&mut inner);
        inner.by_tok.len()
    }

    /// 为飞牛网关用户准备身份（同名复用同一个会话，被占用时自动加后缀）。
    pub fn ensure(&self, fnos_name: &str) -> Result<Session, SessionError> {
        let base = sanitize_nick(fnos_name);
        let mut inner = lock(&self.mu);
        self.gc_locked(&mut inner);
        if let Some(tok) = inner.by_fnos.get(&base).cloned() {
            if let Some(sess) = inner.by_tok.get_mut(&tok) {
                sess.seen = now();
                return Ok(sess.clone());
            }
        }
        for i in 0..20 {
            let cand = if i == 0 {
                base.clone()
            } else {
                format!("{base}-{}", i + 1)
            };
            match Self::create_locked(&mut inner, &cand) {
                Ok(sess) => {
                    inner.by_fnos.insert(base.clone(), sess.token.clone());
                    return Ok(sess);
                }
                Err(SessionError::NickTaken) => continue,
                Err(e) => return Err(e),
            }
        }
        Err(SessionError::NickTaken)
    }

    /// 给网关用户固定的「管理员」昵称（不关心是哪个 NAS 账号）。
    /// 优先复用「编号最小且离线」的管理员会话；另一个浏览器进来会得到「管理员2」。
    pub fn create_admin(
        &self,
        online: Option<&dyn Fn(&str) -> bool>,
    ) -> Result<Session, SessionError> {
        let mut inner = lock(&self.mu);
        self.gc_locked(&mut inner);

        let mut reuse: Option<(i32, String)> = None;
        for (key, tok) in inner.by_key.iter() {
            if !is_admin_nick(key) {
                continue;
            }
            let Some(sess) = inner.by_tok.get(tok) else {
                continue;
            };
            if online.map(|f| f(&sess.token)).unwrap_or(false) {
                continue; // 还连着，别抢
            }
            let slot = admin_slot(key);
            if reuse.as_ref().map(|(best, _)| slot < *best).unwrap_or(true) {
                reuse = Some((slot, tok.clone()));
            }
        }
        if let Some((_, tok)) = reuse {
            if let Some(sess) = inner.by_tok.get_mut(&tok) {
                sess.seen = now();
                return Ok(sess.clone());
            }
        }

        for i in 0..20 {
            let cand = if i == 0 {
                ADMIN_NICK.to_string()
            } else {
                format!("{}{}", ADMIN_NICK, i + 1)
            };
            let (disp, key) = normalize_nick_ex(&cand, true)?; // 允许保留词
            if inner.by_key.contains_key(&key) {
                continue;
            }
            let now = now();
            let sess = Session {
                token: random_token(24),
                nick: disp,
                key: key.clone(),
                created: now,
                seen: now,
            };
            inner.by_tok.insert(sess.token.clone(), sess.clone());
            inner.by_key.insert(key, sess.token.clone());
            return Ok(sess);
        }
        Err(SessionError::NickTaken)
    }

    /// 给外网访客自动分配「打飞机 + 0~3 位随机字母数字」的昵称。
    pub fn create_guest(&self) -> Result<Session, SessionError> {
        const ALPHABET: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789";
        for attempt in 0..60usize {
            let n = attempt % 4; // 0、1、2、3 位后缀
            let mut nick = String::from("打飞机");
            if n > 0 {
                let mut b = [0u8; 3];
                rand::rngs::OsRng.fill_bytes(&mut b[..n]);
                for &v in &b[..n] {
                    nick.push(ALPHABET[v as usize % ALPHABET.len()] as char);
                }
            }
            match self.create(&nick) {
                Ok(sess) => return Ok(sess),
                Err(SessionError::NickTaken) => continue,
                Err(e) => return Err(e),
            }
        }
        Err(SessionError::NickTaken)
    }

    /// 返回所有昵称（含离线），在线按活跃时间排序。
    pub fn list(&self, online_within: Duration, self_nick: &str) -> Vec<PlayerView> {
        let mut inner = lock(&self.mu);
        self.gc_locked(&mut inner);
        let now = now();
        let mut out: Vec<PlayerView> = inner
            .by_tok
            .values()
            .map(|sess| {
                let idle = now.duration_since(sess.seen).unwrap_or(Duration::ZERO);
                PlayerView {
                    nick: sess.nick.clone(),
                    online: idle <= online_within,
                    idle_sec: idle.as_secs() as i64,
                    me: sess.nick == self_nick,
                }
            })
            .collect();
        out.sort_by(|a, b| {
            b.online
                .cmp(&a.online)
                .then(a.idle_sec.cmp(&b.idle_sec))
                .then(a.nick.cmp(&b.nick))
        });
        out
    }

    /// 释放「离线超过 grace 且不在对局中」的会话（管理员与游客一视同仁）。
    pub fn reap_idle_sessions(
        &self,
        grace: Duration,
        online: Option<&dyn Fn(&str) -> bool>,
        busy: Option<&dyn Fn(&str) -> bool>,
    ) -> usize {
        let mut inner = lock(&self.mu);
        self.gc_locked(&mut inner);
        let now = now();
        let keys: Vec<String> = inner.by_key.keys().cloned().collect();
        let mut n = 0;
        for key in keys {
            let Some(tok) = inner.by_key.get(&key).cloned() else {
                continue;
            };
            let Some(sess) = inner.by_tok.get(&tok) else {
                continue;
            };
            if online.map(|f| f(&sess.token)).unwrap_or(false) {
                continue; // 还连着，不能动
            }
            if busy.map(|f| f(&sess.token)).unwrap_or(false) {
                continue; // 正在对局/观战，绝不能删
            }
            let idle = now.duration_since(sess.seen).unwrap_or(Duration::ZERO);
            if idle < grace {
                continue; // 离线但还没到宽限期
            }
            inner.by_tok.remove(&tok);
            inner.by_key.remove(&key);
            inner.by_fnos.retain(|_, t| t != &tok);
            n += 1;
        }
        n
    }
}

/// 把飞牛用户名清洗成合法昵称（去掉非法字符、限长、兜底）。
pub fn sanitize_nick(name: &str) -> String {
    let kept: String = name
        .trim()
        .chars()
        .filter(|r| r.is_alphabetic() || r.is_numeric() || *r == '_' || *r == '-')
        .take(10)
        .collect();
    if kept.chars().count() < 2 {
        return FNOS_FALLBACK_NICK.to_string();
    }
    kept
}

fn admin_prefix_lower() -> String {
    ADMIN_NICK.to_lowercase()
}

/// 判断某个昵称键是否属于「管理员」系列（管理员、管理员2、管理员3…）。
pub fn is_admin_nick(key: &str) -> bool {
    let prefix = admin_prefix_lower();
    if key == prefix {
        return true;
    }
    match key.strip_prefix(&prefix) {
        Some(rest) if !rest.is_empty() => rest.chars().all(|r| r.is_ascii_digit()),
        _ => false,
    }
}

/// 解析「管理员N」的序号，管理员=1。
pub fn admin_slot(key: &str) -> i32 {
    let prefix = admin_prefix_lower();
    if key == prefix {
        return 1;
    }
    match key
        .strip_prefix(&prefix)
        .and_then(|s| s.parse::<i32>().ok())
    {
        Some(n) if n > 0 => n,
        _ => 1 << 30,
    }
}

/// 用于「在线玩家」列表。
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct PlayerView {
    pub nick: String,
    pub online: bool,
    pub idle_sec: i64,
    pub me: bool,
}
