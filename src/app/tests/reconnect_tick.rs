//! 断线宽限、回合超时、已结束房间不复回（对应 repro_test.go 的 Hub 部分）。

use std::time::{Duration, SystemTime};

use serde_json::json;

use super::super::hub::OFFLINE_GRACE;
use super::*;

/// 掉线超过宽限期才判负；宽限期内仍是 playing。
#[tokio::test]
async fn offline_grace_then_forfeit() {
    let h = new_test_hub().await;
    let (a, _cap_a) = join_tok(&h, "甲", "tok-a");
    let (b, cap_b) = join_tok(&h, "乙", "tok-b");
    invite_and_accept(&h, &a, &cap_b, &b, json!({}));
    begin_playing(&h, &a, &b);
    let room = a.room().expect("没有房间");

    {
        let mut g = h.mu.lock().unwrap();
        h.mark_gone(&mut g, &a);
    }
    h.tick();
    assert_eq!(
        room.inner.lock().unwrap().state,
        "playing",
        "宽限期内不应判负"
    );

    // 把掉线时间往前推过宽限期
    room.inner.lock().unwrap().gone_at[0] =
        Some(SystemTime::now() - OFFLINE_GRACE - Duration::from_secs(1));
    h.tick();
    {
        let g = room.inner.lock().unwrap();
        assert_eq!(g.state, "done", "超过宽限应判掉线方负");
        assert_eq!(g.winner, 1, "winner 应为对手（1）");
        assert_eq!(g.end_reason, "offline");
    }
    // 对手收到 timeout 通知与带原因的 room 视图
    let t = cap_b.last_of("timeout").expect("应收到 timeout 通知");
    assert_eq!(t["reason"], "offline");
    assert_eq!(t["winner"], 1);
    let v = as_room(&cap_b.last_of("room").unwrap());
    assert_eq!(v.reason, "offline");
    assert_eq!(v.state, "done");
    h.close();
}

/// 回合超时要带上明确的结束原因，界面才能告诉玩家「为什么结束」。
#[tokio::test]
async fn timeout_carries_reason() {
    let h = new_test_hub().await;
    let (a, cap_a) = join_tok(&h, "甲", "tok-a");
    let (b, cap_b) = join_tok(&h, "乙", "tok-b");
    invite_and_accept(&h, &a, &cap_b, &b, json!({}));
    begin_playing(&h, &a, &b);
    let room = a.room().expect("没有房间");

    let turn = {
        let mut g = room.inner.lock().unwrap();
        let turn = g.m.as_ref().unwrap().turn();
        g.deadline = Some(SystemTime::now() - Duration::from_secs(1)); // 模拟超时
        turn
    };
    h.tick();
    {
        let g = room.inner.lock().unwrap();
        assert_eq!(g.state, "done", "超时应结束对局");
        assert_eq!(g.end_reason, "timeout", "结束原因应为 timeout");
        assert_eq!(g.winner, 1 - turn, "应由超时方的对手获胜");
        assert!(g.deadline.is_none());
    }
    let m = cap_b.last_of("room").expect("没有房间视图");
    assert_eq!(as_room(&m).reason, "timeout", "视图未携带原因");
    assert_eq!(as_room(&m).winner, 1 - turn);
    assert_eq!(
        as_room(&m).state,
        "done",
        "超时判负后房间进入 done（与 Go 版一致：m.finished 只在打光三架时置位）"
    );
    // 对局已结束 → 亮牌（对手的真实布阵）
    assert_eq!(as_room(&m).opp_planes.len(), 3, "超时判负也应亮牌");
    assert_eq!(cap_a.last_of("timeout").unwrap()["reason"], "timeout");
    h.close();
}

/// 布阵阶段掉线超过宽限期同样判负。
#[tokio::test]
async fn placing_offline_grace_then_forfeit() {
    let h = new_test_hub().await;
    let (a, _cap_a) = join_tok(&h, "甲", "tok-a");
    let (b, cap_b) = join_tok(&h, "乙", "tok-b");
    invite_and_accept(&h, &a, &cap_b, &b, json!({}));
    let room = a.room().expect("没有房间");
    assert_eq!(room.inner.lock().unwrap().state, "placing");

    {
        let mut g = h.mu.lock().unwrap();
        h.mark_gone(&mut g, &b);
    }
    room.inner.lock().unwrap().gone_at[1] =
        Some(SystemTime::now() - OFFLINE_GRACE - Duration::from_secs(1));
    h.tick();
    {
        let g = room.inner.lock().unwrap();
        assert_eq!(g.state, "done");
        assert_eq!(g.winner, 0);
        assert_eq!(g.end_reason, "offline");
    }
    h.close();
}

/// 对局已结束后，同一身份重连不应被拉回残局（关浏览器再打开应回到空白状态）。
#[tokio::test]
async fn reconnect_does_not_resume_finished_room() {
    let h = new_test_hub().await;
    let (a, _cap_a) = join_tok(&h, "甲", "tok-a");
    let (b, cap_b) = join_tok(&h, "乙", "tok-b");
    invite_and_accept(&h, &a, &cap_b, &b, json!({}));
    begin_playing(&h, &a, &b);
    let room = a.room().expect("没有房间");

    play_to_finish(&h, &a, &b, &room, 40);
    assert_eq!(room.inner.lock().unwrap().state, "done", "对局应已结束");

    // 甲关掉浏览器（掉线），再打开（同 token 的新连接）
    {
        let mut g = h.mu.lock().unwrap();
        h.mark_gone(&mut g, &a);
    }
    let cap_a2 = Capture::new();
    let a2 = Arc::new(Client::new(
        "甲",
        "tok-a",
        cap_a2.send_fn(),
        Box::new(|| {}),
    ));
    assert!(!room.bind(&a2), "已结束的房间不应再把人拉回去");
    assert!(a2.room().is_none(), "重连后不应绑定到已结束的房间");
    h.close();
}

/// 等待中的房间：最后一个人掉线后房间作废并从 Hub 移除。
#[tokio::test]
async fn waiting_room_removed_when_owner_gone() {
    let h = new_test_hub().await;
    let (a, cap_a) = join_tok(&h, "甲", "tok-a");
    do_send(&h, &a, json!({"t": "room.create"}));
    let room = a.room().expect("room");
    let id = room.id.clone();
    {
        let mut g = h.mu.lock().unwrap();
        h.mark_gone(&mut g, &a);
        assert!(!g.rooms.contains_key(&id), "等待中的房间应被移除");
    }
    assert_eq!(room.inner.lock().unwrap().state, "done");
    let _ = cap_a;
    h.close();
}
