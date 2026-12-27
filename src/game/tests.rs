//! 规则引擎单测：对应 Go 版 internal/game/game_test.go 与 rules_audit_test.go 的全部用例。

use rand::rngs::StdRng;
use rand::seq::SliceRandom;
use rand::SeedableRng;

use super::battle::{Feedback, Move};
use super::board::{Board, Placement, Rules};
use super::shape::{self, CellExt, ParseCell, DOWN, LEFT, RIGHT, UP};
use super::GameError;

/// 标准测试布阵：三架飞机互不重叠，占据 A-D 行左右两侧 + F-I 行左侧。
fn std_layout() -> Vec<Placement> {
    vec![
        Placement {
            row: 0,
            col: 0,
            orient: UP,
        },
        Placement {
            row: 0,
            col: 5,
            orient: UP,
        },
        Placement {
            row: 5,
            col: 0,
            orient: UP,
        },
    ]
}

fn must_board(r: Rules, ps: &[Placement]) -> Board {
    let mut b = Board::new(r);
    for p in ps {
        b.place(p.row, p.col, p.orient)
            .unwrap_or_else(|e| panic!("放置 {p:?} 失败: {e}"));
    }
    assert!(b.ready(), "棋盘未摆满：{}/{}", b.count(), r.planes);
    b
}

fn must_match(r: Rules, first: i32) -> super::Match {
    let layout = std_layout();
    super::Match::new(r, must_board(r, &layout), must_board(r, &layout), first).expect("建局失败")
}

fn cell(name: &str) -> u8 {
    ParseCell::parse(name).unwrap_or_else(|e| panic!("坐标 {name} 解析失败: {e}"))
}

#[test]
fn cell_name_round_trip() {
    let cases = [
        (0, 0, "A1"),
        (0, 2, "A3"),
        (3, 4, "D5"),
        (9, 9, "J10"),
        (5, 2, "F3"),
    ];
    for (row, col, name) in cases {
        let c = shape::new_cell(row, col);
        assert_eq!(c.name(), name);
        let parsed = ParseCell::parse(name).expect("parse");
        assert_eq!(parsed, c);
    }
    for bad in ["", "K1", "A0", "A11", "5", "AA"] {
        assert!(
            ParseCell::parse(bad).is_err(),
            "ParseCell({bad:?}) 应当报错"
        );
    }
    // 小写也认
    assert_eq!(ParseCell::parse("c5").unwrap(), shape::new_cell(2, 4));
    // 错误文案保持中文提示
    assert_eq!(
        ParseCell::parse("K1").unwrap_err().to_string(),
        "行必须是 A-J，收到 \"K\""
    );
    assert_eq!(
        ParseCell::parse("A11").unwrap_err().to_string(),
        "列必须是 1-10，收到 \"11\""
    );
}

#[test]
fn orientations_are_distinct_and_valid() {
    let mut seen: Vec<[[i32; 2]; 10]> = Vec::new();
    for o in 0..4 {
        let off = shape::outline(o);
        assert!(!seen.contains(&off), "朝向 {o} 与前面的朝向重复");
        seen.push(off);
        if o == UP {
            assert_eq!(off[0], [0, 2], "机头偏移不对");
        }
        let mut uniq: Vec<[i32; 2]> = Vec::new();
        for p in off {
            assert!(!uniq.contains(&p), "朝向 {o} 出现重复格子 {p:?}");
            uniq.push(p);
            assert!(
                (0..=9).contains(&p[0]) && (0..=9).contains(&p[1]),
                "朝向 {o} 越界: {p:?}"
            );
        }
    }
    let heads: std::collections::BTreeSet<[i32; 2]> =
        (0..4).map(|o| shape::outline(o)[0]).collect();
    assert_eq!(heads.len(), 4, "四个朝向的机头应位于不同位置");
    assert_eq!(shape::outline(RIGHT)[0], [2, 3], "机头朝右应在 (2,3)");
    assert_eq!(shape::outline(LEFT)[0], [2, 0], "机头朝左应在 (2,0)");
    // 朝向对 4 取模（与 Go 的 int(o)%4 一致）
    assert_eq!(shape::outline(4), shape::outline(UP));
    assert_eq!(shape::outline(5), shape::outline(RIGHT));
}

