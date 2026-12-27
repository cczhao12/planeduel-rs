//! 房间主流程：邀请 / 建房 / 加入 / 开局骰子 / 轮次与规则选项（对应 hub_test.go、first_test.go、nickname_test.go 的 Hub 部分）。

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use serde_json::json;

use super::super::hub::{
    clamp_turn, random_dice, Room, RoomView, DEFAULT_TURN_SEC, ROOM_CODE_ALPHABET,
};
use super::*;
use crate::game::shape::{new_cell, CellExt};

/// 邀请 → 接受 → 双方进入对局。
#[tokio::test]
async fn invite_accept_starts_room() {
    let h = new_test_hub().await;
    let (a, cap_a) = join(&h, "甲");
    let (b, cap_b) = join(&h, "乙");

    do_send(&h, &a, json!({"t": "invite", "to": "乙"}));
    let inv = cap_b.last_of("invite").expect("乙没有收到邀请");
    let id = inv["id"].as_str().expect("id");
    do_send(
        &h,
        &b,
        json!({"t": "invite.reply", "id": id, "accept": true}),
    );

    let ra = as_room(&cap_a.last_of("room").expect("A 应收到房间状态"));
    let rb = as_room(&cap_b.last_of("room").expect("B 应收到房间状态"));
    assert_eq!(ra.state, "placing", "接受邀请后应进入布阵阶段");
    assert_eq!(rb.state, "placing");
    assert_ne!(ra.me, rb.me, "双方视角编号不应相同");
    assert!(
        ra.my_cells.is_empty() && rb.my_cells.is_empty(),
        "布阵阶段应是空棋盘"
    );
    assert!(ra.enemy_marks.is_empty(), "布阵阶段敌情图应为空");

    // 双方都摆好并按下开始 → 进入对局
    begin_playing(&h, &a, &b);
    let va = as_room(&cap_a.last_of("room").unwrap());
    let vb = as_room(&cap_b.last_of("room").unwrap());
    assert_eq!(va.state, "playing", "双方就绪后应开局");
    assert_eq!(vb.state, "playing");
    assert_eq!(va.my_cells.len(), 30, "每人应有 30 格布阵");
    assert_eq!(vb.my_cells.len(), 30);
    assert!(va.enemy_marks.is_empty(), "开局时敌情图应为空");
    h.close();
}

/// 邀请自己 / 邀请不在线的人都要被挡住。
#[tokio::test]
async fn invite_errors() {
    let h = new_test_hub().await;
    let (a, cap_a) = join(&h, "甲");
    do_send(&h, &a, json!({"t": "invite", "to": "甲"}));
    assert!(cap_a.last_of("error").is_some(), "邀请自己应报错");
    do_send(&h, &a, json!({"t": "invite", "to": "不存在的人"}));
    assert!(cap_a.count_of("error") >= 2, "邀请离线玩家应报错");
    h.close();
}

/// 邀请被拒绝、邀请失效、邀请过期。
#[tokio::test]
async fn invite_declined_expired_and_invalid() {
    let h = new_test_hub().await;
    let (a, cap_a) = join(&h, "甲");
    let (b, cap_b) = join(&h, "乙");

    do_send(&h, &a, json!({"t": "invite", "to": "乙"}));
    let id = cap_b.last_of("invite").unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(cap_a.last_of("invite.sent").unwrap()["to"], "乙");
    do_send(
        &h,
        &b,
        json!({"t": "invite.reply", "id": id, "accept": false}),
    );
    assert_eq!(
        cap_a.last_of("invite.declined").unwrap()["by"],
        "乙",
        "拒绝方是乙"
    );
    assert!(cap_a.last_of("room").is_none(), "拒绝后不应建房");
    // 同一邀请不能再用
    do_send(
        &h,
        &b,
        json!({"t": "invite.reply", "id": id, "accept": true}),
    );
    assert!(cap_b.last_of("error").is_some(), "已处理的邀请应失效");

    // 过期：把 Expires 改到过去再 tick
    do_send(&h, &a, json!({"t": "invite", "to": "乙"}));
    let inv2 = cap_b.last_of("invite").unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    {
        let mut g = h.mu.lock().unwrap();
        g.invites.get_mut(&inv2).unwrap().expires = SystemTime::now() - Duration::from_secs(1);
    }
    h.tick();
    assert_eq!(cap_a.last_of("invite.expired").unwrap()["to"], "乙");
    assert!(h.mu.lock().unwrap().invites.is_empty());
    h.close();
}

