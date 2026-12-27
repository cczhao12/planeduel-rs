//! 独立端口：占用顺延、非法端口、开关关闭（对应 port_fallback_test.go）。

use std::net::TcpListener as StdTcpListener;

use axum::Router;
use serde_json::{json, Value};

use super::super::port::{PortError, FALLBACK_HI};
use super::*;

async fn put_settings(addr: SocketAddr, body: &str) -> Value {
    let r = http_put(
        addr,
        "/api/admin/settings",
        &[("Content-Type", "application/json")],
        body,
    )
    .await;
    assert_eq!(
        r.status, 200,
        "设置接口应返回 200，实际 {}：{}",
        r.status, r.body
    );
    r.json()
}

/// 端口被占用时：attempts=0 直接失败并识别为占用；允许顺延时自动换端口并写回配置。
#[tokio::test]
async fn port_busy_fallback_and_no_fallback() {
    let (s, _dir) = new_test_server().await;
    let admin = serve(s.channeled(Channel::Gateway)).await;

    let Ok(blocker) = StdTcpListener::bind("0.0.0.0:28082") else {
        // 28082 已被别的程序占用，按 Go 版用例约定跳过
        return;
    };

    // 1) 不允许顺延时（attempts=0）应直接失败，并识别为「端口占用」
    let err = s
        .ports
        .apply_with_fallback(true, 28082, s.port_handler(), 0)
        .expect_err("attempts=0 时应直接失败");
    assert!(
        matches!(err, PortError::AddrInUse(_)),
        "应识别为端口占用：{err}"
    );
    assert!(err.is_addr_in_use());
    assert!(!s.ports.status().listening, "失败后不应处于监听状态");

    // 2) 走设置面板：被占用时自动顺延到下一个可用端口，并把新端口写回配置
    let resp = put_settings(admin, r#"{"public_port_enabled":true,"public_port":28082}"#).await;
    assert_eq!(resp["public_port_enabled"], true, "应保持开启：{resp}");
    let port = resp["public_port"].as_i64().expect("public_port");
    assert_ne!(port, 28082, "端口应被顺延，实际仍是 28082");
    assert!(
        port > 28082 && port <= FALLBACK_HI as i64,
        "顺延端口应在范围内：{port}"
    );
    assert_eq!(resp["switched_from"], 28082, "应标记原端口 28082");
    assert_eq!(resp["status"]["listening"], true, "顺延后应已监听：{resp}");
    assert!(
        resp["notice"].as_str().unwrap_or("").contains("已被占用"),
        "应给出提示文案：{resp}"
    );
    assert_eq!(
        s.cfg.get().public_port as i64,
        port,
        "配置里的端口应为新端口"
    );

    // 新端口可访问，且通道标记仍是 port
    let base: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let r = http_get(base, "/api/session", &[]).await;
    assert!(
        r.body.contains(r#""channel":"port""#),
        "顺延后的监听也必须是端口通道：{}",
        r.body
    );

    s.ports.stop();
    drop(blocker);
}

/// 非法端口不应触发顺延。
#[test]
fn port_invalid_no_fallback() {
    let p = super::super::port::PortManager::new();
    let err = p
        .apply_with_fallback(true, 70000, Router::new(), 20)
        .expect_err("非法端口应报错");
    assert!(
        matches!(err, PortError::Invalid(_)),
        "应为非法端口错误：{err}"
    );
    assert!(err.to_string().contains("不合法"));
    assert!(!p.status().listening);
}

/// 关掉开关后应真的停止监听；开着再关掉不会改动端口号。
#[tokio::test]
async fn port_disable_stops_listener() {
    let (s, _dir) = new_test_server().await;
    let admin = serve(s.channeled(Channel::Gateway)).await;

    let resp = put_settings(admin, r#"{"public_port_enabled":true,"public_port":28091}"#).await;
    if resp["status"]["listening"] != true {
        // 28091 不可用，跳过（与 Go 版 t.Skipf 一致）
        return;
    }
    assert_eq!(resp["public_port"], 28091);
    let base: SocketAddr = "127.0.0.1:28091".parse().unwrap();
    assert_eq!(http_get(base, "/api/healthz", &[]).await.status, 200);

    let resp2 = put_settings(admin, r#"{"public_port_enabled":false}"#).await;
    assert_eq!(resp2["public_port_enabled"], false, "应已关闭");
    assert_eq!(resp2["status"]["listening"], false, "关闭后不应再监听");
    assert_eq!(resp2["public_port"], 28091, "关闭开关不应改动端口号");
    assert!(eventually_refused(base).await, "关闭后端口应不可连接");

    // 幂等：再关一次也不报错
    let resp3 = put_settings(admin, r#"{"public_port_enabled":false}"#).await;
    assert_eq!(resp3["public_port_enabled"], false);
    // 打开至一个空闲端口后，重复提交同一份配置（幂等）
    let free = free_port();
    let body = json!({"public_port_enabled": true, "public_port": free}).to_string();
    let r1 = put_settings(admin, &body).await;
    assert_eq!(r1["status"]["listening"], true);
    let r2 = put_settings(admin, &body).await;
    assert_eq!(r2["status"]["listening"], true);
    assert_eq!(r2["public_port"], free);
    assert!(r2.get("switched_from").is_none());
    s.ports.stop();
}

/// 顺延只在 28000–28099 区间里找：区间尽头被占满时明确失败（Exhausted），并回滚为关闭。
#[tokio::test]
async fn port_exhausted_rolls_back() {
    let (s, _dir) = new_test_server().await;
    let admin = serve(s.channeled(Channel::Gateway)).await;
    // 占住顺延区间的最后一个端口 28099（若已被别的程序占用则跳过）
    let Ok(blocker) = StdTcpListener::bind("0.0.0.0:28099") else {
        return;
    };

    let p = super::super::port::PortManager::new();
    let err = p
        .apply_with_fallback(true, 28099, Router::new(), 20)
        .expect_err("28099 被占用且区间内没有后续端口，应失败");
    assert!(
        matches!(err, PortError::Exhausted(_)),
        "应为 Exhausted：{err}"
    );
    assert!(err.to_string().contains("28000-28099"));

    // 走设置面板：28099 被占 → 顺延区间里没有更大端口 → 开启失败，开关回滚为关闭并给出原因
    let resp = put_settings(admin, r#"{"public_port_enabled":true,"public_port":28099}"#).await;
    assert_eq!(
        resp["public_port_enabled"], false,
        "找不到可用端口时应回滚为关闭：{resp}"
    );
    assert_eq!(resp["status"]["listening"], false);
    assert!(
        resp["notice"]
            .as_str()
            .unwrap_or("")
            .contains("对外访问已自动关闭"),
        "应说明已自动关闭：{resp}"
    );
    assert!(!s.cfg.get().public_port_enabled, "配置里也应回滚为关闭");
    drop(blocker);
}
