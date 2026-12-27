//! 对局聊天与结束亮牌（对应 chat_test.go、reveal_test.go 与 solo reveal 用例）。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde_json::{json, Value};

use super::*;
use crate::app::hub::CHAT_MAX_RUNES;
use crate::app::solo::SoloStore;
use crate::game::shape::{new_cell, CellExt, ParseCell};
use crate::game::Rules;

/// 建一间已开局的房，并让一个旁观者进来：返回甲/乙两个座位、观战者丙及三边的消息捕获。
async fn chat_room() -> (
    Arc<crate::app::hub::Hub>,
    (Arc<Client>, Capture),
    (Arc<Client>, Capture),
    (Arc<Client>, Capture),
) {
    let h = new_test_hub().await;
    let (a, cap_a) = join_tok(&h, "甲", "tok-a");
    let (b, cap_b) = join_tok(&h, "乙", "tok-b");
    invite_and_accept(&h, &a, &cap_b, &b, json!({}));
    begin_playing(&h, &a, &b);
    let code = as_room(&cap_a.last_of("room").unwrap()).code;
    let (c, cap_c) = join_tok(&h, "丙", "tok-c");
    do_send(&h, &c, json!({"t": "room.join", "code": code}));
    assert!(cap_c.last_of("spectate").is_some(), "丙应该进入观战");
    (h, (a, cap_a), (b, cap_b), (c, cap_c))
}

fn last_chat(cap: &Capture) -> Value {
    cap.last_of("chat").expect("没有收到聊天消息")
}

/// 玩家发言：对手和观战者都要收到，且 by 身份由服务端算。
#[tokio::test]
async fn chat_player_to_player_and_spectator() {
    let (h, (a, _cap_a), (_b, cap_b), (_c, cap_c)) = chat_room().await;

    do_send(&h, &a, json!({"t": "chat", "text": "  你好，开一局？  "}));
    let mb = last_chat(&cap_b);
    assert_eq!(mb["text"], "你好，开一局？", "应去掉首尾空格");
    assert_eq!(mb["name"], "甲", "名字应由服务端填");
    assert_eq!(mb["by"], 0, "甲应坐在 0 号位");
    assert!(mb.get("at").is_some(), "应带时间戳（前端排序/显示用）");

    let mc = last_chat(&cap_c);
    assert_eq!(mc["text"], "你好，开一局？", "观战者也应收到");
    h.close();
}

/// 观战者能发：by=-1，标识成观战身份。
#[tokio::test]
async fn chat_spectator_can_send() {
    let (h, (_a, cap_a), (_b, cap_b), (c, cap_c)) = chat_room().await;
    do_send(&h, &c, json!({"t": "chat", "text": "这步有点险"}));
    for (name, cap) in [("甲", &cap_a), ("乙", &cap_b), ("丙自己", &cap_c)] {
        let m = last_chat(cap);
        assert_eq!(m["text"], "这步有点险", "{name} 收到的内容不对");
        assert_eq!(m["by"], -1, "{name} 收到的 by 应为 -1（观战）");
        assert_eq!(m["name"], "丙", "{name} 收到的名字不对");
    }
    h.close();
}

/// 超长消息截断到 120 字，空消息直接丢弃。
#[tokio::test]
async fn chat_truncates_and_drops_empty() {
    let (h, (a, _cap_a), (_b, cap_b), _c) = chat_room().await;

    let long = "飞".repeat(300);
    do_send(&h, &a, json!({"t": "chat", "text": long}));
    let got = last_chat(&cap_b)["text"].as_str().unwrap().to_string();
    assert_eq!(
        got.chars().count(),
        CHAT_MAX_RUNES,
        "应截断到 {CHAT_MAX_RUNES} 字"
    );

    let before = cap_b.count_of("chat");
    do_send(&h, &a, json!({"t": "chat", "text": "   "}));
    assert_eq!(cap_b.count_of("chat"), before, "空白消息不应广播");
    h.close();
}

/// 限频：一个窗口内第 6 条要报错，并且不再广播。
#[tokio::test]
async fn chat_rate_limit() {
    let (h, (a, cap_a), (_b, cap_b), _c) = chat_room().await;
    for _ in 0..5 {
        do_send(&h, &a, json!({"t": "chat", "text": "刷屏测试"}));
    }
    assert_eq!(cap_b.count_of("chat"), 5, "前 5 条都应收到");

    do_send(&h, &a, json!({"t": "chat", "text": "第六条"}));
    assert_eq!(cap_b.count_of("chat"), 5, "被限频的消息不应广播");
    let m = cap_a.last_of("error").expect("发言者应收到限频提示");
    assert!(
        m["msg"].as_str().unwrap().contains("太快"),
        "限频提示不对：{m}"
    );
    h.close();
}