/// 完整打完一局：轮次推进、敌情图累积、最后判出胜负。
#[tokio::test]
async fn play_full_match() {
    let h = new_test_hub().await;
    let (a, cap_a) = join(&h, "甲");
    let (b, cap_b) = join(&h, "乙");
    invite_and_accept(&h, &a, &cap_b, &b, json!({}));
    begin_playing(&h, &a, &b);

    let mut order: Vec<String> = Vec::with_capacity(100);
    for r in 0..10 {
        for c in 0..10 {
            order.push(new_cell(r, c).name());
        }
    }
    let mut cursor = [0usize; 2];
    let clients = [&a, &b];
    let caps = [&cap_a, &cap_b];

    for _guard in 0..260 {
        let rm = caps[0].last_of("room").expect("没有房间消息");
        let v = as_room(&rm);
        if v.finished {
            assert!(v.winner == 0 || v.winner == 1, "胜者异常: {}", v.winner);
            let rm_b = caps[1].last_of("room").expect("B 房间消息");
            assert!(as_room(&rm_b).finished, "对手没有收到结束状态");
            return;
        }
        let turn = v.turn;
        assert!(turn == 0 || turn == 1, "轮次异常: {turn}");
        let t = turn as usize;
        assert!(cursor[t] < 100, "玩家 {turn} 已无格可打但没结束");
        let cell = order[cursor[t]].clone();
        cursor[t] += 1;
        do_send(&h, clients[t], json!({"t": "shot", "cell": cell}));
    }
    panic!("对局没有在合理步数内结束");
}

/// 不是自己的回合不能开火。
#[tokio::test]
async fn out_of_turn_rejected() {
    let h = new_test_hub().await;
    let (a, cap_a) = join(&h, "甲");
    let (b, cap_b) = join(&h, "乙");
    invite_and_accept(&h, &a, &cap_b, &b, json!({}));
    begin_playing(&h, &a, &b);

    // 先手是甲（diceFn 固定 6:1）
    do_send(&h, &b, json!({"t": "shot", "cell": "A1"}));
    let msg = cap_b.last_of("error").expect("抢跑应被拒绝");
    assert!(
        !msg["msg"].as_str().unwrap_or("").is_empty(),
        "错误消息为空"
    );
    let _ = &cap_a;
    h.close();
}

/// 观战者 / 未进房间的人开火都被拒绝；重复开火也被拒绝。
#[tokio::test]
async fn shot_rejected_outside_play() {
    let h = new_test_hub().await;
    let (d, cap_d) = join(&h, "丁");
    do_send(&h, &d, json!({"t": "shot", "cell": "A1"}));
    assert_eq!(cap_d.last_of("error").unwrap()["msg"], "你还没有进入房间");

    let (a, cap_a) = join(&h, "甲");
    let (b, cap_b) = join(&h, "乙");
    invite_and_accept(&h, &a, &cap_b, &b, json!({}));
    // 布阵阶段还不能开火
    do_send(&h, &a, json!({"t": "shot", "cell": "A1"}));
    assert_eq!(
        cap_a.last_of("error").unwrap()["msg"],
        "对局还没开始或已结束"
    );

    begin_playing(&h, &a, &b);
    // 非法坐标
    do_send(&h, &a, json!({"t": "shot", "cell": "Z9"}));
    assert!(cap_a.last_of("error").unwrap()["msg"]
        .as_str()
        .unwrap()
        .contains("行必须是 A-J"));
    // 甲先手打一发（默认交替出手：打空也换人），随后由乙出手；乙再抢一次就被拒
    do_send(&h, &a, json!({"t": "shot", "cell": "A1"}));
    let va = as_room(&cap_a.last_of("room").unwrap());
    assert_eq!(va.enemy_marks.len(), 1, "自己打出的应进敌情图");
    assert_eq!(va.turn, 1, "打空应换乙出手（默认交替）");
    do_send(&h, &b, json!({"t": "shot", "cell": "B2"}));
    let vb = as_room(&cap_b.last_of("room").unwrap());
    assert_eq!(vb.enemy_marks.len(), 1, "乙打出的应进乙的敌情图");
    assert_eq!(vb.my_marks.len(), 1, "甲打出的应进乙的布阵图");
    do_send(&h, &b, json!({"t": "shot", "cell": "B2"}));
    assert_eq!(cap_b.last_of("error").unwrap()["msg"], "还没轮到你");
    h.close();
}

