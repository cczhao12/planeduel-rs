//! HTTP 入口层单测：通道鉴权、网关自动会话、独立端口热开关、静态资源、长轮询 REST、单人练习（对应 server_test.go、admin_rights_test.go、poll_test.go 的 HTTP 部分）。

use serde_json::{json, Value};

use super::*;

// ---------------------------------------------------------------- 管理权限只看入口

/// 端口通道（对外）必须彻底拿不到管理能力。
#[tokio::test]
async fn admin_blocked_on_port_channel() {
    let (s, _dir) = new_test_server().await;
    let addr = serve(s.channeled(Channel::Port)).await;

    let r = http_put(addr, "/api/admin/settings", &[], r#"{"public_port":1234}"#).await;
    assert_eq!(r.status, 403, "端口通道应被拒绝：{}", r.body);
    assert!(r.json()["error"]
        .as_str()
        .unwrap()
        .contains("设置面板只能在飞牛网关"));

    let r2 = http_get(addr, "/api/admin/settings", &[("X-Trim-Isadmin", "true")]).await;
    assert_eq!(r2.status, 403, "端口通道伪造管理员头应被拒绝");
}

/// 网关通道：默认就是管理员，可以读写设置。
#[tokio::test]
async fn admin_allowed_on_gateway() {
    let (s, _dir) = new_test_server().await;
    let addr = serve(s.channeled(Channel::Gateway)).await;

    let r = http_get(addr, "/api/admin/settings", &[("X-Trim-Isadmin", "true")]).await;
    assert_eq!(r.status, 200, "网关管理员应可读设置：{}", r.body);
    let v = r.json();
    assert_eq!(v["public_port_enabled"], false);
    assert_eq!(v["public_port"], 28082);
    assert_eq!(v["gateway_mode"], false);
    assert_eq!(v["rules"]["planes"], 3);
    assert_eq!(v["status"]["listening"], false);

    // 网关入口本身就是管理员：不带任何头也应放行
    let r2 = http_get(addr, "/api/admin/settings", &[]).await;
    assert_eq!(r2.status, 200, "网关通道应默认具备管理权限");
}

/// 管理权限只由入口决定：独立端口永远不是管理员，带什么凭证都没用。
#[tokio::test]
async fn port_channel_never_admin() {
    let (s, _dir) = new_test_server().await;
    let addr = serve(s.channeled(Channel::Port)).await;
    let cases: [(&str, Vec<(&str, &str)>); 4] = [
        ("不带任何凭证", vec![]),
        ("伪造 X-Admin-Token", vec![("X-Admin-Token", "anything")]),
        ("伪造查询参数 token", vec![]),
        ("伪造飞牛管理员头", vec![("X-Trim-Isadmin", "true")]),
    ];
    for (i, (name, headers)) in cases.iter().enumerate() {
        let path = if i == 2 {
            "/api/admin/settings?token=anything"
        } else {
            "/api/admin/settings"
        };
        let r = http_get(addr, path, headers).await;
        assert_eq!(r.status, 403, "[{name}] 端口通道应 403，实际 {}", r.status);
    }
}

/// 飞牛网关入口：不带口令直接是管理员，且设置接口不再返回管理口令。
#[tokio::test]
async fn gateway_channel_is_admin_without_token() {
    let (s, _dir) = new_test_server().await;
    let addr = serve(s.channeled(Channel::Gateway)).await;
    let r = http_get(addr, "/api/admin/settings", &[]).await;
    assert_eq!(r.status, 200, "网关通道应 200：{}", r.body);
    assert!(
        !r.body.contains("admin_token"),
        "设置接口不应再返回管理口令：{}",
        r.body
    );
    // 读设置不应凭空创建会话（只有 /api/session 才自动建档）
    assert_eq!(s.sessions.count(), 0);
}

/// 旧配置里残留的 admin_token 会在加载时被清掉（避免明文口令留在磁盘上）。
#[tokio::test]
async fn legacy_admin_token_removed() {
    let dir = temp_dir();
    let path = dir.join("config.json");
    let legacy = r#"{"public_port_enabled":true,"public_port":28082,"admin_token":"0Oq6_legacy_secret","nick_ttl_days":30}"#;
    std::fs::write(&path, legacy).expect("write");
    let store = super::super::config::ConfigStore::load(&path).expect("load");
    assert!(store.get().public_port_enabled, "原有配置应保留");
    let raw = std::fs::read_to_string(&path).expect("read");
    assert!(
        !raw.contains("admin_token") && !raw.contains("0Oq6_legacy_secret"),
        "旧口令应从配置中移除：{raw}"
    );
    assert!(raw.contains("28082"), "其它字段不应丢失：{raw}");
}

/// 会话接口按通道报告 can_admin。
#[tokio::test]
async fn session_can_admin_by_channel() {
    let (s, _dir) = new_test_server().await;
    let gw = serve(s.channeled(Channel::Gateway)).await;
    let r = http_get(gw, "/api/session", &[]).await;
    assert_eq!(r.json()["can_admin"], true, "网关应为管理员：{}", r.body);

    let pt = serve(s.channeled(Channel::Port)).await;
    let r2 = http_get(pt, "/api/session", &[]).await;
    assert_eq!(
        r2.json()["can_admin"],
        false,
        "端口不应为管理员：{}",
        r2.body
    );
}

/// 从飞牛网关进来：固定昵称「管理员」、自动登录、下发按通道隔离的 Cookie；同浏览器复用同一身份。
#[tokio::test]
async fn gateway_auto_session_and_cookie() {
    let (s, _dir) = new_test_server().await;
    let addr = serve(s.channeled(Channel::Gateway)).await;

    let r = http_get(addr, "/api/session", &[("X-Trim-Isadmin", "true")]).await;
    let v = r.json();
    assert_eq!(
        v["nick"], "管理员",
        "网关昵称应固定为「管理员」：{}",
        r.body
    );
    assert_eq!(v["authenticated"], true);
    assert_eq!(v["can_admin"], true);
    assert_eq!(v["channel"], "gateway");
    let cookies = r.cookies();
    assert!(!cookies.is_empty(), "应下发身份 Cookie");
    let gw_cookie = cookies
        .iter()
        .find(|c| c.starts_with("pd_sid_gw="))
        .expect("网关 Cookie 名应为 pd_sid_gw")
        .clone();
    // Set-Cookie 属性：HttpOnly / SameSite=Lax / Path=/
    let raw_cookie = r.header("set-cookie").unwrap();
    assert!(
        raw_cookie.contains("HttpOnly")
            && raw_cookie.contains("SameSite=Lax")
            && raw_cookie.contains("Path=/")
    );

    // 带上 Cookie 再访问：复用同一身份，不新增会话
    let r2 = http_get(addr, "/api/session", &[("Cookie", gw_cookie.as_str())]).await;
    assert_eq!(r2.json()["nick"], "管理员", "同一浏览器应复用「管理员」");
    assert_eq!(s.sessions.count(), 1, "同一 NAS 用户应只占一个会话");
}

/// 端口通道（外网）绝不能因为伪造 X-Trim-Username 就自动登录成管理员。
#[tokio::test]
async fn port_channel_ignores_fnos_headers() {
    let (s, _dir) = new_test_server().await;
    let addr = serve(s.channeled(Channel::Port)).await;
    let r = http_get(
        addr,
        "/api/session",
        &[("X-Trim-Username", "laok"), ("X-Trim-Isadmin", "true")],
    )
    .await;
    let v = r.json();
    assert_eq!(
        v["authenticated"], false,
        "端口通道不应自动登录：{}",
        r.body
    );
    assert_eq!(s.sessions.count(), 0, "端口通道不应创建会话");
    assert!(r.cookies().is_empty(), "端口通道不应下发身份 Cookie");
}

/// 会话接口如实报告通道。
#[tokio::test]
async fn session_reports_channel() {
    let (s, _dir) = new_test_server().await;
    for (ch, name) in [
        (Channel::Gateway, "gateway"),
        (Channel::Port, "port"),
        (Channel::Admin, "admin"),
    ] {
        let addr = serve(s.channeled(ch)).await;
        let r = http_get(addr, "/api/session", &[]).await;
        assert_eq!(r.json()["channel"], name, "{name} 通道未体现：{}", r.body);
    }
    let port = serve(s.channeled(Channel::Port)).await;
    let r = http_get(port, "/api/session", &[("X-Trim-Isadmin", "true")]).await;
    assert_eq!(
        r.json()["can_admin"],
        false,
        "端口通道 can_admin 必须为 false"
    );
}

/// 健康检查。
#[tokio::test]
async fn healthz_ok() {
    let (s, _dir) = new_test_server().await;
    let addr = serve(s.port_handler()).await;
    let r = http_get(addr, "/api/healthz", &[]).await;
    assert_eq!(r.status, 200);
    let v = r.json();
    assert_eq!(v["ok"], true);
    let time = v["time"].as_str().unwrap_or("");
    assert!(
        time.ends_with('Z') && time.contains('T'),
        "time 应为 RFC3339 UTC：{time}"
    );
}

// ---------------------------------------------------------------- 独立端口热开关

/// 回归测试：通过面板热开端口后，新监听器必须仍然带着「端口通道」标记。
#[tokio::test]
async fn hot_toggle_keeps_port_channel() {
    let (s, _dir) = new_test_server().await;
    let admin = serve(s.channeled(Channel::Admin)).await;
    let port = free_port();

    let body = format!(r#"{{"public_port_enabled":true,"public_port":{port}}}"#);
    let r = http_put(admin, "/api/admin/settings", &[], &body).await;
    assert_eq!(r.status, 200, "开启端口失败 {}：{}", r.status, r.body);
    let v = r.json();
    assert_eq!(v["public_port_enabled"], true);
    assert_eq!(v["status"]["listening"], true, "应已开始监听：{v}");

    let base: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let r_sess = http_get(base, "/api/session", &[]).await;
    assert!(
        r_sess.body.contains(r#""channel":"port""#),
        "端口通道标记丢失：{}",
        r_sess.body
    );
    assert_eq!(r_sess.json()["can_admin"], false);

    // 端口通道上的管理接口必须 403
    let r2 = http_put(base, "/api/admin/settings", &[], r#"{"public_port":1}"#).await;
    assert_eq!(
        r2.status, 403,
        "热开端口后管理接口未拦截，状态 {}",
        r2.status
    );

    s.ports.stop();
    // 关闭后不再监听
    assert!(eventually_refused(base).await, "stop 之后端口应不可连接");
    assert!(!s.ports.status().listening);
}

/// 网关前缀：同一份路由同时服务 /api/... 与 /app/planeduel/api/...。
#[tokio::test]
async fn gateway_prefix_routes() {
    let (s, _dir) = new_test_server_with_gateway("/app/planeduel");
    let gw = serve(s.channeled(Channel::Gateway)).await;

    let r = http_get(gw, "/app/planeduel/api/healthz", &[]).await;
    assert_eq!(r.status, 200, "带前缀的健康检查：{}", r.body);
    assert_eq!(r.json()["ok"], true);

    // 带前缀的 /api/session 也要触发网关自动建档
    let r = http_get(gw, "/app/planeduel/api/session", &[]).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["nick"], "管理员", "带前缀的网关会话：{}", r.body);
    assert!(!r.cookies().is_empty());

    let r = http_get(gw, "/app/planeduel/", &[]).await;
    assert_eq!(r.status, 200);
    assert!(
        r.header("content-type")
            .unwrap_or("")
            .starts_with("text/html"),
        "带前缀的首页"
    );
    let r = http_get(gw, "/app/planeduel", &[]).await;
    assert_eq!(r.status, 200, "不带尾斜杠的前缀也应命中首页");
    assert!(r.body.contains("<html") || r.body.contains("<!DOCTYPE"));

    // 端口通道同样兼容前缀
    let pt = serve(s.channeled(Channel::Port)).await;
    let r = http_get(pt, "/app/planeduel/api/session", &[]).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["channel"], "port");
    assert_eq!(r.json()["authenticated"], false);

    // 设置接口仍然只在根路径注册（与 Go 版 mux 行为一致：前缀只用于网关入口）
    let r = http_get(gw, "/app/planeduel/api/admin/settings", &[]).await;
    assert_eq!(r.status, 200);
}

/// 内嵌前端静态资源：首页 / JS / CSS / PNG 与缓存头。
#[tokio::test]
async fn static_assets() {
    let (s, _dir) = new_test_server().await;
    let addr = serve(s.port_handler()).await;

    let r = http_get(addr, "/", &[]).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.header("content-type"), Some("text/html; charset=utf-8"));
    assert_eq!(r.header("cache-control"), Some("no-cache, must-revalidate"));
    assert!(r.body.contains("<!DOCTYPE html") || r.body.contains("<html"));

    let r = http_get(addr, "/app.js", &[]).await;
    assert_eq!(r.status, 200);
    assert_eq!(
        r.header("content-type"),
        Some("text/javascript; charset=utf-8")
    );
    assert!(r.body.len() > 50_000, "app.js 应为完整前端脚本");

    let r = http_get(addr, "/style.css", &[]).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.header("content-type"), Some("text/css; charset=utf-8"));

    let r = http_get(addr, "/icon-192.png", &[]).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.header("content-type"), Some("image/png"));

    let r = http_get(addr, "/nope.txt", &[]).await;
    assert_eq!(r.status, 404);
    let r = http_get(addr, "/../Cargo.toml", &[]).await;
    assert_eq!(r.status, 404, "路径穿越不得读到文件");

    // HEAD 与 GET 一致但不带 body
    let r = http_req(addr, "HEAD", "/", &[], None).await;
    assert_eq!(r.status, 200);
    assert!(r.body.is_empty());
}