/// 不在对局/观战里不能发言。
#[tokio::test]
async fn chat_requires_room() {
    let h = new_test_hub().await;
    let (d, cap_d) = join(&h, "丁");
    do_send(&h, &d, json!({"t": "chat", "text": "有人吗"}));
    let m = cap_d.last_of("error").expect("应该收到错误提示");
    assert!(
        m["msg"].as_str().unwrap().contains("先进入对局"),
        "错误提示不对：{m}"
    );
    assert_eq!(cap_d.count_of("chat"), 0, "不应该有任何聊天广播");
    h.close();
}

/// 观战者离开：收到 room.left，其他观战者的 viewers 减少。
#[tokio::test]
async fn spectator_leave_notifies() {
    let (h, (_a, _cap_a), (_b, _cap_b), (c, cap_c)) = chat_room().await;
    let code = c.spec_room().expect("观战中").code.clone();
    do_send(&h, &c, json!({"t": "room.leave"}));
    assert!(
        cap_c.last_of("room.left").is_some(),
        "观战者退出应收到 room.left"
    );
    assert!(c.spec_room().is_none(), "观战者退出后不应再挂在房间上");
    // 重新旁观：viewers 应回到 1（说明旧观战记录已摘掉，没有重复堆积）
    do_send(&h, &c, json!({"t": "room.spectate", "code": code}));
    assert_eq!(as_spectate(&cap_c.last_of("spectate").unwrap()).viewers, 1);
    h.close();
}

// ---------------------------------------------------------------- 亮牌

fn cells_of(planes: &[crate::app::PlaneView]) -> HashMap<String, usize> {
    let mut got = HashMap::new();
    for p in planes {
        for c in &p.cells {
            *got.entry(c.clone()).or_insert(0) += 1;
        }
    }
    got
}

fn assert_cells(name: &str, planes: &[crate::app::PlaneView], want: &[String]) {
    let got = cells_of(planes);
    let want_set: HashSet<&String> = want.iter().collect();
    assert_eq!(
        got.len(),
        want_set.len(),
        "{name}：格数不一致 got={} want={}",
        got.len(),
        want_set.len()
    );
    for c in want {
        assert_eq!(got.get(c), Some(&1), "{name}：格子 {c} 对不上");
    }
}

/// 对局进行中，双方的每一条 room 消息都不能带 opp_planes。
#[tokio::test]
async fn reveal_hidden_during_play() {
    let h = new_test_hub().await;
    let (a, cap_a) = join(&h, "甲");
    let (b, cap_b) = join(&h, "乙");
    invite_and_accept(&h, &a, &cap_b, &b, json!({}));
    begin_playing(&h, &a, &b);

    for i in 0..8 {
        let v = as_room(&cap_a.last_of("room").unwrap());
        if v.finished {
            break;
        }
        let cell = new_cell(i / 10, i % 10).name();
        let client = if v.turn == 1 { &b } else { &a };
        do_send(&h, client, json!({"t": "shot", "cell": cell}));
    }
    for cap in [&cap_a, &cap_b] {
        for m in cap.room_msgs() {
            let raw = &m["room"];
            assert!(raw.is_object(), "room 消息格式异常");
            assert!(
                raw.get("opp_planes").is_none(),
                "对局还没结束就下发了对方布阵（严重泄露）"
            );
        }
    }
    h.close();
}

