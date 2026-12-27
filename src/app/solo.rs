//! 单人视角对局：玩家 0 是我，玩家 1 是陪练机器人。
//! 视角规则与纸面对战纸一致：我能看到自己的布阵图，敌情图只记录我打出的结果。

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use rand::seq::SliceRandom;
use rand::Rng;
use rand::SeedableRng;
use serde::{Deserialize, Serialize};

use super::{board_plane_views, now, Mark, PlaneView};
use crate::game::shape::CellExt;
use crate::game::{Cell, Feedback, GameError, Match, Rules};

/// 单人局失败原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SoloError {
    /// 对局已经结束了
    Finished,
    /// 规则引擎报错
    Game(GameError),
}

impl From<GameError> for SoloError {
    fn from(e: GameError) -> Self {
        SoloError::Game(e)
    }
}

impl std::fmt::Display for SoloError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SoloError::Finished => f.write_str("对局已经结束了"),
            SoloError::Game(e) => write!(f, "{e}"),
        }
    }
}

struct SoloInner {
    m: Match,
    rng: rand::rngs::StdRng,
    bot_q: VecDeque<Cell>,
    /// 是否开启「命中后试探相邻」的智能陪练（默认关闭，避免比人还强）
    smart: bool,
    last: Option<Vec<Mark>>,
    my_shots: i32,
    my_hits: i32,
    bot_shot: i32,
    bot_hit: i32,
}

