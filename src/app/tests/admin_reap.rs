//! 管理员昵称复用、空闲会话回收与 busy 判定（对应 admin_reap_test.go）。

use std::time::{Duration, SystemTime};

use serde_json::json;

use super::super::session::ADMIN_NICK;
use super::*;

/// 新建会话时优先复用「编号最小且离线」的管理员会话，而不是一路往后加。
#[test]
fn admin_reuses_lowest_offline_slot() {
    let store = super::super::session::SessionStore::new(super::secs(3600));
    let first = store.create_admin(None).expect("first");
    let f1 = |tok: &str| tok == first.token;
    let second = store.create_admin(Some(&f1)).expect("second");
    assert_eq!(second.nick, format!("{ADMIN_NICK}2"));
    let f2 = |tok: &str| tok == first.token || tok == second.token;
    let third = store.create_admin(Some(&f2)).expect("third");
    assert_eq!(third.nick, format!("{ADMIN_NICK}3"), "第三个应为管理员3");

    // 全部离线后再来一个：回到「管理员」
    let got = store.create_admin(Some(&|_| false)).expect("reuse");
    assert_eq!(got.nick, ADMIN_NICK, "全部离线时应复用管理员");

    // 管理员在线时顺延到下一个最小空位
    let busy = store.create_admin(Some(&f1)).expect("busy");
    assert_eq!(
        busy.nick,
        format!("{ADMIN_NICK}2"),
        "管理员在线时应拿到管理员2"
    );
}

/// 离线超过 10 分钟的会话会被释放：管理员和游客一视同仁，释放后昵称可复用。
#[tokio::test]
async fn reap_idle_sessions() {
    let (s, _dir) = new_test_server().await;
    let store = s.sessions.clone();
    let admin = store.create_admin(None).expect("admin");
    let guest = store.create("打飞机aa").expect("guest");
    let recent = store.create("打飞机bb").expect("recent");

    // admin 与 guest 都离线 15 分钟；recent 才刚离开
    {
        let mut g = store.mu.lock().unwrap();
        let old = SystemTime::now() - Duration::from_secs(15 * 60);
        g.by_tok.get_mut(&admin.token).unwrap().seen = old;
        g.by_tok.get_mut(&guest.token).unwrap().seen = old;
    }
    let n = store.reap_idle_sessions(Duration::from_secs(600), Some(&|_| false), Some(&|_| false));
    assert_eq!(n, 2, "应回收 2 个会话（管理员 + 游客），实际 {n}");
    {
        let g = store.mu.lock().unwrap();
        assert!(
            !g.by_tok.contains_key(&admin.token),
            "离线超过 10 分钟的管理员会话应被释放"
        );
        assert!(
            !g.by_tok.contains_key(&guest.token),
            "离线超过 10 分钟的游客会话应被释放"
        );
        assert!(
            g.by_tok.contains_key(&recent.token),
            "刚离线不久的会话不应被回收"
        );
    }
    // 释放后的昵称可以被重新使用
    store.create("打飞机aa").expect("释放后昵称应可复用");
    let again = store.create_admin(Some(&|_| false)).expect("admin again");
    assert_eq!(again.nick, ADMIN_NICK, "释放后应回到管理员");
}

/// 正在对局中的人：即使离线也不能删；在线的人更不能删。
#[tokio::test]
async fn reap_skips_online_and_in_game() {
    let (s, _dir) = new_test_server().await;
    let store = s.sessions.clone();
    let online = store.create("打飞机cc").expect("online");
    let in_game = store.create("打飞机dd").expect("in game");
    let idle = store.create("打飞机ee").expect("idle");
    {
        let mut g = store.mu.lock().unwrap();
        let old = SystemTime::now() - Duration::from_secs(30 * 60);
        for tok in [&online.token, &in_game.token, &idle.token] {
            g.by_tok.get_mut(tok).unwrap().seen = old;
        }
    }
    let f_online = |tok: &str| tok == online.token;
    let f_busy = |tok: &str| tok == in_game.token;
    let n = store.reap_idle_sessions(Duration::from_secs(600), Some(&f_online), Some(&f_busy));
    assert_eq!(n, 1, "只应回收 1 个（idle），实际 {n}");
    let g = store.mu.lock().unwrap();
    assert!(g.by_tok.contains_key(&online.token), "在线的会话不能被删");
    assert!(
        g.by_tok.contains_key(&in_game.token),
        "对局中的会话不能被删"
    );
    assert!(!g.by_tok.contains_key(&idle.token), "空闲会话应被回收");
}

/// 对局中的身份会被 hub 标记为 busy（TokenBusy 依据房间占用）。
#[tokio::test]
async fn hub_token_busy() {
    let h = new_test_hub().await;
    let (a, _cap_a) = join_tok(&h, "甲", "tok-a");
    let (b, cap_b) = join_tok(&h, "乙", "tok-b");
    assert!(!h.token_busy("tok-a"), "还没进房间时不应算 busy");
    assert!(h.token_online("tok-a"));
    assert!(!h.token_online(""));

    invite_and_accept(&h, &a, &cap_b, &b, json!({}));
    begin_playing(&h, &a, &b);
    assert!(
        h.token_busy("tok-a") && h.token_busy("tok-b"),
        "开局后双方都应算 busy"
    );

    // 离开后不再 busy
    do_send(&h, &a, json!({"t": "room.leave"}));
    assert!(!h.token_busy("tok-a"), "离开房间后不应再算 busy");
    h.close();
}

/// 服务器层：被踢掉的连接不算在线；断线后宽限内仍算 busy（防止昵称在对局中被回收）。
#[tokio::test]
async fn server_reap_skips_busy_and_online() {
    let (s, _dir) = new_test_server().await;
    let online = s.sessions.create("在线者").unwrap();
    let offline = s.sessions.create("离线闲人").unwrap();
    let a = s.hub.client_for(&online.token, &online, false);
    let _ = a.take();
    assert_eq!(
        s.reap_idle_sessions(Duration::from_secs(600)),
        0,
        "在线的不回收"
    );

    // 把离线闲人的时间推老
    {
        let mut g = s.sessions.mu.lock().unwrap();
        g.by_tok.get_mut(&offline.token).unwrap().seen =
            SystemTime::now() - Duration::from_secs(3600);
    }
    assert_eq!(s.reap_idle_sessions(Duration::from_secs(600)), 1);
    assert!(s.sessions.get(&offline.token).is_none());
    s.hub.close();
}
