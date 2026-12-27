//! 服务端入口：管理口（仅回环）、独立端口（热开关 + 自动顺延）、飞牛网关 unix socket。

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use planeduel::app::config::ConfigStore;
use planeduel::app::hub::Hub;
use planeduel::app::port::PortManager;
use planeduel::app::server::{Channel, Server};
use planeduel::app::session::SessionStore;
use planeduel::app::solo::SoloStore;
use tokio::net::TcpListener;

/// 版本号由 Cargo.toml 注入（当前 1.0.0）。
const VERSION: &str = env!("CARGO_PKG_VERSION");

fn log(msg: impl AsRef<str>) {
    println!(
        "{} {}",
        chrono::Local::now().format("%Y/%m/%d %H:%M:%S"),
        msg.as_ref()
    );
}

fn env_or(key: &str, def: &str) -> String {
    match std::env::var(key) {
        Ok(v) if !v.is_empty() => v,
        _ => def.to_string(),
    }
}

fn usage() -> String {
    [
        "用法: planeduel [选项]",
        "  -data <目录>            数据目录（存 config.json），默认 ./data，可用 PD_DATA 覆盖",
        "  -gateway-prefix <前缀>  飞牛统一网关路径前缀，默认 /app/planeduel，可用 PD_GATEWAY_PREFIX 覆盖",
        "  -admin-listen <地址>    本机管理入口（仅回环地址，留空则关闭），默认 127.0.0.1:8081，可用 PD_ADMIN_LISTEN 覆盖",
    ]
    .join("\n")
}

struct Args {
    data: String,
    prefix: String,
    admin_listen: String,
}

/// 解析 `-flag value` / `-flag=value` / `--flag value` 形式的命令行参数（与 Go flag 包常用写法兼容）。
fn parse_args<I: IntoIterator<Item = String>>(argv: I) -> Result<Args, String> {
    let mut args = Args {
        data: env_or("PD_DATA", "./data"),
        prefix: env_or("PD_GATEWAY_PREFIX", "/app/planeduel"),
        admin_listen: env_or("PD_ADMIN_LISTEN", "127.0.0.1:8081"),
    };
    let argv: Vec<String> = argv.into_iter().collect();
    let mut i = 0;
    while i < argv.len() {
        let a = argv[i].clone();
        if a == "-h" || a == "-help" || a == "--help" {
            return Err(usage());
        }
        let (name, inline) = match a.split_once('=') {
            Some((n, v)) => (n.to_string(), Some(v.to_string())),
            None => (a.clone(), None),
        };
        if !name.starts_with('-') {
            return Err(format!("未知参数: {a}\n{}", usage()));
        }
        let key = name.trim_start_matches('-');
        if !matches!(key, "data" | "gateway-prefix" | "admin-listen") {
            return Err(format!("未知参数: {name}\n{}", usage()));
        }
        let val = match inline {
            Some(v) => v,
            None => {
                i += 1;
                if i >= argv.len() {
                    return Err(format!("参数 {name} 缺少取值"));
                }
                argv[i].clone()
            }
        };
        match key {
            "data" => args.data = val,
            "gateway-prefix" => args.prefix = val,
            "admin-listen" => args.admin_listen = val,
            _ => unreachable!(),
        }
        i += 1;
    }
    Ok(args)
}