#[test]
fn shape_matches_hand_written_layout() {
    // 期望值按「机头在左/上/右/下」手写推导，独立于旋转表。
    let want: [(i32, [[i32; 2]; 10]); 4] = [
        (
            UP,
            [
                [0, 2],
                [1, 0],
                [1, 1],
                [1, 2],
                [1, 3],
                [1, 4],
                [2, 2],
                [3, 1],
                [3, 2],
                [3, 3],
            ],
        ),
        (
            RIGHT,
            [
                [2, 3],
                [0, 2],
                [1, 2],
                [2, 2],
                [3, 2],
                [4, 2],
                [2, 1],
                [1, 0],
                [2, 0],
                [3, 0],
            ],
        ),
        (
            DOWN,
            [
                [3, 2],
                [2, 0],
                [2, 1],
                [2, 2],
                [2, 3],
                [2, 4],
                [1, 2],
                [0, 1],
                [0, 2],
                [0, 3],
            ],
        ),
        (
            LEFT,
            [
                [2, 0],
                [0, 1],
                [1, 1],
                [2, 1],
                [3, 1],
                [4, 1],
                [2, 2],
                [1, 3],
                [2, 3],
                [3, 3],
            ],
        ),
    ];
    for (o, exp) in want {
        let got = shape::outline(o);
        let mut g: Vec<[i32; 2]> = got.to_vec();
        let mut e: Vec<[i32; 2]> = exp.to_vec();
        g.sort();
        e.sort();
        assert_eq!(g, e, "朝向 {o} 格子集合不符");
        assert_eq!(got[0], exp[0], "朝向 {o} 的第 0 个偏移不是机头");
    }
    let (hu, hr, hd, hl) = (
        shape::outline(UP)[0],
        shape::outline(RIGHT)[0],
        shape::outline(DOWN)[0],
        shape::outline(LEFT)[0],
    );
    assert!(
        hu[0] < 3 && hd[0] > 1 && hl[1] == 0 && hr[1] == 3,
        "机头方位不对"
    );
}

#[test]
fn plane_cell_count() {
    for o in 0..4 {
        let mut seen: Vec<[i32; 2]> = Vec::new();
        for p in shape::outline(o) {
            assert!(!seen.contains(&p), "朝向 {o} 出现重复格 {p:?}");
            seen.push(p);
        }
        assert_eq!(seen.len(), 10, "朝向 {o} 应为 10 格");
    }
    let b = must_board(Rules::default(), &std_layout());
    let (mut occ, mut heads) = (0, 0);
    for c in 0..100u8 {
        if b.occupied(c) {
            occ += 1;
        }
        if b.is_head_cell(c) {
            heads += 1;
        }
    }
    assert_eq!((occ, heads), (30, 3), "应有 30 个占用格 / 3 个机头");
}

#[test]
fn place_rejects() {
    let r = Rules::default();
    assert_eq!(
        Board::new(r).place(9, 9, UP).unwrap_err(),
        GameError::OutOfBounds
    );

    let mut b = Board::new(r);
    b.place(0, 0, UP).expect("首架应可放置");
    assert_eq!(
        b.place(1, 1, UP).unwrap_err(),
        GameError::Overlap,
        "重叠应被拒绝"
    );
    assert_eq!(b.count(), 1, "失败的放置改变了棋盘");

    let mut full = Board::new(Rules {
        planes: 1,
        ..Rules::default()
    });
    full.place(0, 0, UP).expect("place");
    assert_eq!(full.place(5, 0, UP).unwrap_err(), GameError::TooMany);
}

