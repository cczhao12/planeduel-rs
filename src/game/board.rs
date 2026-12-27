//! 棋盘：布阵校验、落子、随机布阵（回溯）、布阵导出 / 重建。

use rand::seq::SliceRandom;
use rand::Rng;
use serde::{Deserialize, Serialize};

use super::shape::{self, Cell, CellExt};
use super::GameError;

/// 一局游戏的规则开关，对应纸上游戏里各地不同的「土规则」。
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Rules {
    /// 飞机数量，一般 3
    pub planes: i32,
    /// 飞机之间不许贴边相邻
    pub no_touch: bool,
    /// 打中继续打（连击）
    pub continue_on_hit: bool,
    /// 死机的残格继续答「中」
    pub deception_on_dead_plane: bool,
    /// 必须打中机头才算击落
    pub kill_by_head_only: bool,
}

impl Default for Rules {
    fn default() -> Self {
        Rules {
            planes: 3,
            no_touch: false,
            continue_on_hit: true,
            deception_on_dead_plane: true,
            kill_by_head_only: true,
        }
    }
}

impl Rules {
    pub fn validate(&self) -> Result<(), GameError> {
        if !(1..=5).contains(&self.planes) {
            return Err(GameError::InvalidPlanes);
        }
        Ok(())
    }
}

/// 默认规则（规则引擎视角：连击开、迷惑开、只打机头）。
pub fn default_rules() -> Rules {
    Rules::default()
}

/// 一架飞机的摆放：包围盒左上角 + 朝向，可原样复算。
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct Placement {
    pub row: i32,
    pub col: i32,
    pub orient: i32,
}

#[derive(Clone, Debug)]
pub struct Plane {
    pub cells: [Cell; 10],
    pub head: Cell,
    pub placement: Placement,
    pub(crate) hits: i32,
    pub(crate) dead: bool,
}

impl Plane {
    pub fn dead(&self) -> bool {
        self.dead
    }
    pub fn hits(&self) -> i32 {
        self.hits
    }
}

/// 一个玩家的棋盘（服务端权威，永不下发给对手）。
#[derive(Clone, Debug)]
pub struct Board {
    rules: Rules,
    occ: [bool; 100],
    plane_of: [i8; 100],
    is_head: [bool; 100],
    pub(crate) planes: Vec<Plane>,
}

impl Board {
    pub fn new(rules: Rules) -> Board {
        Board {
            rules,
            occ: [false; 100],
            plane_of: [-1; 100],
            is_head: [false; 100],
            planes: Vec::new(),
        }
    }

    pub fn rules(&self) -> Rules {
        self.rules
    }
    pub fn count(&self) -> usize {
        self.planes.len()
    }
    pub fn ready(&self) -> bool {
        self.planes.len() as i32 == self.rules.planes
    }
    pub fn occupied(&self, c: Cell) -> bool {
        c.valid() && self.occ[c as usize]
    }
    pub fn is_head_cell(&self, c: Cell) -> bool {
        c.valid() && self.is_head[c as usize]
    }
    /// 该格属于第几架飞机；空格或越界返回 -1。
    pub fn plane_at(&self, c: Cell) -> i32 {
        if !c.valid() {
            return -1;
        }
        self.plane_of[c as usize] as i32
    }
    pub fn plane(&self, i: usize) -> Option<&Plane> {
        self.planes.get(i)
    }
    pub fn planes(&self) -> &[Plane] {
        &self.planes
    }

    /// 格子的八邻域里是否已有飞机（NoTouch 规则用）。
    fn touching(&self, c: Cell) -> bool {
        let r = c.row();
        let col = c.col();
        for dr in -1..=1 {
            for dc in -1..=1 {
                if dr == 0 && dc == 0 {
                    continue;
                }
                let rr = r + dr;
                let cc = col + dc;
                if !(0..=9).contains(&rr) || !(0..=9).contains(&cc) {
                    continue;
                }
                if self.occ[shape::new_cell(rr, cc) as usize] {
                    return true;
                }
            }
        }
        false
    }

    fn touches_neighbor(&self, cells: &[Cell; 10]) -> bool {
        cells.iter().any(|&c| self.touching(c))
    }

