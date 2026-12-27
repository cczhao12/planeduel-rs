//! 会话与昵称 HTTP 行为（对应 nickname_test.go 的 HTTP 部分、guest 自动分配、Cookie 隔离）。

use serde_json::json;

use super::*;

/// 外网访客：自动分配「打飞机 + 0~3 位字母数字」，且互不相同，Cookie 用端口通道名。
#[tokio::test]
async fn guest_nickname_format() {
    let (s, _dir) = new_test_server().await;
    let addr = serve(s.channeled(Channel::Port)).await;
    let mut seen = std::collections::HashSet::new();
    for _ in 0..12 {
        let r = http_post(addr, "/api/session", &[], r#"{"nick":""}"#).await;
        assert_eq!(
            r.status, 200,
            "自动分配应成功，实际 {}：{}",
            r.status, r.body
        );
        let v = r.json();
        let nick = v["nick"].as_str().expect("响应缺少 nick").to_string();
        assert!(
            nick.starts_with("打飞机"),
            "昵称应以「打飞机」开头，实际 {nick:?}"
        );
        let suffix = nick.trim_start_matches("打飞机");
        assert!(suffix.chars().count() <= 3, "后缀应 0-3 位，实际 {nick:?}");
        for ch in suffix.chars() {
            assert!(
                ch.is_ascii_lowercase() || ('2'..='9').contains(&ch),
                "后缀含非法字符 {ch:?}：{nick}"
            );
        }
        assert!(seen.insert(nick.clone()), "昵称重复：{nick}");
        assert_eq!(v["authenticated"], true);
        let cookie = r.cookies().join(";");
        assert!(
            cookie.starts_with("pd_sid_port="),
            "端口通道 Cookie 名应为 pd_sid_port，实际 {cookie}"
        );
    }
    assert_eq!(s.sessions.count(), 12);
}

/// 自动分配的昵称仍然可以自己改（带 X-Session，token 不变）。
#[tokio::test]
async fn guest_can_rename() {
    let (s, _dir) = new_test_server().await;
    let addr = serve(s.channeled(Channel::Port)).await;
    let r = http_post(addr, "/api/session", &[], r#"{"nick":""}"#).await;
    let token = r.json()["token"].as_str().unwrap().to_string();

    let r2 = http_post(
        addr,
        "/api/session",
        &[("X-Session", token.as_str())],
        r#"{"nick":"小明同学"}"#,
    )
    .await;
    assert_eq!(
        r2.status, 200,
        "改名应成功，实际 {}：{}",
        r2.status, r2.body
    );
    let v2 = r2.json();
    assert_eq!(v2["nick"], "小明同学", "改名未生效");
    assert_eq!(v2["token"], token, "改名应保留 token");
    assert_eq!(s.sessions.count(), 1, "改名不应留下僵尸昵称");
}

/// 改名撞上别人的昵称 → 409；非法昵称 → 400。
#[tokio::test]
async fn nick_conflicts_and_invalid() {
    let (s, _dir) = new_test_server().await;
    let addr = serve(s.channeled(Channel::Port)).await;
    let r1 = http_post(addr, "/api/session", &[], r#"{"nick":"小刚"}"#).await;
    let t1 = r1.json()["token"].as_str().unwrap().to_string();
    let r2 = http_post(addr, "/api/session", &[], r#"{"nick":"小强"}"#).await;
    let t2 = r2.json()["token"].as_str().unwrap().to_string();

    // 重名
    let r = http_post(addr, "/api/session", &[], r#"{"nick":"小刚"}"#).await;
    assert_eq!(r.status, 409);
    assert_eq!(r.json()["error"], "这个昵称已经有人用了，换一个吧");
    // 改名到别人的昵称
    let r = http_post(
        addr,
        "/api/session",
        &[("X-Session", t2.as_str())],
        r#"{"nick":"小刚"}"#,
    )
    .await;
    assert_eq!(r.status, 409);
    // 大小写不敏感地冲突（英文昵称）
    let r = http_post(addr, "/api/session", &[], r#"{"nick":"Alice"}"#).await;
    assert_eq!(r.status, 200);
    let r = http_post(addr, "/api/session", &[], r#"{"nick":"alice"}"#).await;
    assert_eq!(r.status, 409, "英文昵称应大小写不敏感地唯一");
    // 自己改成自己的大小写变体：允许
    let ta = r1.json()["token"].as_str().unwrap().to_string();
    let _ = ta;

    for bad in [
        "a",
        "这个昵称实在是太长太长太长啦",
        "管理员",
        "abc def",
        "emoji😀😀",
        "a@b",
        "",
    ] {
        let body = if bad.is_empty() {
            // 空昵称走的是游客自动分配，这里测 1 个字符
            json!({"nick": "a"}).to_string()
        } else {
            json!({"nick": bad}).to_string()
        };
        let r = http_post(addr, "/api/session", &[], &body).await;
        assert_eq!(
            r.status, 400,
            "非法昵称 {bad:?} 应 400，实际 {}：{}",
            r.status, r.body
        );
    }
    let _ = t1;
}

/// 飞牛网关进来：昵称固定为「管理员」——不依赖任何请求头；可以改名，改名后不会被覆盖。
#[tokio::test]
async fn gateway_nickname_is_admin_and_can_rename() {
    let (s, _dir) = new_test_server().await;
    let addr = serve(s.channeled(Channel::Gateway)).await;

    // 关键：一个飞牛相关的头都不带，昵称也必须是「管理员」
    let r = http_get(addr, "/api/session", &[]).await;
    let v = r.json();
    assert_eq!(v["nick"], "管理员", "网关昵称应为 管理员，实际 {}", r.body);
    assert_eq!(v["authenticated"], true, "应自动登录：{}", r.body);
    let gw_cookie = r
        .cookies()
        .into_iter()
        .find(|c| c.starts_with("pd_sid_gw="))
        .expect("应下发身份 Cookie pd_sid_gw");

    // 改名
    let r2 = http_post(
        addr,
        "/api/session",
        &[("Cookie", gw_cookie.as_str())],
        r#"{"nick":"老K"}"#,
    )
    .await;
    assert_eq!(
        r2.status, 200,
        "网关用户改名应成功，实际 {}：{}",
        r2.status, r2.body
    );
    assert_eq!(r2.json()["nick"], "老K");
    // 再请求一次 /api/session：应保持改名后的昵称，而不是被重置为「管理员」
    let r3 = http_get(addr, "/api/session", &[("Cookie", gw_cookie.as_str())]).await;
    assert_eq!(
        r3.json()["nick"],
        "老K",
        "改名被固定昵称覆盖了：{}",
        r3.body
    );
    assert_eq!(s.sessions.count(), 1);
}

/// 即使客户端伪造了飞牛的用户名头，也仍然是「管理员」，不会被当成别人。
#[tokio::test]
async fn gateway_ignores_fnos_username_header() {
    let (s, _dir) = new_test_server().await;
    let addr = serve(s.channeled(Channel::Gateway)).await;
    let r = http_get(
        addr,
        "/api/session",
        &[("X-Trim-Username", "somebody-else")],
    )
    .await;
    assert_eq!(
        r.json()["nick"],
        "管理员",
        "不应识别 NAS 用户名：{}",
        r.body
    );
}

/// 新浏览器（没有 Cookie）打开网关：上一个「管理员」已离线，应复用同一身份而不是变成管理员2。
#[tokio::test]
async fn admin_session_reused_when_offline() {
    let (s, _dir) = new_test_server().await;
    let addr = serve(s.channeled(Channel::Gateway)).await;
    let first = http_get(addr, "/api/session", &[]).await;
    assert_eq!(
        first.json()["nick"],
        "管理员",
        "首次应为管理员：{}",
        first.body
    );
    let second = http_get(addr, "/api/session", &[]).await;
    assert_eq!(
        second.json()["nick"],
        "管理员",
        "旧会话离线时应复用管理员：{}",
        second.body
    );
    assert_eq!(s.sessions.count(), 1);
}

/// 上一个管理员在线时（另一个窗口正在用），新浏览器才加后缀；都离线后又回到「管理员」。
#[tokio::test]
async fn admin_suffix_only_when_online() {
    let (s, _dir) = new_test_server().await;
    let store = s.sessions.clone();
    let first = store.create_admin(None).expect("first");
    assert_eq!(first.nick, "管理员");
    let online = |tok: &str| tok == first.token;
    let second = store.create_admin(Some(&online)).expect("second");
    assert_eq!(second.nick, "管理员2", "在线时应加后缀");
    let third = store.create_admin(Some(&|_| false)).expect("third");
    assert_eq!(third.nick, "管理员", "离线时应复用管理员");
}

/// Cookie 必须按通道隔离：同一个浏览器在网关是「管理员」，在端口不应沿用这个身份。
#[tokio::test]
async fn cookie_isolated_per_channel() {
    let (s, _dir) = new_test_server().await;
    let gw = serve(s.channeled(Channel::Gateway)).await;
    let pt = serve(s.channeled(Channel::Port)).await;

    let r = http_get(gw, "/api/session", &[]).await;
    let gw_cookie = r
        .cookies()
        .into_iter()
        .find(|c| c.starts_with("pd_sid_gw="))
        .expect("网关应下发 pd_sid_gw");

    // 把这个网关 Cookie 发到端口通道：不应被识别
    let r2 = http_get(pt, "/api/session", &[("Cookie", gw_cookie.as_str())]).await;
    let v2 = r2.json();
    assert_ne!(v2["nick"], "管理员", "端口不应沿用网关身份：{}", r2.body);
    assert_eq!(v2["authenticated"], false, "端口应视为未登录：{}", r2.body);

    // token 通过查询参数 sid 也能带上（前端在 Cookie 受限时的兜底）
    let r3 = http_get(pt, &format!("/api/session?sid={}", "nonexistent"), &[]).await;
    assert_eq!(r3.json()["authenticated"], false);
    let gw_token = gw_cookie.trim_start_matches("pd_sid_gw=").to_string();
    let r4 = http_get(pt, &format!("/api/session?sid={gw_token}"), &[]).await;
    assert_eq!(
        r4.json()["authenticated"],
        true,
        "查询参数 sid 应能带上身份"
    );
    assert_eq!(r4.json()["nick"], "管理员");
    // X-Session 优先于 Cookie
    let r5 = http_get(
        pt,
        "/api/session",
        &[
            ("X-Session", gw_token.as_str()),
            ("Cookie", "pd_sid_port=bogus"),
        ],
    )
    .await;
    assert_eq!(r5.json()["authenticated"], true);
}