#[test]
fn no_touch_rule() {
    let r = Rules {
        no_touch: true,
        ..Rules::default()
    };
    let mut b = Board::new(r);
    b.place(0, 0, UP).expect("place");
    // 紧贴第一架的包围盒边缘（列 5 与列 4 相邻）
    assert_eq!(
        b.place(0, 5, UP).unwrap_err(),
        GameError::TooClose,
        "相邻放置应被拒绝"
    );
    b.place(5, 0, UP).expect("隔着 4 行空白应可放置");
}

#[test]
fn randomize_and_build_from() {
    let mut rng = StdRng::seed_from_u64(7);
    for i in 0..50 {
        let r = Rules {
            no_touch: i % 2 == 0,
            ..Rules::default()
        };
        let mut b = Board::new(r);
        b.randomize(&mut rng).expect("随机布阵失败");
        let ps = b.placements();
        assert_eq!(ps.len() as i32, r.planes);
        let b2 = Board::build_from(r, &ps).expect("按导出的布阵重建失败");
        for c in 0..100u8 {
            assert_eq!(
                b.occupied(c),
                b2.occupied(c),
                "重建后格子 {} 占用不一致",
                c.name()
            );
            assert_eq!(
                b.is_head_cell(c),
                b2.is_head_cell(c),
                "重建后格子 {} 机头标记不一致",
                c.name()
            );
        }
    }
}

#[test]
fn continue_on_hit_and_turn_switch() {
    let mut m = must_match(Rules::default(), 0);
    let res = m.fire(0, cell("A3")).expect("打机头应报死"); // 机头
    assert_eq!(res.fb, Feedback::Kill);
    assert_eq!(m.turn(), 0, "连击规则下打中应继续由 0 号出手");
    assert_eq!(m.fire(1, cell("E1")).unwrap_err(), GameError::NotYourTurn);
    assert_eq!(m.fire(0, cell("A3")).unwrap_err(), GameError::Repeated);
    let res = m.fire(0, cell("E1")).expect("空格应报空");
    assert_eq!(res.fb, Feedback::Empty);
    assert_eq!(m.turn(), 1, "打空应换人");
}

#[test]
fn deception_on_dead_plane() {
    // 开：死机残格继续答「中」
    let mut m = must_match(Rules::default(), 0);
    m.fire(0, cell("A3")).expect("kill"); // 打死 1 号棋盘的第一架
    let res = m.fire(0, cell("B1")).expect("shot"); // 该机残格
    assert_eq!(res.fb, Feedback::Hit, "迷惑规则下残格应报「中」");

    // 关：残格报「空」
    let r = Rules {
        deception_on_dead_plane: false,
        ..Rules::default()
    };
    let mut m2 = must_match(r, 0);
    m2.fire(0, cell("A3")).expect("kill");
    let res2 = m2.fire(0, cell("B1")).expect("shot");
    assert_eq!(res2.fb, Feedback::Empty, "关闭迷惑后残格应报「空」");
}

#[test]
fn kill_by_body_when_rule_disabled() {
    let r = Rules {
        kill_by_head_only: false,
        ..Rules::default()
    };
    let mut m = must_match(r, 0);
    let body = ["B1", "B2", "B3", "B4", "B5", "C3", "D2", "D3", "D4"];
    for (i, name) in body.iter().enumerate() {
        let res = m
            .fire(0, cell(name))
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(res.fb, Feedback::Hit, "{name} 应报「中」");
        if i < body.len() - 1 {
            assert_eq!(m.alive(1), 3, "第 {} 格就打死了飞机", i + 1);
        }
    }
    assert_eq!(m.alive(1), 2, "机身 9 格打光后应剩 2 架");
}