async fn wait_for_shutdown() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let args = match parse_args(std::env::args().skip(1)) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };

    if let Err(e) = std::fs::create_dir_all(&args.data) {
        log(format!("创建数据目录失败: {e}"));
        return ExitCode::from(1);
    }

    let cfg_store = match ConfigStore::load(PathBuf::from(&args.data).join("config.json")) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            log(format!("加载配置失败: {e}"));
            return ExitCode::from(1);
        }
    };
    let cfg = cfg_store.get();

    let ttl = Duration::from_secs(cfg.nick_ttl_days.max(1) as u64 * 24 * 3600);
    let sessions = Arc::new(SessionStore::new(ttl));
    let seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(1);
    let solo = Arc::new(SoloStore::new(seed));
    let hub = Hub::new(sessions.clone(), seed);
    let ports = Arc::new(PortManager::new());
    let srv = Server::new(
        cfg_store.clone(),
        sessions.clone(),
        solo.clone(),
        hub.clone(),
        ports.clone(),
        &args.prefix,
    );

    // 每个入口绑定一个「通道」，服务端据此决定是否给管理能力：
    // 端口通道永远没有管理权限，网关通道默认管理员，回环管理口用于恢复。
    let admin_handler = srv.channeled(Channel::Admin);
    let gateway_handler = srv.channeled(Channel::Gateway);

    // 入口 0：本机管理入口（仅回环）。端口关闭时也能进设置面板，网关故障时还能救急。
    if !args.admin_listen.is_empty() {
        match TcpListener::bind(&args.admin_listen).await {
            Ok(ln) => {
                let shown = ln
                    .local_addr()
                    .map(|a| a.to_string())
                    .unwrap_or_else(|_| args.admin_listen.clone());
                tokio::spawn(async move {
                    if let Err(e) = axum::serve(ln, admin_handler).await {
                        log(format!("[管理] 服务退出: {e}"));
                    }
                });
                log(format!("[管理] 本机入口 http://{shown}（仅回环地址）"));
            }
            Err(e) => log(format!("[管理] 监听 {} 失败: {e}", args.admin_listen)),
        }
    }

    // 入口 1：独立端口（受设置面板开关控制，默认关闭；被占用时自动顺延到 28000-28099）
    let (st, actual_port, switched, notice) = srv.apply_port_config();
    if st.listening && switched > 0 {
        log(format!("[端口] {notice}，实际监听 :{actual_port}"));
    } else if st.listening {
        log(format!("[端口] 已监听 :{actual_port}（对外可直连）"));
    } else if !notice.is_empty() {
        log(format!("[端口] {notice}"));
    } else {
        log("[端口] 对外访问已关闭（仅飞牛网关可用）");
    }

    // 入口 2：飞牛统一网关（仅当部署在 fnOS 上时存在 TRIM_APPDEST）
    #[cfg(unix)]
    {
        match std::env::var("TRIM_APPDEST") {
            Ok(dest) if !dest.is_empty() => {
                use std::os::unix::fs::PermissionsExt;
                let sock = std::path::Path::new(&dest).join("app.sock");
                let _ = std::fs::remove_file(&sock);
                match tokio::net::UnixListener::bind(&sock) {
                    Ok(ln) => {
                        if let Err(e) =
                            std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o660))
                        {
                            log(format!("[网关] 设置 socket 权限失败: {e}"));
                        }
                        let prefix = args.prefix.clone();
                        tokio::spawn(async move {
                            if let Err(e) = axum::serve(ln, gateway_handler).await {
                                log(format!("[网关] 服务退出: {e}"));
                            }
                        });
                        log(format!("[网关] 已监听 {}（前缀 {prefix}）", sock.display()));
                    }
                    Err(e) => log(format!("[网关] 监听 {} 失败: {e}", sock.display())),
                }
            }
            _ => log("[网关] 未检测到 TRIM_APPDEST，跳过网关入口（本地开发模式）"),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = gateway_handler;
        if std::env::var("TRIM_APPDEST")
            .map(|v| !v.is_empty())
            .unwrap_or(false)
        {
            log("[网关] 当前平台不支持 unix socket，跳过网关入口");
        } else {
            log("[网关] 未检测到 TRIM_APPDEST，跳过网关入口（本地开发模式）");
        }
    }

    // 每秒检查：邀请过期、回合超时判负
    {
        let hub = hub.clone();
        tokio::spawn(async move {
            let mut t = tokio::time::interval_at(
                tokio::time::Instant::now() + Duration::from_secs(1),
                Duration::from_secs(1),
            );
            loop {
                t.tick().await;
                hub.tick();
            }
        });
    }

    // 昵称回收：离线超过 10 分钟且不在对局中的会话会被释放（每分钟扫一次）
    {
        let srv = srv.clone();
        tokio::spawn(async move {
            let period = Duration::from_secs(60);
            let mut t = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
            loop {
                t.tick().await;
                let n = srv.reap_idle_sessions(Duration::from_secs(10 * 60));
                if n > 0 {
                    log(format!("[GC] 释放了 {n} 个空闲昵称（离线超过 10 分钟）"));
                }
            }
        });
    }

    // 定时清理：过期练习局 + 顺手触发昵称过期回收
    {
        let solo = solo.clone();
        let sessions = sessions.clone();
        tokio::spawn(async move {
            let period = Duration::from_secs(5 * 60);
            let mut t = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
            loop {
                t.tick().await;
                let n = solo.gc(Duration::from_secs(2 * 3600));
                if n > 0 {
                    log(format!("[GC] 清理了 {n} 局过期对局"));
                }
                let _ = sessions.count();
            }
        });
    }

    log(format!("版本: {VERSION}"));
    log("管理权限：仅飞牛网关入口（无口令）");
    if cfg.public_port_enabled {
        log(format!("直连地址: http://<NAS-IP>:{}", cfg.public_port));
    }

    wait_for_shutdown().await;
    log("收到退出信号，正在关闭…");
    ports.stop();
    hub.close();
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_args_supports_go_style_flags() {
        let a = parse_args([
            "-data".to_string(),
            "d1".to_string(),
            "--gateway-prefix=/gw".to_string(),
            "-admin-listen".to_string(),
            "127.0.0.1:9".to_string(),
        ])
        .expect("parse");
        assert_eq!(a.data, "d1");
        assert_eq!(a.prefix, "/gw");
        assert_eq!(a.admin_listen, "127.0.0.1:9");

        let b = parse_args(["-admin-listen".to_string(), String::new()]).expect("parse");
        assert_eq!(b.admin_listen, "");
        assert!(parse_args(["--nope".to_string()]).is_err());
        assert!(parse_args(["-data".to_string()]).is_err());
    }
}