/// 建房 + 房间码加入。
#[tokio::test]
async fn create_and_join_by_code() {
    let h = new_test_hub().await;
    let (a, cap_a) = join(&h, "甲");
    let (b, cap_b) = join(&h, "乙");

    do_send(&h, &a, json!({"t": "room.create"}));
    let v = as_room(&cap_a.last_of("room").expect("建房后应收到房间状态"));
    assert_eq!(v.state, "waiting");
    assert!(!v.code.is_empty());

    do_send(&h, &b, json!({"t": "room.join", "code": v.code}));
    let rb = as_room(&cap_b.last_of("room").expect("加入后应收到房间状态"));
    assert_eq!(rb.state, "placing", "加入后应进入布阵阶段");
    begin_playing(&h, &a, &b);
    assert_eq!(as_room(&cap_b.last_of("room").unwrap()).state, "playing");

    // 已在房间里再建房 / 再加入：拒绝
    do_send(&h, &a, json!({"t": "room.create"}));
    assert_eq!(cap_a.last_of("error").unwrap()["msg"], "你已经在房间里了");
    // 不存在的房间码
    let (c, cap_c) = join(&h, "丙");
    do_send(&h, &c, json!({"t": "room.join", "code": "QQQQQQ"}));
    assert!(cap_c.last_of("error").unwrap()["msg"]
        .as_str()
        .unwrap()
        .contains("房间不存在"));
    h.close();
}

/// 房间码必须是 6 位、只含安全字符，并且大小写不敏感地可加入。
#[tokio::test]
async fn room_code_length_and_join_case_insensitive() {
    let h = new_test_hub().await;
    let (a, cap_a) = join_tok(&h, "房主", "tok-a");
    let (b, cap_b) = join_tok(&h, "客人", "tok-b");

    do_send(&h, &a, json!({"t": "room.create"}));
    let v = as_room(&cap_a.last_of("room").expect("建房后应收到房间状态"));
    assert_eq!(
        v.code.chars().count(),
        6,
        "房间码应为 6 位，实际 {:?}",
        v.code
    );
    for ch in v.code.chars() {
        assert!(
            ROOM_CODE_ALPHABET.contains(&(ch as u8)),
            "房间码含易混字符 {ch:?}：{}",
            v.code
        );
    }
    do_send(
        &h,
        &b,
        json!({"t": "room.join", "code": v.code.to_lowercase()}),
    );
    let rb = as_room(&cap_b.last_of("room").expect("加入后应收到房间状态"));
    assert_eq!(rb.state, "placing");
    begin_playing(&h, &a, &b);
    assert_eq!(as_room(&cap_b.last_of("room").unwrap()).state, "playing");
    h.close();
}

/// 双方都就绪后，先手应该是随机的，而不是固定邀请方（0 号位）。
#[tokio::test]
async fn first_player_is_random() {
    let mut seen = [0usize; 2];
    for _ in 0..40 {
        let h = new_test_hub().await;
        h.set_dice_fn(random_dice);
        let (a, cap_a) = join(&h, "甲");
        let (b, cap_b) = join(&h, "乙");
        invite_and_accept(&h, &a, &cap_b, &b, json!({}));
        begin_playing(&h, &a, &b);
        let v = as_room(&cap_a.last_of("room").expect("没有收到房间消息"));
        assert_eq!(v.state, "playing");
        assert!(v.turn == 0 || v.turn == 1, "先手只能是 0 或 1");
        assert!(
            (1..=6).contains(&v.my_dice) && (1..=6).contains(&v.opp_dice),
            "骰子点数应在 1~6，实际 我方={} 对方={}",
            v.my_dice,
            v.opp_dice
        );
        assert_ne!(v.my_dice, v.opp_dice, "平局应在服务端重掷");
        let i_am_first = v.turn == v.me;
        let i_rolled_higher = v.my_dice > v.opp_dice;
        assert_eq!(i_am_first, i_rolled_higher, "先手应该是点数大的一方");
        seen[v.turn as usize] += 1;
        h.close();
    }
    assert!(
        seen[0] > 0 && seen[1] > 0,
        "先手应该随机，40 局分布却是 {seen:?}"
    );
}