#[test]
fn win_and_replay() {
    let mut m = must_match(Rules::default(), 0);
    for name in ["A3", "A8", "F3"] {
        // 三架飞机的机头
        let res = m
            .fire(0, cell(name))
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(res.fb, Feedback::Kill, "{name} 应报死");
    }
    assert!(m.finished() && m.winner() == 0, "应判 0 号获胜");
    assert_eq!(m.fire(0, cell("J10")).unwrap_err(), GameError::Finished);

    let layout = std_layout();
    let rm =
        super::Match::replay(Rules::default(), &layout, &layout, m.moves(), 0).expect("回放失败");
    assert!(rm.finished() && rm.winner() == 0, "回放结果不一致");

    // 篡改日志应被回放抓出来
    let mut bad: Vec<Move> = m.moves().to_vec();
    bad[0].fb = Feedback::Hit;
    assert!(super::Match::replay(Rules::default(), &layout, &layout, &bad, 0).is_err());
}

#[test]
fn random_playouts_terminate() {
    let mut rng = StdRng::seed_from_u64(42);
    for round in 0..30 {
        let r = Rules::default();
        let mut b1 = Board::new(r);
        let mut b2 = Board::new(r);
        b1.randomize(&mut rng).expect("randomize");
        b2.randomize(&mut rng).expect("randomize");
        let mut m = super::Match::new(r, b1, b2, round % 2).expect("match");
        let mut orders = [[0u8; 100]; 2];
        for order in orders.iter_mut() {
            let mut perm: Vec<u8> = (0..100u8).collect();
            perm.shuffle(&mut rng);
            order.copy_from_slice(&perm);
        }
        let mut cursor = [0usize; 2];
        let mut guard = 0;
        while !m.finished() {
            guard += 1;
            assert!(guard <= 400, "第 {round} 局没有在合理步数内结束");
            let by = m.turn() as usize;
            let c = loop {
                assert!(cursor[by] < 100, "第 {round} 局：已无格可打却未分出胜负");
                let c = orders[by][cursor[by]];
                cursor[by] += 1;
                if !m.shot(by, c) {
                    break c;
                }
            };
            m.fire(by as i32, c)
                .unwrap_or_else(|e| panic!("随机开火 {} 失败: {e}", c.name()));
        }
        assert!(
            m.winner() == 0 || m.winner() == 1,
            "第 {round} 局胜者异常: {}",
            m.winner()
        );
    }
}

/// 默认规则下：把三架飞机的机身/机翅/机尾全部打光，但没碰机头 —— 不应该结束，也不应该击落任何一架。
#[test]
fn no_win_without_head_shot() {
    let r = Rules::default();
    let mut m = must_match(r, 0);
    let target = m.board(1).clone();
    let mut shots = 0;
    for i in 0..target.count() {
        let p = target.plane(i).expect("plane");
        for &c in p.cells.iter() {
            if c == p.head {
                continue; // 不动机头
            }
            let res = m
                .fire(0, c)
                .unwrap_or_else(|e| panic!("打 {} 失败: {e}", c.name()));
            shots += 1;
            assert_ne!(
                res.fb,
                Feedback::Kill,
                "打到 {} 判定了击落，但它不是机头",
                c.name()
            );
        }
    }
    assert_eq!(shots, 27, "应打 27 格非机头");
    assert!(!m.finished(), "只打机身就结束了对局 —— 规则错误");
    assert_eq!(m.alive(1), 3, "机头没中却击落了飞机");
    assert_eq!(
        m.board(1).plane(0).unwrap().hits(),
        9,
        "第一架应被打中 9 格"
    );
}

/// 「机身打光也算击落」的变体规则下，9 格才死亡（第 9 格触发），且仍然不影响其它飞机。
#[test]
fn kill_by_body_variant_isolated() {
    let r = Rules {
        kill_by_head_only: false,
        ..Rules::default()
    };
    let mut m = must_match(r, 0);
    let p = m.board(1).plane(0).expect("plane").clone();
    let mut n = 0;
    for &c in p.cells.iter() {
        if c == p.head {
            continue;
        }
        m.fire(0, c).expect("fire");
        n += 1;
    }
    assert_eq!(n, 9, "非机头格应为 9");
    assert_eq!(m.alive(1), 2, "变体规则下机身打光应击落 1 架");
    assert!(!m.finished(), "只击落 1 架不应结束对局");
}

