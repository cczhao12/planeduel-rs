//! 应用层：配置、会话、房间/对局 Hub、长轮询、WebSocket、独立端口与 HTTP 服务。

pub mod config;
pub mod hub;
pub mod port;
pub mod server;
pub mod session;
pub mod solo;
pub mod ws;

#[cfg(test)]
mod tests;

use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::game::shape::CellExt;
use crate::game::Board;

/// 一步喊号的公开记录（谁打了哪格、结果如何）。
#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct Mark {
    pub cell: String,
    pub fb: String,
    pub by: i32,
}

/// 单架飞机在视图里的形态：格子列表 + 机头，前端按序号上色。
#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct PlaneView {
    pub cells: Vec<String>,
    pub head: String,
    pub alive: bool,
}

/// 直接从权威棋盘导出每架飞机的格子与机头（结束后亮牌用）。
/// 不依赖 placed[]，即使布阵是服务端超时补的随机阵也能正确还原。
pub fn board_plane_views(b: &Board) -> Vec<PlaneView> {
    let mut out = Vec::with_capacity(b.count());
    for i in 0..b.count() {
        let Some(p) = b.plane(i) else { continue };
        let pv = PlaneView {
            alive: !p.dead(),
            head: p.head.name(),
            cells: p.cells.iter().map(|c| c.name()).collect(),
        };
        out.push(pv);
    }
    out
}

/// 当前墙上时间（会话、房间、限频统一用 `SystemTime`，避免单调时钟无法回拨导致测试不可控）。
pub fn now() -> SystemTime {
    SystemTime::now()
}

/// 当前 Unix 毫秒时间戳。
pub fn now_ms() -> i64 {
    epoch_ms(SystemTime::now())
}

/// 把 `SystemTime` 转成 Unix 毫秒时间戳（早于 1970 时返回 0）。
pub fn epoch_ms(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
