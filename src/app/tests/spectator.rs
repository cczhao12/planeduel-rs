//! 观战单测（对应 spectator_test.go）。

use serde_json::json;

use super::*;
use crate::game::shape::{new_cell, CellExt};

/// 观战：第 3 人能进、能看到已打出的格子、但看不到未曝光的布阵；结束后亮牌。
#[tokio::test]
async fn spectator_sees_only_public_info() {
    let h = new_test_hub().await;
    let (a, _cap_a) = join_tok(&h, "甲", "tok-a");
    let (b, cap_b) = join_tok(&h, "乙", "tok-b");
    let (c, cap_c) = join_tok(&h, "观众", "tok-c");
    invite_and_accept(&h, &a, &cap_b, &b, json!({}));
    begin_playing(&h, &a, &b);
    let room = a.room().expect("room");
    let code = room.code.clone();

    // 第三人旁观
    do_send(&h, &c, json!({"t": "room.spectate", "code": code}));
    let v = as_spectate(&cap_c.last_of("spectate").expect("观战者应收到观战视图"));
    assert_eq!(v.state, "playing", "应看到对局进行中");
    assert!(
        v.reveal[0].is_empty() && v.reveal[1].is_empty(),
        "对局进行中不应泄露布阵"
    );
    assert!(
        v.shots.is_empty(),
        "开局时应尚无喊号记录，实际 {}",
        v.shots.len()
    );
    assert_eq!(v.viewers, 1);
    assert_eq!(v.names, ["甲".to_string(), "乙".to_string()]);

    // 打一发：先手是随机的，让该轮到的人出手
    let turn = room.inner.lock().unwrap().m.as_ref().unwrap().turn();
    let shooter = if turn == 1 { &b } else { &a };
    do_send(&h, shooter, json!({"t": "shot", "cell": "A1"}));
    let v2 = as_spectate(&cap_c.last_of("spectate").unwrap());
    assert_eq!(v2.shots.len(), 1, "观战者应看到 1 条喊号记录");
    assert_eq!(v2.shots[0].cell, "A1");
    assert_eq!(v2.shots[0].by, turn);
    assert!(v2.reveal[0].is_empty(), "进行中仍然不应亮牌");

    // 观战者不能出手
    do_send(&h, &c, json!({"t": "shot", "cell": "B2"}));
    assert_eq!(
        cap_c.last_of("error").expect("观战者出手应被拒绝")["msg"],
        "观战者不能出手，等这局结束再上桌"
    );
    h.close();
}

/// 打完一局后，观战者能看到双方 30 格布阵。
#[tokio::test]
async fn spectator_reveal_after_game() {
    let h = new_test_hub().await;
    let (a, _cap_a) = join_tok(&h, "甲", "tok-a");
    let (b, cap_b) = join_tok(&h, "乙", "tok-b");
    let (c, cap_c) = join_tok(&h, "观众", "tok-c");
    invite_and_accept(&h, &a, &cap_b, &b, json!({}));
    begin_playing(&h, &a, &b);
    let room = a.room().expect("room");
    do_send(&h, &c, json!({"t": "room.spectate", "code": room.code}));

    let orders: Vec<String> = (0..10)
        .flat_map(|r| (0..10).map(move |col| new_cell(r, col).name()))
        .collect();
    let mut cursor = [0usize; 2];
    let clients = [&a, &b];
    for _guard in 0..260 {
        let (finished, turn) = {
            let g = room.inner.lock().unwrap();
            match &g.m {
                Some(m) => (m.finished(), m.turn()),
                None => (true, 0),
            }
        };
        if finished {
            break;
        }
        let t = turn as usize;
        assert!(cursor[t] < 100, "{turn} 号无格可打但未结束");
        do_send(
            &h,
            clients[t],
            json!({"t": "shot", "cell": orders[cursor[t]]}),
        );
        cursor[t] += 1;
    }

    let v = as_spectate(&cap_c.last_of("spectate").expect("观战者应收到最终视图"));
    assert!(v.finished, "观战视图应标记结束，实际 state={}", v.state);
    assert_eq!(v.reveal[0].len(), 30, "结束后应亮出双方各 30 格");
    assert_eq!(v.reveal[1].len(), 30, "结束后应亮出双方各 30 格");
    assert_eq!(v.shots.len(), cursor[0] + cursor[1]);
    h.close();
}

/// 房间不存在 / 空房间码时观战应给出提示。
#[tokio::test]
async fn spectate_unknown_room() {
    let h = new_test_hub().await;
    let (c, cap_c) = join(&h, "观众");
    do_send(&h, &c, json!({"t": "room.spectate", "code": "ZZZZZZ"}));
    assert_eq!(
        cap_c.last_of("error").unwrap()["msg"],
        "找不到这个房间（可能已经结束）"
    );
    do_send(&h, &c, json!({"t": "room.spectate", "code": "   "}));
    assert_eq!(cap_c.last_of("error").unwrap()["msg"], "请输入房间码");
    h.close();
}

/// 房间已满 2 人时，点「加入」应自动转为旁观（不再需要单独的旁观按钮）。
#[tokio::test]
async fn join_full_room_auto_spectates() {
    let h = new_test_hub().await;
    let (a, _cap_a) = join_tok(&h, "甲", "tok-a");
    let (b, cap_b) = join_tok(&h, "乙", "tok-b");
    let (c, cap_c) = join_tok(&h, "丙", "tok-c");
    invite_and_accept(&h, &a, &cap_b, &b, json!({}));
    begin_playing(&h, &a, &b);
    let code = a.room().unwrap().code.clone();

    // 第三人用「加入」而不是「旁观」
    do_send(&h, &c, json!({"t": "room.join", "code": code}));
    let sp = cap_c.last_of("spectate").expect("满员后加入应自动进入旁观");
    assert_eq!(as_spectate(&sp).state, "playing", "应看到进行中的对局");
    assert!(cap_c.last_of("info").is_some(), "应提示已自动进入旁观");
    assert!(c.room().is_none(), "旁观者不应占用对局座位");
    assert!(c.spec_room().is_some());
    h.close();
}

/// 观战人数上限 20：第 21 人被拒绝。
#[tokio::test]
async fn spectate_room_full() {
    let h = new_test_hub().await;
    let (a, _cap_a) = join_tok(&h, "甲", "tok-a");
    let (b, cap_b) = join_tok(&h, "乙", "tok-b");
    invite_and_accept(&h, &a, &cap_b, &b, json!({}));
    begin_playing(&h, &a, &b);
    let code = a.room().unwrap().code.clone();
    for i in 0..20 {
        let (c, cap_c) = join(&h, &format!("观众{i}"));
        do_send(&h, &c, json!({"t": "room.spectate", "code": code}));
        assert_eq!(
            as_spectate(&cap_c.last_of("spectate").unwrap()).viewers,
            i + 1
        );
    }
    let (late, cap_late) = join(&h, "迟到者");
    do_send(&h, &late, json!({"t": "room.spectate", "code": code}));
    assert_eq!(cap_late.last_of("error").unwrap()["msg"], "观战人数已满");
    h.close();
}
