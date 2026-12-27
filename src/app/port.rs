//! 独立端口管理器：运行时热开关对外监听；端口被占用时在 28000–28099 内自动顺延。

use std::fmt;
use std::sync::Mutex;

use axum::Router;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// 端口被占用时的自动顺延范围与尝试次数
pub const FALLBACK_ATTEMPTS: i32 = 20;
pub const FALLBACK_LO: i32 = 28000;
pub const FALLBACK_HI: i32 = 28099;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortError {
    /// 端口号不合法
    Invalid(String),
    /// 端口被占用（且不允许顺延，或顺延区间也没位置）
    AddrInUse(String),
    /// 其它监听错误
    Other(String),
    /// 顺延区间内也没找到可用端口
    Exhausted(String),
}

impl fmt::Display for PortError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PortError::Invalid(m)
            | PortError::AddrInUse(m)
            | PortError::Other(m)
            | PortError::Exhausted(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for PortError {}

impl PortError {
    /// 是否属于「端口被占用」类错误。
    pub fn is_addr_in_use(&self) -> bool {
        matches!(self, PortError::AddrInUse(_))
    }
}

/// 判断绑定失败是否因为端口已被占用（各平台错误文案不同）。
pub fn is_addr_in_use(err: &std::io::Error) -> bool {
    if err.kind() == std::io::ErrorKind::AddrInUse {
        return true;
    }
    let msg = err.to_string().to_lowercase();
    [
        "address already in use",
        "only one usage of each socket address",
        "in use",
    ]
    .iter()
    .any(|s| msg.contains(s))
}

#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(default)]
pub struct PortStatus {
    pub listening: bool,
    pub addr: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
}

#[derive(Default)]
struct Inner {
    listening: bool,
    addr: String,
    last_err: Option<String>,
    stop: Option<watch::Sender<bool>>,
    task: Option<JoinHandle<()>>,
}

/// 管理「独立端口对外访问」这个可选监听器，支持运行时热开关。
#[derive(Default)]
pub struct PortManager {
    inner: Mutex<Inner>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl PortManager {
    pub fn new() -> PortManager {
        PortManager::default()
    }

    pub fn status(&self) -> PortStatus {
        let inner = lock(&self.inner);
        PortStatus {
            listening: inner.listening,
            addr: inner.addr.clone(),
            error: inner.last_err.clone().unwrap_or_default(),
        }
    }

    /// 按配置开启/关闭端口监听；重复调用是幂等的。
    pub fn apply(&self, enabled: bool, port: i32, router: Router) -> Result<(), PortError> {
        self.apply_with_fallback(enabled, port, router, 0)
            .map(|_| ())
    }

    /// 开启端口；被占用时在 [28000, 28099] 内从 port+1 顺延，最多尝试 attempts 次。
    /// 返回值 `(actual, switched_from)`：actual 为实际监听端口，switched_from 为原端口（0 表示没切换）。
    pub fn apply_with_fallback(
        &self,
        enabled: bool,
        port: i32,
        router: Router,
        attempts: i32,
    ) -> Result<(i32, i32), PortError> {
        let mut inner = lock(&self.inner);

        if !enabled {
            stop_locked(&mut inner);
            return Ok((port, 0));
        }
        if !(1..=65535).contains(&port) {
            let msg = format!("端口号 {port} 不合法");
            inner.last_err = Some(msg.clone());
            return Err(PortError::Invalid(msg));
        }

        let addr = format!(":{port}");
        if inner.listening && inner.addr == addr {
            return Ok((port, 0)); // 已经在监听了
        }

        // 1) 先试用户指定的端口
        let first_err = match try_listen_locked(&mut inner, port, &router) {
            Ok(()) => return Ok((port, 0)),
            Err(e) => e,
        };
        let in_use = is_addr_in_use(&first_err);
        if !in_use || attempts <= 0 {
            let msg = format!("监听 {addr} 失败: {first_err}");
            inner.last_err = Some(msg.clone());
            return Err(if in_use {
                PortError::AddrInUse(msg)
            } else {
                PortError::Other(msg)
            });
        }

        // 2) 被占用：向后找第一个能绑上的端口
        for i in 1..=attempts {
            let cand = port + i;
            if !(FALLBACK_LO..=FALLBACK_HI).contains(&cand) {
                continue;
            }
            if try_listen_locked(&mut inner, cand, &router).is_ok() {
                return Ok((cand, port));
            }
        }

        let msg =
            format!("端口 {port} 已被占用，{FALLBACK_LO}-{FALLBACK_HI} 范围内也没找到可用端口");
        inner.last_err = Some(msg.clone());
        Err(PortError::Exhausted(msg))
    }

    /// 关闭端口监听（已经在进行的连接会被断开；网关入口不受影响）。
    pub fn stop(&self) {
        let mut inner = lock(&self.inner);
        stop_locked(&mut inner);
    }
}

fn stop_locked(inner: &mut Inner) {
    if let Some(sd) = inner.stop.take() {
        let _ = sd.send(true);
    }
    if let Some(task) = inner.task.take() {
        task.abort();
    }
    inner.listening = false;
    inner.addr.clear();
}

/// 尝试监听指定端口并接管服务（调用方已持有锁）。
fn try_listen_locked(inner: &mut Inner, port: i32, router: &Router) -> std::io::Result<()> {
    let addr = format!(":{port}");
    let bind_addr = format!("0.0.0.0:{port}");
    let std_ln = std::net::TcpListener::bind(&bind_addr)?;
    std_ln.set_nonblocking(true)?;
    let ln = tokio::net::TcpListener::from_std(std_ln)?;

    stop_locked(inner);
    let (sd_tx, mut sd_rx) = watch::channel(false);
    let router = router.clone();
    let task = tokio::spawn(async move {
        let serve = axum::serve(ln, router).with_graceful_shutdown(async move {
            let _ = sd_rx.changed().await;
        });
        let _ = serve.await;
    });
    inner.listening = true;
    inner.addr = addr;
    inner.last_err = None;
    inner.stop = Some(sd_tx);
    inner.task = Some(task);
    Ok(())
}