    /// 只做校验，不改变棋盘。
    pub fn can_place(&self, row: i32, col: i32, o: i32) -> bool {
        if self.planes.len() as i32 >= self.rules.planes {
            return false;
        }
        let Ok(cells) = shape::cells(row, col, o) else {
            return false;
        };
        if cells.iter().any(|&c| self.occ[c as usize]) {
            return false;
        }
        if self.rules.no_touch && self.touches_neighbor(&cells) {
            return false;
        }
        true
    }

    /// 校验并落下一架飞机；校验失败时棋盘不变。
    pub fn place(&mut self, row: i32, col: i32, o: i32) -> Result<(), GameError> {
        if self.planes.len() as i32 >= self.rules.planes {
            return Err(GameError::TooMany);
        }
        let cells = shape::cells(row, col, o)?;
        if !self.can_place(row, col, o) {
            if self.rules.no_touch && self.touches_neighbor(&cells) {
                return Err(GameError::TooClose);
            }
            return Err(GameError::Overlap);
        }
        let idx = self.planes.len() as i8;
        let p = Plane {
            cells,
            head: cells[0],
            placement: Placement {
                row,
                col,
                orient: o,
            },
            hits: 0,
            dead: false,
        };
        for (i, &c) in cells.iter().enumerate() {
            self.occ[c as usize] = true;
            self.plane_of[c as usize] = idx;
            if i == 0 {
                self.is_head[c as usize] = true;
            }
        }
        self.planes.push(p);
        Ok(())
    }

    /// 撤回最后一架飞机（回溯随机布阵用）。
    fn undo_last(&mut self) {
        if let Some(last) = self.planes.pop() {
            for &c in last.cells.iter() {
                self.occ[c as usize] = false;
                self.plane_of[c as usize] = -1;
                self.is_head[c as usize] = false;
            }
        }
    }

    pub fn reset(&mut self) {
        *self = Board::new(self.rules);
    }

    /// 随机摆满所有飞机（服务端替玩家布阵用），失败会回溯重试。
    pub fn randomize<R: Rng + ?Sized>(&mut self, rng: &mut R) -> Result<(), GameError> {
        self.reset();
        self.fill_random(rng)
    }

    fn fill_random<R: Rng + ?Sized>(&mut self, rng: &mut R) -> Result<(), GameError> {
        if self.ready() {
            return Ok(());
        }
        let mut cands: Vec<(i32, i32, i32)> = Vec::new();
        for o in 0..4 {
            for r in 0..10 {
                for c in 0..10 {
                    if self.can_place(r, c, o) {
                        cands.push((r, c, o));
                    }
                }
            }
        }
        cands.shuffle(rng);
        for (r, c, o) in cands {
            if !self.can_place(r, c, o) {
                continue;
            }
            if self.place(r, c, o).is_err() {
                continue;
            }
            if self.fill_random(rng).is_ok() {
                return Ok(());
            }
            self.undo_last();
        }
        Err(GameError::NoRoom)
    }

    /// 导出布阵，可用于存库、回放与复算校验。
    pub fn placements(&self) -> Vec<Placement> {
        self.planes.iter().map(|p| p.placement).collect()
    }

    /// 按布阵清单重建棋盘（必须摆满）。
    pub fn build_from(rules: Rules, ps: &[Placement]) -> Result<Board, GameError> {
        let mut b = Board::new(rules);
        for p in ps {
            b.place(p.row, p.col, p.orient)?;
        }
        if !b.ready() {
            return Err(GameError::NotReady);
        }
        Ok(b)
    }

    /// 生成一份合法的随机布阵（服务端「随机布阵」按钮用）。
    pub fn random_placements<R: Rng + ?Sized>(
        rules: Rules,
        rng: &mut R,
    ) -> Result<Vec<Placement>, GameError> {
        let mut b = Board::new(rules);
        b.randomize(rng)?;
        Ok(b.placements())
    }

    /// 校验一份「可能还没摆完」的布阵：每一架都必须合法，但不要求摆满。
    /// 布阵阶段玩家每摆一架就同步一次，所以必须允许部分布阵。
    pub fn validate_placements(rules: Rules, ps: &[Placement]) -> Result<(), GameError> {
        if ps.len() as i32 > rules.planes {
            return Err(GameError::TooMany);
        }
        let mut b = Board::new(rules);
        for p in ps {
            b.place(p.row, p.col, p.orient)?;
        }
        Ok(())
    }
}
