//! 格子坐标与飞机形状（1513 形，四个朝向）。

use super::GameError;

/// 0..99 的格子编号：`row * 10 + col`，row 0..9 对应 A..J，col 0..9 对应 1..10。
pub type Cell = u8;

/// 0..=9 视为合法格子；越界编号（如 200）不合法。
#[inline]
pub fn cell_valid(c: Cell) -> bool {
    (c as usize) < 100
}

#[inline]
pub fn new_cell(row: i32, col: i32) -> Cell {
    (row * 10 + col) as Cell
}

/// 解析 "C5" / "c5" 这样的叫号（与 Go 版 `ParseCell` 等价）。
pub struct ParseCell;

impl ParseCell {
    pub fn parse(s: &str) -> Result<Cell, GameError> {
        let bytes = s.as_bytes();
        if bytes.len() < 2 {
            return Err(GameError::BadCell(format!(
                "坐标 \"{s}\" 格式不对，应形如 C5"
            )));
        }
        let mut r = bytes[0];
        if r.is_ascii_lowercase() {
            r -= b'a' - b'A';
        }
        if !(b'A'..=b'J').contains(&r) {
            let first: String = s.chars().next().map(|c| c.to_string()).unwrap_or_default();
            return Err(GameError::BadCell(format!(
                "行必须是 A-J，收到 \"{first}\""
            )));
        }
        let rest = &s[1..];
        match rest.parse::<i32>() {
            Ok(n) if (1..=10).contains(&n) => Ok(new_cell((r - b'A') as i32, n - 1)),
            _ => Err(GameError::BadCell(format!(
                "列必须是 1-10，收到 \"{rest}\""
            ))),
        }
    }
}

/// 给 `Cell` 挂上常用方法（Rust 里不能给类型别名加 inherent impl，用扩展 trait 保持 `c.name()` 的写法）。
pub trait CellExt {
    fn row(self) -> i32;
    fn col(self) -> i32;
    fn valid(self) -> bool;
    /// 纸面叫号写法，例如 "C5"。
    fn name(self) -> String;
}

impl CellExt for u8 {
    #[inline]
    fn row(self) -> i32 {
        self as i32 / 10
    }
    #[inline]
    fn col(self) -> i32 {
        self as i32 % 10
    }
    #[inline]
    fn valid(self) -> bool {
        cell_valid(self)
    }
    fn name(self) -> String {
        let r = (b'A' + (self.row() as u8)) as char;
        format!("{}{}", r, self.col() + 1)
    }
}

/// 飞机朝向：机头朝上 / 右 / 下 / 左。
pub type Orientation = i32;
pub const UP: Orientation = 0;
pub const RIGHT: Orientation = 1;
pub const DOWN: Orientation = 2;
pub const LEFT: Orientation = 3;

/// 四个朝向的 10 个格子偏移（行, 列），第 0 个恒为机头。
/// 由「机头朝上」的 1513 形状顺时针旋转 90° 三次得到（与 Go 版 init 的旋转算法结果一致，
/// 单测 `shape_matches_hand_written_layout` 独立校验）。
const OUTLINES: [[[i32; 2]; 10]; 4] = [
    // Up：头(0,2) 翅第1行 身(2,2) 尾第3行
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
    // Right：头在第3列，翅在第2列，身第1列，尾第0列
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
    // Down：头(3,2)，翅第2行，身(1,2)，尾第0行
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
    // Left：头在第0列，翅在第1列，身第2列，尾第3列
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
];

/// 朝向下标归一化（与 Go 的 `int(o) % 4` 一致；负数取欧几里得余数）。
#[inline]
fn norm_orient(o: Orientation) -> usize {
    o.rem_euclid(4) as usize
}

/// 朝向 `o` 的 10 个格子偏移（第 0 个是机头），供布阵校验与随机布阵使用。
pub fn outline(o: Orientation) -> [[i32; 2]; 10] {
    OUTLINES[norm_orient(o)]
}

/// 以 `(row, col)` 为包围盒左上角、朝向 `o` 的 10 个格子。
pub fn cells(row: i32, col: i32, o: Orientation) -> Result<[Cell; 10], GameError> {
    let off = outline(o);
    let mut out = [0u8; 10];
    for (i, p) in off.iter().enumerate() {
        let r = row + p[0];
        let c = col + p[1];
        if !(0..=9).contains(&r) || !(0..=9).contains(&c) {
            return Err(GameError::OutOfBounds);
        }
        out[i] = new_cell(r, c);
    }
    Ok(out)
}

/// 机头所在格（等价于 `cells(...)[0]`）。
pub fn head_cell(row: i32, col: i32, o: Orientation) -> Result<Cell, GameError> {
    let off = outline(o);
    let r = row + off[0][0];
    let c = col + off[0][1];
    if !(0..=9).contains(&r) || !(0..=9).contains(&c) {
        return Err(GameError::OutOfBounds);
    }
    Ok(new_cell(r, c))
}
