//! 布阵阶段单测（对应 placing_test.go）。

use std::time::{Duration, SystemTime};

use serde_json::json;

use super::*;
use crate::game::{Board, GameError, Rules};

/// 邀请接受后应进入布阵阶段，棋盘是空的（不再自动随机）。
#[tokio::test]
async fn placing_phase_starts_empty() {
    let h = new_test_hub().await;
    let (a, cap_a) = join(&h, "甲");
    let (b, cap_b) = join(&h, "乙");
    invite_and_accept(&h, &a, &cap_b, &b, json!({}));

    let v = as_room(&cap_a.last_of("room").expect("没有房间消息"));
    assert_eq!(v.state, "placing", "开局前应为布阵阶段");
    assert!(
        v.my_cells.is_empty(),
        "布阵阶段棋盘应为空，实际 {} 格",
        v.my_cells.len()
    );
    assert!(v.place_deadline_ms > 0, "应带布阵倒计时");
    assert!(!v.my_ready && !v.opp_ready, "初始都不应处于已就绪状态");
    h.close();
}

/// 玩家自己摆放：合法布阵被接受，非法布阵被拒绝并回显当前状态。
#[tokio::test]
async fn placing_set_valid_and_invalid() {
    let h = new_test_hub().await;
    let (a, cap_a) = join(&h, "甲");
    let (b, cap_b) = join(&h, "乙");
    invite_and_accept(&h, &a, &cap_b, &b, json!({}));

    // 合法：三架互不重叠
    do_send(
        &h,
        &a,
        json!({"t": "placing.set", "placements": sample_placements()}),
    );
    let v = as_room(&cap_a.last_of("room").unwrap());
    assert_eq!(v.my_planes.len(), 3, "应下发 3 架飞机的格子");
    assert_eq!(v.my_cells.len(), 30, "三架共 30 格");
    assert!(
        !v.my_planes[0].head.is_empty() && v.my_planes[0].cells.len() == 10,
        "每架应有 10 格且带机头"
    );
    assert_eq!(v.placed.len(), 3);
    assert_eq!(v.my_planes[0].head, "A3", "朝上放在 (0,0) 的机头应为 A3");

    // 非法：两架重叠
    let overlap = vec![
        crate::game::Placement {
            row: 0,
            col: 0,
            orient: 0,
        },
        crate::game::Placement {
            row: 0,
            col: 0,
            orient: 0,
        },
        crate::game::Placement {
            row: 5,
            col: 0,
            orient: 0,
        },
    ];
    let before = cap_a.count_of("error");
    do_send(&h, &a, json!({"t": "placing.set", "placements": overlap}));
    assert!(cap_a.count_of("error") > before, "重叠布阵应被拒绝");
    assert_eq!(cap_a.last_of("error").unwrap()["msg"], "飞机重叠了");
    // 拒绝后棋盘不应被改动
    let rm2 = cap_a.last_of("room").unwrap();
    assert_eq!(
        as_room(&rm2).my_planes.len(),
        3,
        "非法布阵不应覆盖已确认的布阵"
    );
    h.close();
}

/// 按下「开始」后布阵锁定：再提交修改会被拒绝；对手还没开始时可以取消。
#[tokio::test]
async fn placing_locks_after_ready() {
    let h = new_test_hub().await;
    let (a, cap_a) = join(&h, "甲");
    let (b, cap_b) = join(&h, "乙");
    invite_and_accept(&h, &a, &cap_b, &b, json!({}));

    do_send(
        &h,
        &a,
        json!({"t": "placing.set", "placements": sample_placements()}),
    );
    do_send(&h, &a, json!({"t": "placing.ready", "ready": true}));
    let v = as_room(&cap_a.last_of("room").unwrap());
    assert!(v.my_ready && v.state == "placing", "应按开始但还没开局");

    // 锁定后再改：必须被拒
    let before = cap_a.count_of("error");
    do_send(
        &h,
        &a,
        json!({"t": "placing.set", "placements": sample_placements()}),
    );
    assert!(cap_a.count_of("error") > before, "锁定后不应允许再修改布阵");
    assert_eq!(
        cap_a.last_of("error").unwrap()["msg"],
        "布阵已锁定，不能再修改"
    );
    // 随机按钮同样应被拒
    let before2 = cap_a.count_of("error");
    do_send(&h, &a, json!({"t": "placing.rand"}));
    assert!(
        cap_a.count_of("error") > before2,
        "锁定后不应允许再随机布阵"
    );
    assert_eq!(
        cap_a.last_of("error").unwrap()["msg"],
        "布阵已锁定，不能再修改"
    );
    let errors_after_rand = cap_a.count_of("error");

    // 对手还没开始时可以取消，取消后恢复可编辑
    do_send(&h, &a, json!({"t": "placing.ready", "ready": false}));
    do_send(
        &h,
        &a,
        json!({"t": "placing.set", "placements": sample_placements()}),
    );
    let v2 = as_room(&cap_a.last_of("room").unwrap());
    assert!(!v2.my_ready, "取消后应恢复未就绪");
    assert_eq!(
        cap_a.count_of("error"),
        errors_after_rand,
        "取消后重新布阵不应报错"
    );
    h.close();
}

