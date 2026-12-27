//! 真实 socket 上的 WebSocket 端到端测试（对应 ws_test.go、takeover_test.go）与握手算法向量。

use serde_json::{json, Value};

use super::*;

/// SHA-1 与 RFC 6455 示例向量。
#[test]
fn sha1_and_accept_key_vectors() {
    let hex = |b: [u8; 20]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
    assert_eq!(
        hex(ws::sha1(b"abc")),
        "a9993e364706816aba3e25717850c26c9cd0d89d"
    );
    assert_eq!(
        hex(ws::sha1(
            b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
        )),
        "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
    );
    assert_eq!(
        hex(ws::sha1(b"")),
        "da39a3ee5e6b4b0d3255bfef95601890afd80709"
    );
    // RFC 6455 §1.3 的握手示例
    assert_eq!(
        ws::accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
        "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
    );
    assert!(ws::header_has_token("keep-alive, Upgrade", "upgrade"));
    assert!(!ws::header_has_token("keep-alive", "upgrade"));
}

/// 真实 socket：握手 + 收发消息。
#[tokio::test]
async fn ws_round_trip() {
    let (s, _dir) = new_test_server().await;
    let sess = s.sessions.create("ws甲").expect("create");
    let addr = serve(s.channeled(Channel::Admin)).await;

    let mut c = WsClient::dial(addr, "/ws", &sess.token).await;
    // 连上后服务端会先推 players 列表，再推 welcome
    c.wait_for("players", 4).await;
    let w = c.wait_for("welcome", 4).await;
    assert_eq!(w["nick"], "ws甲");

    c.send_text(r#"{"t":"ping"}"#).await;
    c.wait_for("pong", 4).await;

    // 大一点的载荷（走 126 扩展长度）也能正常处理
    let big = "x".repeat(300);
    c.send_text(&json!({"t": "chat", "text": big}).to_string())
        .await;
    let err = c.wait_for("error", 4).await;
    assert_eq!(err["msg"], "先进入对局或观战才能聊天");
}

/// 没有会话时必须 401。
#[tokio::test]
async fn ws_requires_session() {
    let (s, _dir) = new_test_server().await;
    let addr = serve(s.channeled(Channel::Admin)).await;

    let mut stream = TcpStream::connect(addr).await.expect("connect");
    let req = format!(
        "GET /ws HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: AAAAAAAAAAAAAAAAAAAAAA==\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).await.expect("write");
    let mut buf = vec![0u8; 512];
    let n = stream.read(&mut buf).await.expect("read");
    let head = String::from_utf8_lossy(&buf[..n]).to_string();
    assert!(
        head.lines().next().unwrap_or("").contains("401"),
        "无会话应返回 401，实际 {head:?}"
    );
    assert!(head.contains("请先设置昵称再对战"));

    // 有 token 但不是 WebSocket 升级请求 → 400
    let sess = s.sessions.create("不是ws").unwrap();
    let r = http_get(addr, "/ws", &[("X-Session", sess.token.as_str())]).await;
    assert_eq!(r.status, 400);
    assert!(r.body.contains("WebSocket 升级失败"));
}

/// 两个人通过真实 WebSocket 互相邀请并开局。
#[tokio::test]
async fn ws_invite_flow() {
    let (s, _dir) = new_test_server().await;
    let sa = s.sessions.create("玩家甲").expect("create");
    let sb = s.sessions.create("玩家乙").expect("create");
    let addr = serve(s.channeled(Channel::Admin)).await;

    let mut ca = WsClient::dial(addr, "/ws", &sa.token).await;
    let mut cb = WsClient::dial(addr, "/ws", &sb.token).await;
    ca.wait_for("players", 4).await;
    cb.wait_for("players", 4).await;

    ca.send_text(r#"{"t":"invite","to":"玩家乙"}"#).await;
    let inv = cb.wait_for("invite", 4).await;
    let id = inv["id"].as_str().expect("乙没有收到邀请").to_string();
    cb.send_text(&json!({"t": "invite.reply", "id": id, "accept": true}).to_string())
        .await;

    // 接受后先进入布阵阶段
    let ra = ca.wait_for("room", 8).await;
    let rb = cb.wait_for("room", 8).await;
    assert_eq!(as_room(&ra).state, "placing", "甲那边应进入布阵阶段");
    assert_eq!(as_room(&rb).state, "placing", "乙那边应进入布阵阶段");

    // 双方随机布阵并按下开始 → 真正开局
    for c in [&mut ca, &mut cb] {
        c.send_text(r#"{"t":"placing.rand"}"#).await;
        c.send_text(r#"{"t":"placing.ready","ready":true}"#).await;
    }
    let mut last: Option<crate::app::hub::RoomView> = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    while tokio::time::Instant::now() < deadline {
        let m = ca.wait_for("room", 2).await;
        let v = as_room(&m);
        if v.state == "playing" {
            last = Some(v);
            break;
        }
    }
    let last = last.expect("双方就绪后应开局");
    assert_eq!(last.state, "playing");
    assert!(last.my_dice >= 1 && last.my_dice <= 6, "开局应带骰子点数");
    assert!(last.my_cells.len() == 30);
}

/// 同一身份第二次连接（刷新页面 / 关掉再打开 / 旧连接僵死）应当直接接管座位，
/// 并把旧连接顶掉，同时给旧连接发一条 replaced 提示。
#[tokio::test]
async fn same_token_new_connection_takes_over() {
    let (s, _dir) = new_test_server().await;
    let sa = s.sessions.create("玩家甲").expect("create");
    let sb = s.sessions.create("玩家乙").expect("create");
    let addr = serve(s.channeled(Channel::Admin)).await;

    let mut a = WsClient::dial(addr, "/ws", &sa.token).await;
    let mut b = WsClient::dial(addr, "/ws", &sb.token).await;
    a.wait_for("players", 4).await;
    b.wait_for("players", 4).await;

    // 开局到 playing
    a.send_text(r#"{"t":"invite","to":"玩家乙"}"#).await;
    let inv = b.wait_for("invite", 4).await;
    let id = inv["id"].as_str().unwrap().to_string();
    b.send_text(&json!({"t": "invite.reply", "id": id, "accept": true}).to_string())
        .await;
    a.wait_for("room", 8).await;
    b.wait_for("room", 8).await;

    // 布阵 + 开始
    for c in [&mut a, &mut b] {
        c.send_text(r#"{"t":"placing.rand"}"#).await;
        c.wait_for("room", 8).await;
        c.send_text(r#"{"t":"placing.ready","ready":true}"#).await;
        c.wait_for("room", 8).await;
    }
    let mut view: Option<crate::app::hub::RoomView> = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        let m = a.wait_for("room", 8).await;
        let v = as_room(&m);
        if v.state == "playing" {
            view = Some(v);
            break;
        }
    }
    let view = view.expect("应已开局");
    let seat = view.me;

    // 同一个 token 再开一个连接（模拟刷新/重开浏览器）
    let mut a2 = WsClient::dial(addr, "/ws", &sa.token).await;
    let w = a2.wait_for("welcome", 6).await;
    assert_eq!(w["nick"], "玩家甲", "新连接身份不对");

    let mut view2: Option<crate::app::hub::RoomView> = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        let m = a2.wait_for("room", 8).await;
        let v = as_room(&m);
        if v.state == "playing" {
            view2 = Some(v);
            break;
        }
    }
    let view2 = view2.expect("新连接应回到对局");
    assert_eq!(view2.me, seat, "座位应保持 {seat}");
    assert_eq!(view2.my_cells.len(), 30, "布阵应完整 30 格");

    // 旧连接应收到 replaced，然后被关闭
    let old = a.wait_for("replaced", 6).await;
    assert!(old.get("msg").is_some(), "replaced 应带提示文案");
    assert!(
        a.closed_within(Duration::from_secs(2)).await,
        "旧连接应已被服务端关闭"
    );

    // 新连接仍然可用
    a2.send_text(r#"{"t":"ping"}"#).await;
    a2.wait_for("pong", 4).await;
}

/// 两个不同的身份（token）抢同一昵称：新连接照旧踢掉旧的，但不发 replaced。
#[tokio::test]
async fn different_token_same_nick_still_kicked() {
    let (s, _dir) = new_test_server().await;
    let sa = s.sessions.create("同名者").expect("create");
    let addr = serve(s.channeled(Channel::Admin)).await;

    let mut first = WsClient::dial(addr, "/ws", &sa.token).await;
    first.wait_for("welcome", 4).await;

    let old = {
        let g = s.hub.mu.lock().unwrap();
        g.clients
            .get("同名者")
            .cloned()
            .expect("第一个连接应已登记")
    };
    let second = Arc::new(Client::new(
        "同名者",
        "another-token",
        Box::new(|_| true),
        Box::new(|| {}),
    ));
    {
        let mut g = s.hub.mu.lock().unwrap();
        g.clients.insert("同名者".to_string(), second.clone());
    }
    old.kill();
    tokio::time::sleep(Duration::from_millis(150)).await;
    {
        let g = s.hub.mu.lock().unwrap();
        let cur = g.clients.get("同名者").expect("应仍有连接");
        assert!(Arc::ptr_eq(cur, &second), "新连接应接管昵称");
    }
    // 旧连接被关闭；且关闭时不会误删新连接的登记
    assert!(first.closed_within(Duration::from_secs(2)).await);
    assert!(s.hub.mu.lock().unwrap().clients.contains_key("同名者"));
}

/// 网关前缀下的 /ws 也能握手（nest 之后 WS 升级仍正常）。
#[tokio::test]
async fn ws_under_gateway_prefix() {
    let (s, _dir) = new_test_server_with_gateway("/app/planeduel");
    let sess = s.sessions.create("网关玩家").unwrap();
    let addr = serve(s.channeled(Channel::Gateway)).await;
    let cookie = format!("X-Session={}", sess.token);
    let mut c = WsClient::dial_with(
        addr,
        "/app/planeduel/ws",
        &[("X-Session", cookie.trim_start_matches("X-Session="))],
    )
    .await;
    c.wait_for("players", 4).await;
    c.wait_for("welcome", 4).await;
    c.send_text(r#"{"t":"ping"}"#).await;
    let p: Value = c.wait_for("pong", 4).await;
    assert_eq!(p["t"], "pong");
}
