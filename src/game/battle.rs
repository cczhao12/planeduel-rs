//! 对局裁决：轮次、命中判定、连击、胜负与回放复算。

use std::fmt;

use serde::{Deserialize, Serialize};

use super::board::{Board, Placement, Rules};
use super::shape::Cell;
use super::GameError;

pub type Fb = Feedback;

/// 一次喊号的结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Feedback {
    /// 空
    #[serde(rename = "空")]
    Empty,
    /// 中（含死机残格的「中」，若开了迷惑规则）
    #[serde(rename = "中")]
    Hit,
    /// 死（机头命中，该架当场报废）
    #[serde(rename = "死")]
    Kill,
}

impl Feedback {
    pub fn as_str(&self) -> &'static str {
        match self {
            Feedback::Empty => "空",
            Feedback::Hit => "中",
            Feedback::Kill => "死",
        }
    }
}

impl fmt::Display for Feedback {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 一步喊号记录，用于回放与复算校验。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Move {
    pub by: i32,
    #[serde(with = "super::cell_serde")]
    pub cell: Cell,
    pub fb: Feedback,
}

/// 一发的裁决结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FireResult {
    pub by: i32,
    pub cell: Cell,
    pub fb: Feedback,
    /// -1 表示这一发没有打死飞机
    pub dead_plane: i32,
    pub turn: i32,
    pub finished: bool,
    pub winner: i32,
    /// 对手还剩几架活飞机
    pub alive_target: i32,
}

/// 一局对局（服务端权威状态）。
#[derive(Clone, Debug)]
pub struct Match {
    rules: Rules,
    boards: [Board; 2],
    shot: [[bool; 100]; 2],
    turn: i32,
    moves: Vec<Move>,
    finished: bool,
    winner: i32,
}

impl Match {
    pub fn new(rules: Rules, p1: Board, p2: Board, first: i32) -> Result<Match, GameError> {
        rules.validate()?;
        if !p1.ready() || !p2.ready() {
            return Err(GameError::NotReady);
        }
        if first != 0 && first != 1 {
            return Err(GameError::NotPlayer);
        }
        Ok(Match {
            rules,
            boards: [p1, p2],
            shot: [[false; 100]; 2],
            turn: first,
            moves: Vec::new(),
            finished: false,
            winner: -1,
        })
    }

    pub fn rules(&self) -> Rules {
        self.rules
    }
    pub fn turn(&self) -> i32 {
        self.turn
    }
    pub fn finished(&self) -> bool {
        self.finished
    }
    pub fn winner(&self) -> i32 {
        self.winner
    }
    pub fn moves(&self) -> &[Move] {
        &self.moves
    }
    pub fn board(&self, p: usize) -> &Board {
        &self.boards[p]
    }
    pub fn shot(&self, p: usize, c: Cell) -> bool {
        c.valid() && self.shot[p][c as usize]
    }

    /// 该玩家还剩几架活飞机。
    pub fn alive(&self, p: usize) -> i32 {
        self.boards[p]
            .planes()
            .iter()
            .filter(|pl| !pl.dead())
            .count() as i32
    }

    fn all_dead(&self, p: usize) -> bool {
        let b = &self.boards[p];
        b.count() > 0 && b.planes().iter().all(|pl| pl.dead())
    }

    /// 裁判核心：校验轮次 → 判定 → 处理连击 → 判胜负。
    pub fn fire(&mut self, by: i32, c: Cell) -> Result<FireResult, GameError> {
        if self.finished {
            return Err(GameError::Finished);
        }
        if !(0..=1).contains(&by) {
            return Err(GameError::NotPlayer);
        }
        if !c.valid() {
            return Err(GameError::OutOfBounds);
        }
        let byu = by as usize;
        if by != self.turn {
            return Err(GameError::NotYourTurn);
        }
        if self.shot[byu][c as usize] {
            return Err(GameError::Repeated);
        }
        self.shot[byu][c as usize] = true;

        let target_idx = 1 - byu;
        let mut fb = Feedback::Empty;
        let mut dead_plane = -1;
        {
            let target = &mut self.boards[target_idx];
            if target.occupied(c) {
                let idx = target.plane_at(c);
                let is_head = target.is_head_cell(c);
                let was_dead = target.planes[idx as usize].dead();
                let p = &mut target.planes[idx as usize];
                p.hits += 1;
                if was_dead {
                    // 已经报废的飞机：老实版答「空」，迷惑版继续答「中」
                    if self.rules.deception_on_dead_plane {
                        fb = Feedback::Hit;
                    }
                } else if is_head {
                    p.dead = true;
                    fb = Feedback::Kill;
                    dead_plane = idx;
                } else {
                    fb = Feedback::Hit;
                    // 非「只打机头」规则：机身 9 格全被打中也算击落（机头未被击中的情形）
                    if !self.rules.kill_by_head_only && p.hits == 9 {
                        p.dead = true;
                    }
                }
            }
        }
        self.moves.push(Move { by, cell: c, fb });

        // 连击：打空才换人（关闭连击时每发都换人）
        if !(self.rules.continue_on_hit && fb != Feedback::Empty) {
            self.turn = 1 - self.turn;
        }
        if self.all_dead(1 - byu) {
            self.finished = true;
            self.winner = by;
        }
        let alive_target = self.alive(1 - byu);
        Ok(FireResult {
            by,
            cell: c,
            fb,
            dead_plane,
            turn: self.turn,
            finished: self.finished,
            winner: self.winner,
            alive_target,
        })
    }

    /// 用「布阵 + 喊号序列」复算整局；与记录的反馈不一致即说明数据被改过。
    pub fn replay(
        rules: Rules,
        p1: &[Placement],
        p2: &[Placement],
        moves: &[Move],
        first: i32,
    ) -> Result<Match, GameError> {
        let b1 = Board::build_from(rules, p1)
            .map_err(|e| GameError::Replay(format!("玩家1布阵无效: {e}")))?;
        let b2 = Board::build_from(rules, p2)
            .map_err(|e| GameError::Replay(format!("玩家2布阵无效: {e}")))?;
        let mut m = Match::new(rules, b1, b2, first)?;
        for (i, mv) in moves.iter().enumerate() {
            let res = m
                .fire(mv.by, mv.cell)
                .map_err(|e| GameError::Replay(format!("第 {} 步无效: {}", i + 1, e)))?;
            if res.fb != mv.fb {
                return Err(GameError::Replay(format!(
                    "第 {} 步 {} 记录为 {}，复算为 {}",
                    i + 1,
                    mv.cell.name(),
                    mv.fb,
                    res.fb
                )));
            }
        }
        Ok(m)
    }
}

use super::shape::CellExt;