// ---------------------------------------------------------------- 规则矩阵

#[test]
fn rule_matrix() {
    for decep in [false, true] {
        for head_only in [false, true] {
            // 必须用连击，保证三发都打在同一块棋盘上
            let r = Rules {
                continue_on_hit: true,
                deception_on_dead_plane: decep,
                kill_by_head_only: head_only,
                ..Rules::default()
            };
            let mut m = must_match(r, 0);
            let mut alive = [3i32, 3i32];
            // 三发：机身 → 机头(击落) → 死机残格
            let seq = [
                ("B1", Feedback::Hit),
                ("A3", Feedback::Kill),
                (
                    "B2",
                    if decep {
                        Feedback::Hit
                    } else {
                        Feedback::Empty
                    },
                ),
            ];
            for (i, (name, want)) in seq.iter().enumerate() {
                let by = m.turn();
                let target = (1 - by) as usize;
                let res = m.fire(by, cell(name)).unwrap_or_else(|e| {
                    panic!(
                        "[迷惑={decep} 机头击落={head_only}] 第{}发 失败: {e}",
                        i + 1
                    )
                });
                assert_eq!(
                    res.fb,
                    *want,
                    "[迷惑={decep} 机头击落={head_only}] 第{}发({name}) 反馈不符",
                    i + 1
                );
                if res.fb == Feedback::Kill {
                    alive[target] -= 1;
                }
                assert_eq!(m.alive(target), alive[target], "存活数不符");
            }
        }
    }
}

#[test]
fn turn_switch_matrix() {
    for cont in [false, true] {
        let r = Rules {
            continue_on_hit: cont,
            ..Rules::default()
        };
        let mut m = must_match(r, 0);
        let by = m.turn();
        let res = m.fire(by, cell("B1")).expect("第一发应命中");
        assert_eq!(res.fb, Feedback::Hit);
        if cont {
            assert_eq!(m.turn(), by, "连击开启时打中应继续出手");
        } else {
            assert_ne!(m.turn(), by, "连击关闭时打中应换人");
        }
        // 无论哪种规则，打空一定换人
        let by2 = m.turn();
        m.fire(by2, cell("J10")).expect("fire");
        assert_ne!(m.turn(), by2, "打空必须换人（连击={cont}）");
    }
}

#[test]
fn full_sweep_invariants() {
    for cont in [false, true] {
        for decep in [false, true] {
            let r = Rules {
                continue_on_hit: cont,
                deception_on_dead_plane: decep,
                kill_by_head_only: true,
                ..Rules::default()
            };
            let mut m = must_match(r, 0);
            let mut orders = [[0u8; 100]; 2];
            let mut rng = StdRng::seed_from_u64(1);
            for order in orders.iter_mut() {
                let mut perm: Vec<u8> = (0..100u8).collect();
                perm.shuffle(&mut rng);
                order.copy_from_slice(&perm);
            }
            let mut cursor = [0usize; 2];
            let mut kills = 0;
            for _guard in 0..400 {
                if m.finished() {
                    break;
                }
                let by = m.turn() as usize;
                assert!(
                    cursor[by] < 100,
                    "[连击={cont} 迷惑={decep}] {by} 号已无格可打但未结束"
                );
                let res = m.fire(by as i32, orders[by][cursor[by]]).expect("开火失败");
                cursor[by] += 1;
                if res.fb == Feedback::Kill {
                    kills += 1;
                }
            }
            assert!(
                m.finished(),
                "[连击={cont} 迷惑={decep}] 没有在合理步数内结束"
            );
            assert!(
                kills >= 3,
                "[连击={cont} 迷惑={decep}] 「死」至少 3 次，实际 {kills}"
            );
            let loser = 1 - m.winner();
            assert_eq!(m.alive(loser as usize), 0, "输家应剩 0 架");
            let dead = (3 - m.alive(0)) + (3 - m.alive(1));
            assert_eq!(kills, dead, "「死」次数 != 死亡飞机数");
        }
    }
}