/// 双方都按开始 → 用各自的布阵开局，服务端棋盘与提交的布阵一致。
#[tokio::test]
async fn placing_both_ready_starts_match() {
    let h = new_test_hub().await;
    let (a, cap_a) = join(&h, "甲");
    let (b, cap_b) = join(&h, "乙");
    invite_and_accept(&h, &a, &cap_b, &b, json!({}));

    do_send(
        &h,
        &a,
        json!({"t": "placing.set", "placements": sample_placements()}),
    );
    do_send(&h, &a, json!({"t": "placing.ready", "ready": true}));
    do_send(&h, &b, json!({"t": "placing.rand"}));
    do_send(&h, &b, json!({"t": "placing.ready", "ready": true}));

    let v = as_room(&cap_a.last_of("room").unwrap());
    assert_eq!(v.state, "playing", "双方就绪后应开局");
    assert_eq!(v.my_cells.len(), 30, "开局后应看到 30 格布阵");

    // 服务端棋盘应与提交的布阵一致（用机头校验）
    let room = a.room().expect("room");
    let g = room.inner.lock().unwrap();
    let board = g.m.as_ref().unwrap().board(v.me as usize);
    let heads: Vec<String> = (0..board.count())
        .map(|i| crate::game::shape::CellExt::name(board.plane(i).unwrap().head))
        .collect();
    assert_eq!(heads, vec!["A3", "A8", "F3"], "机头应与提交的布阵一致");
    h.close();
}

/// 没放满就按开始 → 拒绝。
#[tokio::test]
async fn placing_ready_requires_full_board() {
    let h = new_test_hub().await;
    let (a, cap_a) = join(&h, "甲");
    let (b, cap_b) = join(&h, "乙");
    invite_and_accept(&h, &a, &cap_b, &b, json!({}));

    let before = cap_a.count_of("error");
    do_send(&h, &a, json!({"t": "placing.ready", "ready": true}));
    assert!(cap_a.count_of("error") > before, "没布阵就按开始应被拒绝");
    assert_eq!(
        cap_a.last_of("error").unwrap()["msg"],
        "先把 3 架飞机都放好"
    );

    // 只放一架也不行
    let one = vec![sample_placements()[0]];
    do_send(&h, &a, json!({"t": "placing.set", "placements": one}));
    do_send(&h, &a, json!({"t": "placing.ready", "ready": true}));
    assert_eq!(
        cap_a.last_of("error").unwrap()["msg"],
        "先把 3 架飞机都放好"
    );

    // 超过数量 → 拒绝
    let mut four = sample_placements();
    four.push(crate::game::Placement {
        row: 5,
        col: 5,
        orient: 0,
    });
    do_send(&h, &a, json!({"t": "placing.set", "placements": four}));
    assert_eq!(cap_a.last_of("error").unwrap()["msg"], "飞机数量已满");
    h.close();
}

/// 布阵超时：没按开始的一方自动随机布阵并直接开局。
#[tokio::test]
async fn placing_timeout_auto_random() {
    let h = new_test_hub().await;
    let (a, cap_a) = join(&h, "甲");
    let (b, cap_b) = join(&h, "乙");
    invite_and_accept(&h, &a, &cap_b, &b, json!({}));

    do_send(
        &h,
        &a,
        json!({"t": "placing.set", "placements": sample_placements()}),
    );
    do_send(&h, &a, json!({"t": "placing.ready", "ready": true}));

    // 把倒计时推到过去
    let room = a.room().expect("room");
    room.inner.lock().unwrap().place_deadline = Some(SystemTime::now() - Duration::from_secs(1));
    h.tick();

    {
        let g = room.inner.lock().unwrap();
        assert_eq!(g.state, "playing", "超时应自动开局");
        assert!(g.ready[1], "超时方应被标记就绪");
        assert_eq!(g.placed[1].len(), 3, "超时方应被自动随机布阵");
    }
    assert_eq!(
        as_room(&cap_a.last_of("room").unwrap()).state,
        "playing",
        "视图应变为 playing"
    );
    h.close();
}

/// 随机按钮：服务端生成 3 架合法布阵；清除：提交空布阵。
#[tokio::test]
async fn placing_random_button() {
    let h = new_test_hub().await;
    let (a, cap_a) = join(&h, "甲");
    let (b, cap_b) = join(&h, "乙");
    invite_and_accept(&h, &a, &cap_b, &b, json!({}));

    do_send(&h, &a, json!({"t": "placing.rand"}));
    let v = as_room(&cap_a.last_of("room").unwrap());
    assert_eq!(v.placed.len(), 3, "随机应给 3 架，实际 {}", v.placed.len());
    // 服务端复算应通过
    if let Err(e) = Board::build_from(Rules::default(), &v.placed) {
        panic!("随机布阵本身应合法：{e}");
    }
    // 清除：提交空布阵
    do_send(&h, &a, json!({"t": "placing.set", "placements": []}));
    let v2 = as_room(&cap_a.last_of("room").unwrap());
    assert_eq!(v2.my_cells.len(), 0, "清空后不应有格子");
    assert!(v2.placed.is_empty());
    let _ = GameError::NotReady;
    h.close();
}

/// 还没进入房间就布阵：明确报错。
#[tokio::test]
async fn placing_requires_room() {
    let h = new_test_hub().await;
    let (d, cap_d) = join(&h, "丁");
    for msg in [
        json!({"t": "placing.set", "placements": []}),
        json!({"t": "placing.ready", "ready": true}),
        json!({"t": "placing.rand"}),
    ] {
        let before = cap_d.count_of("error");
        do_send(&h, &d, msg);
        assert!(cap_d.count_of("error") > before);
        assert_eq!(cap_d.last_of("error").unwrap()["msg"], "你还没有进入房间");
    }
    h.close();
}
