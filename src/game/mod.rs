//! 规则引擎：1513 形飞机（机头 1 + 机翅 5 + 机身 1 + 机尾 3 = 10 格）、棋盘与对局裁决。
//!
//! 这里的全部逻辑都与 Go 原版逐行对齐：同样的格子编号、同样的旋转表、同样的错误文案。

use std::fmt;

pub mod battle;
pub mod board;
pub mod shape;

pub use battle::{Feedback, FireResult, Match, Move};
pub use board::{Board, Placement, Rules};
pub use shape::{Cell, Orientation};

#[cfg(test)]
mod tests;

/// 规则引擎的统一错误类型（文案与 Go 原版保持一致）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GameError {
    /// 飞机超出棋盘
    OutOfBounds,
    /// 飞机重叠了
    Overlap,
    /// 飞机贴在一起了（NoTouch 规则）
    TooClose,
    /// 飞机数量已满
    TooMany,
    /// 随机布阵失败
    NoRoom,
    /// 双方都要先布好阵
    NotReady,
    /// 飞机数量只能是 1-5 架
    InvalidPlanes,
    /// 对局已经结束了
    Finished,
    /// 还没轮到你喊号
    NotYourTurn,
    /// 这一格已经打过了
    Repeated,
    /// 没有这个玩家
    NotPlayer,
    /// 坐标解析失败（带中文提示）
    BadCell(String),
    /// 回放复算不一致
    Replay(String),
}

impl fmt::Display for GameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GameError::OutOfBounds => f.write_str("飞机超出棋盘"),
            GameError::Overlap => f.write_str("飞机重叠了"),
            GameError::TooClose => f.write_str("飞机贴在一起了（本局规则禁止相邻）"),
            GameError::TooMany => f.write_str("飞机数量已满"),
            GameError::NoRoom => f.write_str("随机布阵失败，请重试"),
            GameError::NotReady => f.write_str("双方都要先布好阵"),
            GameError::InvalidPlanes => f.write_str("飞机数量只能是 1-5 架"),
            GameError::Finished => f.write_str("对局已经结束了"),
            GameError::NotYourTurn => f.write_str("还没轮到你喊号"),
            GameError::Repeated => f.write_str("这一格已经打过了"),
            GameError::NotPlayer => f.write_str("没有这个玩家"),
            GameError::BadCell(msg) => f.write_str(msg),
            GameError::Replay(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for GameError {}

/// 序列化 `Cell` 为 "C5" 这样的可读坐标（与前后端、回放格式一致）。
pub mod cell_serde {
    use super::shape::{CellExt, ParseCell};
    use super::Cell;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(c: &Cell, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&c.name())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Cell, D::Error> {
        let raw = String::deserialize(d)?;
        ParseCell::parse(&raw).map_err(serde::de::Error::custom)
    }
}