/// 单人视角的一局。
pub struct Solo {
    pub id: String,
    pub me: String,
    pub rules: Rules,
    inner: Mutex<SoloInner>,
    created: SystemTime,
    created_at: DateTime<Utc>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct SoloView {
    pub id: String,
    pub me: String,
    pub rules: Rules,
    pub finished: bool,
    /// 0=我赢，1=机器人赢（未结束时为 -1）
    pub winner: i32,
    pub alive: i32,
    pub enemy_alive: i32,
    /// 布阵图上的飞机格（打平，兼容旧前端）
    pub my_planes: Vec<String>,
    /// 按机分组：每架的格子/机头/是否存活
    pub my_plane_groups: Vec<PlaneView>,
    /// 练习局结束后亮出陪练的布阵
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub enemy_planes: Vec<PlaneView>,
    /// 我的机头
    pub my_heads: Vec<String>,
    /// 对手打在我棋盘上的结果
    pub my_marks: Vec<Mark>,
    /// 我打在敌情图上的结果
    pub enemy_marks: Vec<Mark>,
    /// 刚才这一回合的经过（还没开过火时为 null，与 Go 版 nil slice 一致）
    pub last: Option<Vec<Mark>>,
    pub shots: i32,
    pub hits: i32,
    pub bot_shots: i32,
    pub bot_hits: i32,
    pub created_at: DateTime<Utc>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub struct SoloStore {
    mu: Mutex<HashMap<String, Arc<Solo>>>,
    rng: Mutex<rand::rngs::StdRng>,
}

impl SoloStore {
    pub fn new(seed: i64) -> SoloStore {
        SoloStore {
            mu: Mutex::new(HashMap::new()),
            rng: Mutex::new(rand::rngs::StdRng::seed_from_u64(seed as u64)),
        }
    }

    pub fn new_solo(&self, rules: Rules, me: &str) -> Result<Arc<Solo>, SoloError> {
        rules.validate()?;
        let (mine, theirs, sub_seed) = {
            let mut rng = lock(&self.rng);
            let mut mine = crate::game::Board::new(rules);
            mine.randomize(&mut *rng)?;
            let mut theirs = crate::game::Board::new(rules);
            theirs.randomize(&mut *rng)?;
            let sub_seed: i64 = rng.gen();
            (mine, theirs, sub_seed)
        };
        let m = Match::new(rules, mine, theirs, 0)?; // 我先手
        let solo = Arc::new(Solo {
            id: super::config::random_token(6),
            me: me.to_string(),
            rules,
            inner: Mutex::new(SoloInner {
                m,
                rng: rand::rngs::StdRng::seed_from_u64(sub_seed as u64),
                bot_q: VecDeque::new(),
                smart: false,
                last: None,
                my_shots: 0,
                my_hits: 0,
                bot_shot: 0,
                bot_hit: 0,
            }),
            created: now(),
            created_at: Utc::now(),
        });
        lock(&self.mu).insert(solo.id.clone(), solo.clone());
        Ok(solo)
    }

    pub fn get(&self, id: &str) -> Option<Arc<Solo>> {
        lock(&self.mu).get(id).cloned()
    }

    /// 清理超过 `max_age` 没动过的对局。
    pub fn gc(&self, max_age: Duration) -> usize {
        let mut map = lock(&self.mu);
        let now = now();
        let before = map.len();
        map.retain(|_, v| now.duration_since(v.created).unwrap_or(Duration::ZERO) <= max_age);
        before - map.len()
    }
}

impl Solo {
    /// 处理我的一发，然后让机器人回合自动打完。
    pub fn fire(&self, c: Cell) -> Result<SoloView, SoloError> {
        let mut inner = lock(&self.inner);
        if inner.m.finished() {
            return Err(SoloError::Finished);
        }
        let res = inner.m.fire(0, c)?;
        inner.my_shots += 1;
        if res.fb != Feedback::Empty {
            inner.my_hits += 1;
        }
        inner.last = Some(vec![Mark {
            cell: c.name(),
            fb: res.fb.as_str().to_string(),
            by: 0,
        }]);

        // 机器人回合：连击规则下可能连打好几发
        for _guard in 0..200 {
            if inner.m.finished() || inner.m.turn() != 1 {
                break;
            }
            let Some(bc) = Self::bot_pick(&mut inner) else {
                break;
            };
            let Ok(r2) = inner.m.fire(1, bc) else {
                break;
            };
            inner.bot_shot += 1;
            if r2.fb != Feedback::Empty {
                inner.bot_hit += 1;
                if inner.smart {
                    Self::push_neighbors(&mut inner, bc);
                }
            }
            if r2.fb == Feedback::Kill {
                inner.bot_q.clear(); // 打死了就换个区域重新找
            }
            inner.last.as_mut().expect("just set").push(Mark {
                cell: bc.name(),
                fb: r2.fb.as_str().to_string(),
                by: 1,
            });
            if !self.rules.continue_on_hit || r2.fb == Feedback::Empty {
                break;
            }
        }
        Ok(self.view_locked(&inner))
    }

    /// 优先打已知命中点周围，否则随机找没打过的格子。
    fn bot_pick(inner: &mut SoloInner) -> Option<Cell> {
        while let Some(c) = inner.bot_q.pop_front() {
            if !inner.m.shot(1, c) {
                return Some(c);
            }
        }
        let mut order: Vec<Cell> = (0..100u8).collect();
        order.shuffle(&mut inner.rng);
        order.into_iter().find(|&c| !inner.m.shot(1, c))
    }

    fn push_neighbors(inner: &mut SoloInner, c: Cell) {
        let r = c.row();
        let col = c.col();
        for (dr, dc) in [(-1, 0), (1, 0), (0, -1), (0, 1)] {
            let rr = r + dr;
            let cc = col + dc;
            if !(0..=9).contains(&rr) || !(0..=9).contains(&cc) {
                continue;
            }
            let n = crate::game::shape::new_cell(rr, cc);
            if !inner.m.shot(1, n) {
                inner.bot_q.push_back(n);
            }
        }
    }

    /// 当前视角快照。
    pub fn view(&self) -> SoloView {
        let inner = lock(&self.inner);
        self.view_locked(&inner)
    }

    fn view_locked(&self, inner: &SoloInner) -> SoloView {
        let m = &inner.m;
        let mut v = SoloView {
            id: self.id.clone(),
            me: self.me.clone(),
            rules: self.rules,
            finished: m.finished(),
            winner: m.winner(),
            alive: m.alive(0),
            enemy_alive: m.alive(1),
            my_planes: Vec::new(),
            my_plane_groups: Vec::new(),
            enemy_planes: Vec::new(),
            my_heads: Vec::new(),
            my_marks: Vec::new(),
            enemy_marks: Vec::new(),
            last: inner.last.clone(),
            shots: inner.my_shots,
            hits: inner.my_hits,
            bot_shots: inner.bot_shot,
            bot_hits: inner.bot_hit,
            created_at: self.created_at,
        };
        let mine = m.board(0);
        let mut groups = Vec::with_capacity(mine.count());
        for i in 0..mine.count() {
            let p = mine.plane(i).expect("index in range");
            let mut pv = PlaneView {
                alive: !p.dead(),
                head: p.head.name(),
                cells: Vec::with_capacity(p.cells.len()),
            };
            for &c in p.cells.iter() {
                let name = c.name();
                pv.cells.push(name.clone());
                v.my_planes.push(name);
            }
            v.my_heads.push(p.head.name());
            groups.push(pv);
        }
        v.my_plane_groups = groups;
        for mv in m.moves() {
            let mk = Mark {
                cell: mv.cell.name(),
                fb: mv.fb.as_str().to_string(),
                by: mv.by,
            };
            if mv.by == 1 {
                v.my_marks.push(mk);
            } else {
                v.enemy_marks.push(mk);
            }
        }
        // 练习局同样在结束后亮牌，方便对着真实机位复盘
        if m.finished() {
            v.enemy_planes = board_plane_views(m.board(1));
        }
        v
    }
}