#[test]
fn head_is_only_kill_switch() {
    let mut m = must_match(Rules::default(), 0);
    for i in 0..3 {
        let cells_vec = m.board(1).plane(i).expect("plane").cells;
        let head = m.board(1).plane(i).expect("plane").head;
        for &c in cells_vec.iter() {
            if c == head {
                continue;
            }
            let by = m.turn();
            m.fire(by, c).expect("fire");
        }
    }
    assert!(
        m.alive(0) == 3 && m.alive(1) == 3 && !m.finished(),
        "只打机身不应击落"
    );
}

#[test]
fn fire_rejects() {
    let r = Rules {
        continue_on_hit: true,
        ..Rules::default()
    };
    let mut m = must_match(r, 0);
    assert_eq!(m.fire(1, cell("A1")).unwrap_err(), GameError::NotYourTurn);
    m.fire(0, cell("B1")).expect("命中 → 仍是 0 号");
    assert_eq!(m.fire(0, cell("B1")).unwrap_err(), GameError::Repeated);
    assert!(m.fire(0, 200u8).is_err(), "非法坐标应拒绝");
    assert!(m.fire(2, cell("B2")).is_err(), "非法玩家应拒绝");
}

#[test]
fn replay_matches_every_game() {
    let mut rng = StdRng::seed_from_u64(2026);
    for round in 0..20 {
        let r = Rules {
            continue_on_hit: round % 2 == 0,
            deception_on_dead_plane: round % 3 != 0,
            ..Rules::default()
        };
        let mut b0 = Board::new(r);
        let mut b1 = Board::new(r);
        b0.randomize(&mut rng).expect("randomize");
        b1.randomize(&mut rng).expect("randomize");
        let mut m = super::Match::new(r, b0.clone(), b1.clone(), round % 2).expect("match");
        for _guard in 0..300 {
            if m.finished() {
                break;
            }
            let by = m.turn();
            let c: u8 = (rand::Rng::gen_range(&mut rng, 0..100)) as u8;
            if m.shot(by as usize, c) {
                continue;
            }
            m.fire(by, c).expect("fire");
        }
        let replayed =
            super::Match::replay(r, &b0.placements(), &b1.placements(), m.moves(), round % 2)
                .unwrap_or_else(|e| panic!("第 {round} 局回放失败: {e}"));
        assert_eq!(replayed.winner(), m.winner(), "第 {round} 局回放胜者不一致");
        assert_eq!(
            replayed.finished(),
            m.finished(),
            "第 {round} 局回放结束状态不一致"
        );
    }
}

#[test]
fn rules_serde_defaults_and_validate() {
    // 缺省字段取默认规则
    let r: Rules = serde_json::from_str("{}").expect("parse");
    assert_eq!(r, Rules::default());
    assert!(Rules {
        planes: 0,
        ..Rules::default()
    }
    .validate()
    .is_err());
    assert!(Rules {
        planes: 6,
        ..Rules::default()
    }
    .validate()
    .is_err());
    assert!(Rules {
        planes: 5,
        ..Rules::default()
    }
    .validate()
    .is_ok());
    // JSON 字段名与 Go 版一致
    let v = serde_json::to_value(Rules::default()).unwrap();
    for key in [
        "planes",
        "no_touch",
        "continue_on_hit",
        "deception_on_dead_plane",
        "kill_by_head_only",
    ] {
        assert!(v.get(key).is_some(), "缺少字段 {key}");
    }
}

#[test]
fn move_and_feedback_json_uses_readable_names() {
    let mv = Move {
        by: 0,
        cell: cell("C5"),
        fb: Feedback::Kill,
    };
    let s = serde_json::to_string(&mv).unwrap();
    assert_eq!(s, r#"{"by":0,"cell":"C5","fb":"死"}"#);
    let back: Move = serde_json::from_str(&s).unwrap();
    assert_eq!(back, mv);
}