/// 新房间默认交替出手（ContinueOnHit=false），显式开启连击时打中保持出手。
#[tokio::test]
async fn default_rule_alternates_every_shot() {
    let h = new_test_hub().await;
    let (a, _cap_a) = join_tok(&h, "甲", "tok-a");
    let (b, cap_b) = join_tok(&h, "乙", "tok-b");
    invite_and_accept(&h, &a, &cap_b, &b, json!({}));
    begin_playing(&h, &a, &b);
    let room = a.room().expect("没有房间");
    assert!(
        !room.inner.lock().unwrap().rules.continue_on_hit,
        "新房间默认应为交替出手"
    );

    // 连打 6 发，不管中不中，轮次都必须交替
    for i in 0..6u8 {
        let (want, cell) = {
            let g = room.inner.lock().unwrap();
            (g.m.as_ref().unwrap().turn(), new_cell(i as i32, 0).name())
        };
        let shooter = if want == 0 { &a } else { &b };
        do_send(&h, shooter, json!({"t": "shot", "cell": cell}));
        let got = room.inner.lock().unwrap().m.as_ref().unwrap().turn();
        assert_ne!(got, want, "第 {} 发后回合没有切换（仍是 {got}）", i + 1);
    }
    h.close();
}

#[tokio::test]
async fn continue_on_hit_option() {
    let h = new_test_hub().await;
    let (a, _cap_a) = join_tok(&h, "甲", "tok-a");
    let (b, cap_b) = join_tok(&h, "乙", "tok-b");
    invite_and_accept(&h, &a, &cap_b, &b, json!({"continue_on_hit": true}));
    begin_playing(&h, &a, &b);
    let room = a.room().expect("没有房间");
    assert!(
        room.inner.lock().unwrap().rules.continue_on_hit,
        "应开启连击规则"
    );
    assert!(as_room(&cap_b.last_of("room").unwrap()).continue_on_hit);
    h.close();
}

/// 每回合时限可配置（3/5 分钟），并且每一发之后都重新计时。
#[tokio::test]
async fn turn_limit_configurable_and_resets() {
    let h = new_test_hub().await;
    let (a, _cap_a) = join_tok(&h, "甲", "tok-a");
    let (b, cap_b) = join_tok(&h, "乙", "tok-b");
    invite_and_accept(&h, &a, &cap_b, &b, json!({"turn_sec": 180}));
    begin_playing(&h, &a, &b);
    let room = a.room().expect("没有房间");
    let (limit, first) = {
        let g = room.inner.lock().unwrap();
        (g.turn_limit, g.deadline.expect("deadline"))
    };
    assert_eq!(
        limit,
        Duration::from_secs(180),
        "应使用邀请里带的 180s 时限"
    );
    let left = first
        .duration_since(SystemTime::now())
        .unwrap_or(Duration::ZERO);
    assert!(
        left >= Duration::from_secs(170) && left <= Duration::from_secs(181),
        "开局计时应约 180s，实际 {left:?}"
    );

    // 打一发（不论中空）之后必须重新计时
    tokio::time::sleep(Duration::from_millis(15)).await;
    do_send(&h, &a, json!({"t": "shot", "cell": "A1"}));
    let next = room.inner.lock().unwrap().deadline.expect("deadline");
    assert!(next > first, "开火后应重置计时");
    let left = next
        .duration_since(SystemTime::now())
        .unwrap_or(Duration::ZERO);
    assert!(
        left >= Duration::from_secs(175),
        "重置后应接近完整 180s，实际 {left:?}"
    );

    assert_eq!(
        as_room(&cap_b.last_of("room").unwrap()).turn_sec,
        180,
        "视图应带 turn_sec=180"
    );
    h.close();
}

/// 不传 turn_sec 时默认 5 分钟；clamp 规则与 Go 版一致。
#[tokio::test]
async fn default_turn_limit_is_five_minutes() {
    let h = new_test_hub().await;
    let (a, _cap_a) = join_tok(&h, "甲", "tok-a");
    let (b, cap_b) = join_tok(&h, "乙", "tok-b");
    invite_and_accept(&h, &a, &cap_b, &b, json!({}));
    begin_playing(&h, &a, &b);
    let room = a.room().expect("没有房间");
    assert_eq!(
        room.inner.lock().unwrap().turn_limit,
        Duration::from_secs(300),
        "默认应为 300s（5 分钟）"
    );
    assert_eq!(clamp_turn(0), DEFAULT_TURN_SEC);
    assert_eq!(clamp_turn(-5), DEFAULT_TURN_SEC);
    assert_eq!(clamp_turn(10), 60);
    assert_eq!(clamp_turn(180), 180);
    assert_eq!(clamp_turn(99999), 900);
    h.close();
}

