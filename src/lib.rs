//! 纸上打飞机 · 联机版（Rust 重写）。
//!
//! * [`game`] —— 纯规则引擎：1513 形飞机、棋盘、对局裁决与回放复算；
//! * [`app`]  —— 服务层：配置、会话、单人练习、房间 Hub、WebSocket / 长轮询、独立端口与 HTTP 服务。

pub mod app;
pub mod game;
