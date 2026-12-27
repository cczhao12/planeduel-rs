//! 单人练习与长轮询队列（对应 solo_test.go、poll_test.go 的 Hub 部分）。

use std::collections::HashSet;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::super::hub::{RoomView, IDLE_LIMIT, POLL_MAX_WAIT};
use super::super::solo::SoloStore;
use super::*;
use crate::game::shape::{new_cell, CellExt};
use crate::game::Rules;

fn take_frames(c: &Client) -> Vec<Value> {
    let (raw, _closed) = c.take();
    raw.into_iter()
        .map(|b| serde_json::from_slice(&b).expect("帧不是单行 JSON"))
        .collect()
}

// ---------------------------------------------------------------- 单人练习

#[tokio::test]
async fn solo_plays_to_end() {
    let store = SoloStore::new(7);
    let solo = store
        .new_solo(Rules::default(), "测试玩家")
        .expect("建局失败");

    let mut v = solo.view();
    assert_eq!(v.my_planes.len(), 30, "布阵图应有 30 格");
    assert!(v.enemy_marks.is_empty(), "开局敌情图应为空");
    assert!(
        v.last.is_none(),
        "还没开火时 last 应为 null（与 Go nil slice 一致）"
    );
    assert_eq!(v.my_plane_groups.len(), 3);
    assert_eq!(v.my_heads.len(), 3);
    assert!(v.enemy_planes.is_empty());

    let mut shots = 0;
    'outer: for r in 0..10 {
        for c in 0..10 {
            if v.finished {
                break 'outer;
            }
            let cell = new_cell(r, c);
            v = solo
                .fire(cell)
                .unwrap_or_else(|e| panic!("开火 {} 失败: {e}", cell.name()));
            shots += 1;
            assert!(shots <= 100, "打了 {shots} 发仍未结束");
            // 每一发都必须落在敌情图上，且不能重复
            let mut seen = HashSet::new();
            for m in &v.enemy_marks {
                assert!(seen.insert(m.cell.clone()), "敌情图出现重复标记 {}", m.cell);
            }
        }
    }
    assert!(v.finished, "对局没有结束");
    assert!(v.winner == 0 || v.winner == 1, "胜者异常: {}", v.winner);
    if v.bot_shots > 0 {
        assert!(
            !v.my_marks.is_empty(),
            "机器人开过火，但我的布阵图上没有任何标记"
        );
    }
    assert_eq!(v.my_plane_groups.len(), 3);
}

#[tokio::test]
async fn solo_rejects_repeated_shot() {
    let store = SoloStore::new(11);
    let solo = store.new_solo(Rules::default(), "重复测试").expect("new");
    solo.fire(new_cell(0, 0)).expect("第一发失败");
    assert!(solo.fire(new_cell(0, 0)).is_err(), "重复打同一格应当报错");
}

#[tokio::test]
async fn solo_store_get_and_gc() {
    let store = SoloStore::new(7);
    let solo = store.new_solo(Rules::default(), "我").expect("new");
    assert!(store.get(&solo.id).is_some());
    assert!(store.get("nope").is_none());
    assert_eq!(
        store.gc(Duration::from_secs(3600)),
        0,
        "刚建的对局不应被清理"
    );
    assert_eq!(store.gc(Duration::ZERO), 1, "max_age=0 时全部过期");
    assert!(store.get(&solo.id).is_none());
}

// ---------------------------------------------------------------- 长轮询

/// 长轮询客户端和普通连接在同一间房里能互相收到对方动作。
#[tokio::test]
async fn poll_and_ws_share_room() {
    let h = new_test_hub().await;
    let a = h.client_for("tok-a", &fake_session("甲"), false);
    let _ = take_frames(&a); // 清掉 welcome/players

    let (b, cap_b) = join_tok(&h, "乙", "tok-b");
    do_send(&h, &a, json!({"t": "room.create"}));
    let created = take_frames(&a);
    let v = as_room(&json!({"room": frame_of(&created, "room").expect("room")["room"]}));
    do_send(&h, &b, json!({"t": "room.join", "code": v.code}));
    let _ = take_frames(&a);
    begin_playing(&h, &a, &b);
    let _ = take_frames(&a);
    assert_eq!(as_room(&cap_b.last_of("room").unwrap()).state, "playing");

    // 甲（先手）打一发 → 乙收到；乙回打 → 甲的长轮询队列里应出现 room
    do_send(&h, &a, json!({"t": "shot", "cell": "A1"}));
    assert!(
        has_frame(&take_frames(&a), "room"),
        "自己出手后也应收到房间快照"
    );
    do_send(&h, &b, json!({"t": "shot", "cell": "J10"}));
    let frames = take_frames(&a);
    let rm = frame_of(&frames, "room").expect("对手出手后长轮询应收到 room");
    let view: RoomView = as_room(&json!({"room": rm["room"]}));
    assert_eq!(view.enemy_marks.len(), 1, "应看到自己那一发的标记（A1）");
    assert_eq!(view.enemy_marks[0].cell, "A1");
    assert_eq!(view.my_marks.len(), 1, "应看到对手那一发的标记（J10）");
    assert_eq!(view.my_marks[0].cell, "J10");
    assert_eq!(view.my_marks[0].by, 1);
    h.close();
}