/// 在线玩家接口。
#[tokio::test]
async fn players_http() {
    let (s, _dir) = new_test_server().await;
    let addr = serve(s.channeled(Channel::Port)).await;
    let r = http_post(addr, "/api/session", &[], r#"{"nick":"小明同学"}"#).await;
    assert_eq!(r.status, 200);
    let token = r.json()["token"].as_str().unwrap().to_string();

    let r = http_get(addr, "/api/players", &[("X-Session", token.as_str())]).await;
    assert_eq!(r.status, 200);
    let v = r.json();
    assert_eq!(v["total"], 1);
    let players = v["players"].as_array().unwrap();
    assert_eq!(players.len(), 1);
    assert_eq!(players[0]["nick"], "小明同学");
    assert_eq!(players[0]["me"], true);
    assert_eq!(players[0]["online"], true);
}

// ---------------------------------------------------------------- 长轮询 HTTP

/// 长轮询：连上先拿到 welcome + players；上行走 REST，pong 从下一轮 poll 回来。
#[tokio::test]
async fn poll_welcome_and_rest_ping() {
    let (s, _dir) = new_test_server().await;
    let addr = serve(s.channeled(Channel::Port)).await;
    let sess = s.sessions.create("轮询甲").expect("create");

    let (frames, closed) = poll_http(addr, &sess.token).await;
    assert!(!closed);
    assert!(
        has_frame(&frames, "welcome") && has_frame(&frames, "players"),
        "首轮 poll 应有 welcome + players：{frames:?}"
    );

    let r = http_post(
        addr,
        "/api/wsmsg",
        &[("X-Session", sess.token.as_str())],
        r#"{"t":"ping"}"#,
    )
    .await;
    assert_eq!(r.status, 204, "wsmsg 应 204，实际 {}", r.status);

    let (frames, _) = poll_http(addr, &sess.token).await;
    assert!(
        has_frame(&frames, "pong"),
        "ping 之后应收到 pong：{frames:?}"
    );

    // 没带身份 / 身份失效
    let r = http_get(addr, "/api/poll", &[]).await;
    assert_eq!(r.status, 401);
    let r = http_post(
        addr,
        "/api/wsmsg",
        &[("X-Session", "bogus")],
        r#"{"t":"ping"}"#,
    )
    .await;
    assert_eq!(r.status, 401);
}

/// 长轮询完整走一局：poll 拿帧、wsmsg 出牌、fresh=1 刷新后重推 room。
#[tokio::test]
async fn poll_room_flow_http() {
    let (s, _dir) = new_test_server().await;
    let addr = serve(s.channeled(Channel::Port)).await;
    let sa = s.sessions.create("长轮询甲").unwrap();
    let sb = s.sessions.create("长轮询乙").unwrap();
    let ha = [("X-Session", sa.token.as_str())];
    let hb = [("X-Session", sb.token.as_str())];

    let (frames, _) = poll_http(addr, &sa.token).await;
    assert!(has_frame(&frames, "welcome"));
    let (frames, _) = poll_http(addr, &sb.token).await;
    assert!(has_frame(&frames, "welcome"));

    // 甲建房
    let r = http_post(addr, "/api/wsmsg", &ha, r#"{"t":"room.create"}"#).await;
    assert_eq!(r.status, 204);
    let (frames_a, _) = poll_http(addr, &sa.token).await;
    let room = frame_of(&frames_a, "room").expect("建房后应有 room 帧");
    let code = room["room"]["code"].as_str().unwrap().to_string();

    // 乙用房间码加入
    let r = http_post(
        addr,
        "/api/wsmsg",
        &hb,
        &json!({"t": "room.join", "code": code}).to_string(),
    )
    .await;
    assert_eq!(r.status, 204);
    let (frames_b, _) = poll_http(addr, &sb.token).await;
    let rb = frame_of(&frames_b, "room").expect("加入后应有 room 帧");
    assert_eq!(rb["room"]["state"], "placing");

    // 双方随机布阵并开始
    for h in [&ha, &hb] {
        for msg in [
            json!({"t":"placing.rand"}),
            json!({"t":"placing.ready","ready":true}),
        ] {
            let r = http_post(addr, "/api/wsmsg", h, &msg.to_string()).await;
            assert_eq!(r.status, 204);
        }
    }
    // 甲 poll 到 playing 为止
    let mut playing = false;
    for _ in 0..6 {
        let (frames, _) = poll_http(addr, &sa.token).await;
        for f in frames.iter().filter(|f| f["t"] == "room") {
            if f["room"]["state"] == "playing" {
                playing = true;
            }
        }
        if playing {
            break;
        }
    }
    assert!(playing, "双方就绪后应进入 playing");

    // fresh=1 模拟刷新：新连接重新 attach，应重推 welcome + room（并顶替旧连接）
    let (frames, _) = poll_http_fresh(addr, &sa.token).await;
    assert!(has_frame(&frames, "welcome"), "fresh poll 应重推 welcome");
    assert!(
        frame_of(&frames, "room").is_some(),
        "fresh poll 应重推 room"
    );
    assert!(frame_of(&frames, "replaced").is_none());
    let _ = s.hub.token_online(&sa.token);
}

async fn poll_http_fresh(addr: SocketAddr, token: &str) -> (Vec<Value>, bool) {
    let r = http_get(addr, "/api/poll?fresh=1", &[("X-Session", token)]).await;
    assert_eq!(r.status, 200, "poll 应 200：{}", r.body);
    let v = r.json();
    (
        v["events"].as_array().cloned().unwrap_or_default(),
        v["closed"].as_bool().unwrap_or(false),
    )
}

// ---------------------------------------------------------------- 单人练习 HTTP

#[tokio::test]
async fn solo_http_flow() {
    let (s, _dir) = new_test_server().await;
    let addr = serve(s.channeled(Channel::Port)).await;

    let r = http_post(addr, "/api/solo", &[], "").await;
    assert_eq!(r.status, 200, "{}", r.body);
    let v = r.json();
    let id = v["id"].as_str().expect("id").to_string();
    assert_eq!(v["me"], "玩家");
    assert_eq!(v["my_planes"].as_array().unwrap().len(), 30);
    assert!(v["my_plane_groups"].as_array().unwrap().len() == 3);
    assert!(v.get("enemy_planes").is_none(), "未结束不应亮牌");
    assert!(v["last"].is_null(), "未开火时 last 应为 null");
    assert_eq!(v["winner"], -1);

    let body = json!({"id": id, "cell": " A1 "}).to_string();
    let r = http_post(addr, "/api/solo/fire", &[], &body).await;
    assert_eq!(r.status, 200, "开火应成功：{}", r.body);
    let v2 = r.json();
    assert_eq!(v2["shots"], 1);
    assert!(!v2["enemy_marks"].as_array().unwrap().is_empty());

    // 重复打同一格 → 409（或对局已结束）
    let r = http_post(addr, "/api/solo/fire", &[], &body).await;
    assert!(
        r.status == 409,
        "重复开火应 409，实际 {}：{}",
        r.status,
        r.body
    );

    // 非法坐标 → 400
    let r = http_post(
        addr,
        "/api/solo/fire",
        &[],
        &json!({"id": id, "cell": "Z9"}).to_string(),
    )
    .await;
    assert_eq!(r.status, 400);

    // 对局不存在 → 404
    let r = http_post(
        addr,
        "/api/solo/fire",
        &[],
        &json!({"id": "nope", "cell": "A1"}).to_string(),
    )
    .await;
    assert_eq!(r.status, 404);
    assert_eq!(r.json()["error"], "对局不存在或已过期");

    // 坏 JSON → 400
    let r = http_post(addr, "/api/solo/fire", &[], "{bad").await;
    assert_eq!(r.status, 400);

    // 带身份建局：me 用昵称
    let r = http_post(addr, "/api/session", &[], r#"{"nick":"小明同学"}"#).await;
    let token = r.json()["token"].as_str().unwrap().to_string();
    let r = http_post(addr, "/api/solo", &[("X-Session", token.as_str())], "").await;
    assert_eq!(r.json()["me"], "小明同学");
}

/// 请求体为空 / 非对象 JSON / 字段类型不对：统一 400 + error 文案。
#[tokio::test]
async fn bad_requests_return_400() {
    let (s, _dir) = new_test_server().await;
    let addr = serve(s.channeled(Channel::Port)).await;
    let r = http_post(addr, "/api/session", &[], "{not json").await;
    assert_eq!(r.status, 400);
    assert!(r.json()["error"].is_string());
    let r = http_post(addr, "/api/session", &[], r#"{"nick":123}"#).await;
    assert_eq!(r.status, 400);

    let gw = serve(s.channeled(Channel::Gateway)).await;
    let r = http_put(gw, "/api/admin/settings", &[], r#"{"public_port":70000}"#).await;
    assert_eq!(r.status, 400);
    assert_eq!(r.json()["error"], "端口号必须在 1-65535 之间");
    let r = http_put(gw, "/api/admin/settings", &[], r#"{"public_port":0}"#).await;
    assert_eq!(r.status, 400);
    let r = http_put(gw, "/api/admin/settings", &[], r#"{"public_port":"abc"}"#).await;
    assert_eq!(r.status, 400);
}

/// wsmsg 上行：不是 JSON / 未知类型也会被 hub 兜住（204 + error 帧），不会 500。
#[tokio::test]
async fn wsmsg_bad_payload_is_handled() {
    let (s, _dir) = new_test_server().await;
    let addr = serve(s.channeled(Channel::Port)).await;
    let sess = s.sessions.create("上行测试").unwrap();
    let h = [("X-Session", sess.token.as_str())];
    let (_f, _) = poll_http(addr, &sess.token).await;
    let r = http_post(addr, "/api/wsmsg", &h, "not-json").await;
    assert_eq!(r.status, 204);
    let (frames, _) = poll_http(addr, &sess.token).await;
    let err = frame_of(&frames, "error").expect("应收到格式错误提示");
    assert_eq!(err["msg"], "消息格式不对");
}