/// 上一局打完之后（房间进入 done，但双方还没点「离开」），再次邀请必须能正常开新局。
#[tokio::test]
async fn invite_again_after_game_ends() {
    let h = new_test_hub().await;
    let (a, cap_a) = join_tok(&h, "甲", "tok-a");
    let (b, cap_b) = join_tok(&h, "乙", "tok-b");
    invite_and_accept(&h, &a, &cap_b, &b, json!({}));
    begin_playing(&h, &a, &b);
    let room = a.room().expect("没有房间");

    play_to_finish(&h, &a, &b, &room, 300);
    let state = room.inner.lock().unwrap().state.clone();
    assert_eq!(state, "done", "第一局应已结束");

    // 关键：不点「离开房间」，直接再邀请
    do_send(&h, &a, json!({"t": "invite", "to": "乙"}));
    let inv2 = cap_b.last_of("invite").expect("上一局结束后应能再次邀请");
    do_send(
        &h,
        &b,
        json!({"t": "invite.reply", "id": inv2["id"], "accept": true}),
    );
    begin_playing(&h, &a, &b);
    let v = as_room(&cap_a.last_of("room").expect("接受后应收到房间状态"));
    assert_eq!(v.state, "playing", "应重新开局");
    h.close();
}

/// 房间里的会话引用：掉线重连（同 token）接管座位，不同 token 抢不走。
#[tokio::test]
async fn room_bind_rules() {
    let h = new_test_hub().await;
    let (a, _cap_a) = join_tok(&h, "甲", "tok-a");
    let (b, cap_b) = join_tok(&h, "乙", "tok-b");
    invite_and_accept(&h, &a, &cap_b, &b, json!({}));
    begin_playing(&h, &a, &b);
    let room: Arc<Room> = a.room().expect("没有房间");

    let other_cap = Capture::new();
    let other = Arc::new(Client::new(
        "甲",
        "someone-else",
        other_cap.send_fn(),
        Box::new(|| {}),
    ));
    assert!(!room.bind(&other), "不同 token 不应能接管座位");

    // 甲掉线
    {
        let mut g = h.mu.lock().unwrap();
        h.mark_gone(&mut g, &a);
    }
    assert_eq!(
        room.inner.lock().unwrap().state,
        "playing",
        "掉线后应保持 playing 等待重连"
    );

    // 重连（同一 token 的新连接）应接管座位
    let cap_a2 = Capture::new();
    let a2 = Arc::new(Client::new(
        "甲",
        "tok-a",
        cap_a2.send_fn(),
        Box::new(|| {}),
    ));
    assert!(room.bind(&a2), "同 token 的重连应能接管座位");
    assert!(a2.room().is_some(), "重连后应绑定回房间");
    h.send_room(&room, Some(&a2));
    let rm = cap_a2.last_of("room").expect("重连后应收到房间状态");
    assert_eq!(as_room(&rm).state, "playing");

    // 被杀死 / 被顶替的旧连接断开时，不能把新连接的座位标成掉线
    {
        let mut g = h.mu.lock().unwrap();
        h.mark_gone(&mut g, &a);
    }
    let g = room.inner.lock().unwrap();
    assert!(g.clients[0].is_some(), "旧连接断开不应影响新连接的座位");
    assert!(g.gone_at[0].is_none());
    drop(g);
    h.close();
}

/// 房间视图里的字段形态：与前端约定一致（数组字段恒为数组、缺省字段不出现）。
#[tokio::test]
async fn room_view_json_shape() {
    let h = new_test_hub().await;
    let (a, cap_a) = join(&h, "甲");
    let (b, _cap_b) = join(&h, "乙");
    do_send(&h, &a, json!({"t": "room.create"}));
    let raw = cap_a.last_of("room").unwrap();
    let room = &raw["room"];
    assert_eq!(room["state"], "waiting");
    assert!(
        room["my_cells"].is_array()
            && room["my_marks"].is_array()
            && room["enemy_marks"].is_array()
    );
    assert!(room.get("placed").is_none(), "空布阵应省略 placed");
    assert!(room.get("my_planes").is_none(), "空布阵应省略 my_planes");
    assert!(room.get("last_shot").is_none());
    assert!(room.get("opp_planes").is_none());
    assert!(room.get("reason").is_none());
    assert_eq!(room["turn"], -1);
    assert_eq!(room["winner"], -1);
    assert_eq!(room["deadline_ms"], 0);

    // 加入 → 布阵阶段带倒计时、带骰子字段缺省
    do_send(&h, &b, json!({"t": "room.join", "code": room["code"]}));
    let v = as_room(&cap_a.last_of("room").unwrap());
    assert!(v.place_deadline_ms > 0, "应带布阵倒计时");
    let _ = RoomView::default();
    h.close();
}