/// 同名连接：长轮询会接管原来的连接（同一个 token 刷新 / 换通道）。
#[tokio::test]
async fn poll_takes_over_same_nick() {
    let h = new_test_hub().await;
    let (_old, cap_old) = join_tok(&h, "甲", "tok-a");
    let cl = h.client_for("tok-a", &fake_session("甲"), false);
    {
        let g = h.mu.lock().unwrap();
        let got = g.clients.get("甲").expect("应已登记");
        assert!(Arc::ptr_eq(got, &cl), "长轮询应接管同名连接");
    }
    assert_eq!(cl.token, "tok-a");
    // 同 token 被顶替：旧连接应收到 replaced 通知
    assert!(
        cap_old.last_of("replaced").is_some(),
        "被顶替的旧连接应收到 replaced"
    );
    h.close();
}

/// 断开的长轮询：等待中的 poll 立刻返回 closed，让前端停下自动重连。
#[tokio::test]
async fn poll_closed_wakes_waiter() {
    let h = new_test_hub().await;
    let cl = h.client_for("tok-x", &fake_session("丙"), false);
    let _ = take_frames(&cl);
    cl.close_poll();
    let (_, closed) = cl.wait_frames(POLL_MAX_WAIT).await;
    assert!(closed, "已关闭的连接应立即返回 closed");
    h.close();
}

/// 残留的 wake 信号不能让 poll 立刻返回空轮——必须继续 hold 到超时。
#[tokio::test]
async fn poll_stale_wake_keeps_waiting() {
    let h = new_test_hub().await;
    let cl = h.client_for("tok-stale", &fake_session("丁"), false);
    let _ = take_frames(&cl); // 清空队列（push 留下的信号正是要复现的「残留」）

    let start = Instant::now();
    let (frames, closed) = cl.wait_frames(Duration::from_millis(300)).await;
    let elapsed = start.elapsed();
    assert!(
        frames.is_empty() && !closed,
        "不该有帧/关闭：frames={} closed={closed}",
        frames.len()
    );
    assert!(
        elapsed >= Duration::from_millis(250),
        "残留信号导致空轮立即返回：{elapsed:?}"
    );
    h.close();
}

/// 有帧到达时，等待中的 wait_frames 立刻被唤醒。
#[tokio::test]
async fn poll_wakes_on_new_frame() {
    let h = new_test_hub().await;
    let cl = h.client_for("tok-wake", &fake_session("己"), false);
    let _ = take_frames(&cl);
    let cl2 = cl.clone();
    let waiter = tokio::spawn(async move { cl2.wait_frames(Duration::from_secs(5)).await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    h.send(&cl, json!({"t": "info", "msg": "到账了"}));
    let (frames, closed) = waiter.await.expect("join");
    assert!(!closed);
    assert_eq!(frames.len(), 1);
    let v: Value = serde_json::from_slice(&frames[0]).unwrap();
    assert_eq!(v["msg"], "到账了");
    h.close();
}

/// 刷新后第一次 poll（fresh=1）必须拿到 welcome + room，直接回到当前对局。
#[tokio::test]
async fn poll_fresh_reattach_pushes_room() {
    let h = new_test_hub().await;
    let a = h.client_for("tok-a", &fake_session("甲"), false);
    let _ = take_frames(&a);

    let (b, cap_b) = join_tok(&h, "乙", "tok-b");
    do_send(&h, &a, json!({"t": "room.create"}));
    let created = take_frames(&a);
    let v = as_room(&json!({"room": frame_of(&created, "room").unwrap()["room"]}));
    do_send(&h, &b, json!({"t": "room.join", "code": v.code}));
    begin_playing(&h, &a, &b);
    let _ = take_frames(&a);
    assert_eq!(as_room(&cap_b.last_of("room").unwrap()).state, "playing");

    // 模拟浏览器刷新：同一个 token，新连接 + fresh
    let a2 = h.client_for("tok-a", &fake_session("甲"), true);
    assert!(!Arc::ptr_eq(&a2, &a), "fresh 应新建连接，而不是复用旧的");
    let frames = take_frames(&a2);
    assert!(has_frame(&frames, "welcome"), "应重推 welcome");
    assert!(
        frame_of(&frames, "room").is_some(),
        "应重推 room（刷新后能直接回到对局）"
    );
    h.close();
}

/// 静默超过 idleLimit 的长轮询连接必须被清扫（不能只靠「别人的请求」触发）。
#[tokio::test]
async fn reap_stale_removes_silent_poll() {
    let h = new_test_hub().await;
    let cl = h.client_for("tok-reap", &fake_session("戊"), false);
    let _ = take_frames(&cl);
    cl.set_last_seen(SystemTime::now() - (IDLE_LIMIT * 2 + Duration::from_secs(1)));

    h.reap_stale();
    assert!(
        !h.mu.lock().unwrap().clients.contains_key("戊"),
        "静默超过 idleLimit 的长轮询连接应被回收"
    );
    // 队列被标记关闭：前端会停下自动重连
    let (_, closed) = cl.take();
    assert!(closed);
    h.close();
}

use std::time::SystemTime;