/// 打完一局：双方的 opp_planes 必须正好是对手的布阵（格子集合完全一致）。
#[tokio::test]
async fn reveal_after_finish() {
    let h = new_test_hub().await;
    let (a, cap_a) = join(&h, "甲");
    let (b, cap_b) = join(&h, "乙");
    invite_and_accept(&h, &a, &cap_b, &b, json!({}));
    begin_playing(&h, &a, &b);

    let own_a = as_room(&cap_a.last_of("room").unwrap()).my_cells;
    let own_b = as_room(&cap_b.last_of("room").unwrap()).my_cells;
    assert_eq!(own_a.len(), 30, "布阵格数异常");
    assert_eq!(own_b.len(), 30, "布阵格数异常");

    let clients = [&a, &b];
    let mut cursor = [0usize; 2];
    let mut final_a = None;
    let mut final_b = None;
    for _guard in 0..260 {
        let v = as_room(&cap_a.last_of("room").unwrap());
        if v.finished || v.state == "done" {
            final_a = Some(as_room(&cap_a.last_of("room").unwrap()));
            final_b = Some(as_room(&cap_b.last_of("room").unwrap()));
            break;
        }
        let t = v.turn as usize;
        assert!(cursor[t] < 100, "玩家 {t} 已无格可打但没结束");
        let cell = new_cell((cursor[t] / 10) as i32, (cursor[t] % 10) as i32).name();
        cursor[t] += 1;
        do_send(&h, clients[t], json!({"t": "shot", "cell": cell}));
    }
    let final_a = final_a.expect("对局没有结束");
    let final_b = final_b.expect("对局没有结束");
    assert_eq!(final_a.state, "done");
    assert_eq!(final_a.opp_planes.len(), 3, "结束后应亮出 3 架飞机");
    assert_eq!(final_b.opp_planes.len(), 3);

    // 前端按这个字段名取数据，名字写错了不会报错、只会永远不亮牌
    for cap in [&cap_a, &cap_b] {
        let m = cap.last_of("room").unwrap();
        let list = m["room"]["opp_planes"].as_array();
        assert!(
            list.is_some() && list.unwrap().len() == 3,
            "结束消息里应带 opp_planes（3 架），实际 {}",
            m["room"]["opp_planes"]
        );
    }
    assert_cells("甲看到的对手布阵", &final_a.opp_planes, &own_b);
    assert_cells("乙看到的对手布阵", &final_b.opp_planes, &own_a);

    // 亮牌也要带上机头，前端才能画圆点
    for v in [&final_a, &final_b] {
        for p in &v.opp_planes {
            assert!(p.cells.contains(&p.head), "机头 {} 不在机身格子里", p.head);
        }
    }
    h.close();
}

/// 对手中途退出：留下的那一方也要立刻看到对方的布阵。
#[tokio::test]
async fn reveal_when_opponent_leaves() {
    let h = new_test_hub().await;
    let (a, cap_a) = join(&h, "甲");
    let (b, cap_b) = join(&h, "乙");
    invite_and_accept(&h, &a, &cap_b, &b, json!({}));
    begin_playing(&h, &a, &b);
    let own_a = as_room(&cap_a.last_of("room").unwrap()).my_cells;

    // 甲打一发，然后直接退出
    do_send(&h, &a, json!({"t": "shot", "cell": new_cell(0, 0).name()}));
    do_send(&h, &a, json!({"t": "room.leave"}));

    let got = as_room(&cap_b.last_of("room").unwrap());
    assert_eq!(got.state, "done", "对手退出后应结束");
    assert_eq!(got.reason, "leave", "结束原因应为 leave");
    assert_eq!(got.opp_planes.len(), 3, "对手退出后应亮出 3 架飞机");
    assert_eq!(got.winner, 1, "留下的乙应判胜");
    assert_cells("乙看到的对手布阵", &got.opp_planes, &own_a);
    assert!(
        cap_a.last_of("room.left").is_some(),
        "退出者应收到 room.left"
    );
    assert_eq!(cap_b.last_of("error").unwrap()["msg"], "对手离开了房间");
    h.close();
}

/// 练习局：过程中不亮牌，打完才亮出陪练的布阵。
#[tokio::test]
async fn solo_reveal_after_finish() {
    let store = SoloStore::new(7);
    let solo = store.new_solo(Rules::default(), "我").expect("建局失败");
    let mut seen_mid = false;
    for i in 0..100 {
        let v = solo
            .fire(new_cell(i / 10, i % 10))
            .unwrap_or_else(|e| panic!("第 {} 发失败: {e}", i + 1));
        if !v.finished {
            assert!(v.enemy_planes.is_empty(), "练习局没结束就亮牌了");
            seen_mid = true;
            continue;
        }
        assert_eq!(
            v.enemy_planes.len(),
            3,
            "练习局结束后应亮出 3 架飞机，实际 {}",
            v.enemy_planes.len()
        );
        let raw = serde_json::to_value(&v).unwrap();
        assert!(
            raw.get("enemy_planes").is_some(),
            "练习局结束消息里应带 enemy_planes 字段"
        );
        let cells: usize = v.enemy_planes.iter().map(|p| p.cells.len()).sum();
        assert_eq!(cells, 30, "陪练布阵应为 30 格，实际 {cells}");
        assert!(seen_mid, "用例没有覆盖到进行中的状态");
        return;
    }
    panic!("练习局没有在 100 发内结束");
}

/// 坐标解析在房间开火路径上的错误文案。
#[test]
fn parse_cell_name_helpers() {
    assert_eq!(ParseCell::parse("A1").unwrap(), 0);
    assert_eq!(ParseCell::parse("J10").unwrap(), 99);
    assert_eq!(new_cell(2, 4).name(), "C5");
    let v = serde_json::to_value(Rules::default()).unwrap();
    assert_eq!(v["planes"], 3);
}
