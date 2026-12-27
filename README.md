# 纸上打飞机 · 联机版（Rust 重写）

小时候课间在纸上玩的那个游戏 —— 10×10 方格，每方三架 1513 形飞机，轮流喊坐标，打中机头才算击落。

本项目是 [cczhao12/planeduel](https://github.com/cczhao12/planeduel)（Go 版，0.11.x）的 **Rust 重写版**：
后端（规则引擎、房间/对局 Hub、WebSocket、长轮询、会话、独立端口、HTTP 服务）全部用 Rust 重写，
前端仍是随二进制内嵌的原生 HTML/CSS/JS（原样复用，零构建、零外部资源）。

![version](https://img.shields.io/badge/version-1.0.0-blue)
![rust](https://img.shields.io/badge/Rust-2021%20edition-orange)
![license](https://img.shields.io/badge/license-MIT-green)

> 相对 Go 版 0.11.x，本次重写把版本直接推进到 **1.0.0**（第一个大版本）。
> 仓库自带两个工作流，都**不发包**（不推镜像、不发布 Release）：
> `CI` 跑格式 / Clippy / 单测 / 前端冒烟 + 三平台构建；`Build fnOS FPK` 在 Ubuntu 上交叉编译并用 `fnpack` 打飞牛安装包，只上传工作流产物。

## 特性

- **规则**：10×10 棋盘，每方三架飞机（各 10 格），机头命中即击落，三架全灭判胜
- **可选规则**：交替出手 / 打中连击、死机残格「骗人」、每回合 3 或 5 分钟
- **对局**：邀请、房间码加入、满员自动旁观、结束后再来一局；开局掷骰子定先手
- **布阵**：点棋盘摆飞机（点哪格机头朝哪格）、拖动、旋转、随机布阵、清除；按下「开始」后锁定；布阵限时 120 秒
- **容错**：断线 2 分钟内重连接管座位，超时判负；回合超时会明确说明原因（`timeout` / `offline` / `leave` / `win`）
- **入口**：飞牛统一网关（前缀可配，免登录默认管理员）、独立端口（首次进入先起昵称，可随机）、本机回环管理口
- **长轮询降级**：不支持 WebSocket 的入口自动改走 `GET /api/poll` + `POST /api/wsmsg`，帧格式与 WS 完全一致
- **界面**：PC / 平板 / 手机自适应，纸质棋盘风格，无需图片资源
- **复盘**：对局结束（打赢 / 超时 / 掉线 / 对手退出）自动亮出对方三架飞机的排列
- **推演**：敌情图可以划线做标记，红黄蓝三色、可撤销可清除，刷新和重连都不丢（只存在浏览器本地）
- **聊天**：对局内文字聊天，双方与观战都能看；观战也能发言（标「观战」）；可一键屏蔽对手消息；
  单条最多 120 字、5 秒内最多 5 条
- **单人练习**：`/api/solo` 与陪练机器人对打，结束后同样亮牌

## 快速开始

```bash
# 直接运行（开发）
cargo run -- -data ./data
# 打开 http://127.0.0.1:8081/ （本机管理入口，默认管理员）

# 本机发布构建
make release            # 等价于 cargo build --release --locked
./target/release/planeduel -data ./data
```

### 飞牛 fnOS 安装包（FPK）

和 Go 版一样，**在 GitHub Actions 上编译 FPK**：`.github/workflows/build-fpk.yml`（`Build fnOS FPK`）
在 `ubuntu-latest` 上跑单测 → 交叉编译 `linux/amd64` + `linux/arm64`（musl 静态）→ 用官方 `fnpack` 打成两个 fpk：

| 产物 | 适用机型 |
| --- | --- |
| `planeduel_x86_v1.0.0.fpk` | x86_64：AMD / Intel 机型（绝大多数飞牛设备） |
| `planeduel_arm_v1.0.0.fpk` | ARM64：飞牛 ARM 机型 |

- 触发：推 `main`、打 `v*` tag，或在 Actions 页面手动运行（可填版本号覆盖 manifest 里的版本）。
- 产物：挂在本次运行页面的 **Artifacts** → `fnos-planeduel-v1.0.0.zip`（含两个 fpk 与同名 `.sha256`，保留 30 天）。
- **不发包**：工作流里没有 Release / 镜像 / registry 发布步骤，`permissions: contents: read`；要装就在飞牛「App Center → 手动安装」里选对应架构的 fpk。
- 装错架构会被应用中心拒绝，不影响已有数据；不确定架构就 SSH 上去 `uname -m`：`x86_64` 用 x86 包，`aarch64` 用 arm 包。

本地要出同样的包（Linux / macOS，或带 make 的环境）：

```bash
rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl
make pack            # = make build（交叉编译）+ 下载 fnpack + 打包 → dist/planeduel_{x86,arm}_v1.0.0.fpk
```

没有 Linux 执行环境时（例如 Windows 上交叉编译后），可以用同构的本地打包脚本 `tools/pack_fpk.py`
对 `dist/build/planeduel-x86` 这类暂存目录打包（产物结构与 fnpack 1.2.3 的 `build` 一致）：

```bash
python tools/pack_fpk.py dist/build/planeduel-x86 -o dist/planeduel_x86_v1.0.0.fpk
```

### 命令行参数

| 参数 | 默认 | 说明 |
| --- | --- | --- |
| `-data <目录>` | `./data`（或 `PD_DATA`） | 数据目录，存 `config.json` |
| `-gateway-prefix <前缀>` | `/app/planeduel`（或 `PD_GATEWAY_PREFIX`） | 网关路径前缀；置空则只服务根路径 |
| `-admin-listen <地址>` | `127.0.0.1:8081`（或 `PD_ADMIN_LISTEN`） | 本机管理入口；留空则关闭 |

参数支持 `-flag value`、`-flag=value`、`--flag value` 三种写法（兼容原 Go 版部署脚本）。

### 环境变量

优先级高于 `config.json`，每次启动生效（容器部署常用）：

| 变量 | 说明 |
| --- | --- |
| `PD_DATA` | 数据目录（默认 `./data`） |
| `PD_PUBLIC_PORT` | 对外端口号（默认 28082） |
| `PD_PUBLIC_PORT_ENABLED` | 是否开启对外端口（`1` / `true` / `yes` / `on`） |
| `PD_NICK_TTL_DAYS` | 游客昵称兜底 TTL（天，默认 30） |
| `PD_ADMIN_LISTEN` | 管理口监听地址（默认 `127.0.0.1:8081`） |
| `PD_GATEWAY_PREFIX` | 网关前缀（默认 `/app/planeduel`） |
| `TRIM_APPDEST` | 飞牛 fnOS 应用目录；存在时在 `<目录>/app.sock` 上监听网关入口（仅 Unix） |

### 配置

数据目录下的 `config.json`：

| 字段 | 默认 | 说明 |
| --- | --- | --- |
| `public_port_enabled` | `false` | 是否开启独立端口 |
| `public_port` | `28082` | 端口号 |
| `nick_ttl_days` | `30` | 游客昵称兜底保留天数 |

端口被其它程序占用时，会自动在 `28000–28099` 里往后找一个可用端口（最多试 20 个），
把新端口写回配置并在设置面板提示「端口 28082 已被占用，已自动改用 28083」。
如果整段都被占满，则自动关闭对外访问并说明原因，不会留下「显示已开启、实际没监听」的状态。
旧配置里残留的 `admin_token` 字段会在加载时被清掉（管理权限只看入口，不再有口令）。

### 容器

仓库自带 `Dockerfile` 与 `deploy/compose.yaml`（本地自建自用，CI 不发布镜像）：

```bash
docker build -t planeduel-rs:1.0.0 .
docker run -d --name planeduel \
  -p 28082:28082 -p 127.0.0.1:18088:18088 \
  -e PD_PUBLIC_PORT_ENABLED=1 \
  -v planeduel-data:/data --restart unless-stopped \
  planeduel-rs:1.0.0
```

更多参数见 [deploy/docker.md](deploy/docker.md)。

## 入口与权限

| 入口 | 身份 | 管理权限 | 说明 |
| --- | --- | --- | --- |
| 飞牛网关 `/app/planeduel/` | 固定「管理员」 | 有 | 免登录，随飞牛桌面图标打开 |
| 独立端口 `:28082` | 游客，**首次进入先起昵称** | 无 | 可点「随机昵称」，之后也能改名，昵称全局唯一 |
| 本机回环 `127.0.0.1:8081` | 本机 | 有 | 端口关闭或网关异常时的恢复入口 |

- 管理权限**只由入口决定**：网关通道与回环管理口默认为管理员，独立端口（对外）永远 403。
- Cookie 按通道隔离（`pd_sid_gw` / `pd_sid_port` / `pd_sid`），同一浏览器在网关与端口互不顶号；前端还会用 `X-Session` 实现「一个标签页一个身份」。
- 昵称规则：2–12 个字，可用中英文字母、数字、下划线和短横线；保留词（admin、管理员、官方…）不可用；离线超过 10 分钟自动释放；
  正在对局或观战中的昵称不会被回收；网关入口优先复用「编号最小且离线」的管理员会话（管理员、管理员2、管理员3…）。

## HTTP / WebSocket 接口

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| GET | `/api/healthz` | 健康检查 `{"ok":true,"time":...}` |
| GET / POST | `/api/session` | 取当前会话 / 起昵称、改名（空昵称 = 游客自动分配；网关 GET 自动建「管理员」） |
| GET / PUT | `/api/admin/settings` | 读 / 写应用设置并热开关独立端口（仅网关与管理口） |
| GET | `/api/players` | 在线 / 离线玩家列表 |
| POST | `/api/solo`、`/api/solo/fire` | 单人练习：新建 / 开火 |
| GET | `/ws` | WebSocket（需已登录身份；`X-Session`、`?sid=` 或按通道的 Cookie） |
| GET | `/api/poll` | 长轮询下行（hold 最多 25 秒；`fresh=1` 用于刷新后重新接管） |
| POST | `/api/wsmsg` | 长轮询上行（body 即 WS 帧 JSON，最多读 4KB） |
| GET | `/`、`/{path}` | 内嵌前端静态资源（`Cache-Control: no-cache, must-revalidate`） |

WS 消息（`{"t": ...}`）：`ping`、`invite`、`invite.reply`、`room.create`、`room.join`、`room.spectate`、`room.leave`、
`shot`、`placing.set`、`placing.ready`、`placing.rand`、`chat`；
下行：`welcome`、`players`、`invite` / `invite.sent` / `invite.declined` / `invite.expired`、`room`、`spectate`、`chat`、
`timeout`、`info`、`replaced`、`room.left`、`error`、`pong`。字段与 Go 版逐一对齐，前端零改动。

## 构建与测试

```bash
make test       # cargo test --all-targets --locked（124 个单测）
make lint       # cargo clippy --all-targets -- -D warnings
make fmt-check  # cargo fmt --all -- --check
make ui-test    # 前端渲染冒烟（Node，无需任何 npm 依赖）
make check      # 以上全部
make release    # 本机发布构建 cargo build --release --locked
make build      # 交叉编译 linux x86_64 + aarch64（musl 静态）到 dist/pkg/planeduel/app/planeduel/
make pack       # build + fnpack → dist/planeduel_{x86,arm}_v<版本>.fpk（+ .sha256）
make all        # test + pack
make run        # cargo run -- -data ./data
```

单元测试覆盖：

- **规则引擎**（`src/game/tests.rs`）：1513 形状逐格比对、旋转表、布阵校验、NoTouch、随机布阵、连击 / 迷惑 / 机身击落规则矩阵、
  全盘不变量、回放复算与篡改检出；
- **应用层**（`src/app/tests/`）：邀请 / 建房 / 加入、开局骰子随机性、布阵阶段与超时、聊天与限频、结束亮牌、
  观战、断线重连与宽限判负、回合超时、长轮询（含 `fresh=1`、残留唤醒、静默清扫）、会话与 Cookie 隔离、
  通道鉴权、端口占用顺延与回滚、环境变量覆盖、真实 socket 上的 WebSocket 握手 / 收发 / 抢号顶替。

## 目录结构

```
src/
  main.rs              服务端入口（管理口 / 独立端口 / 网关 unix socket / 定时任务）
  lib.rs               库入口：pub mod game; pub mod app;
  game/                纯规则引擎
    shape.rs           格子坐标、1513 形状四朝向、坐标解析
    board.rs           棋盘、布阵校验、随机布阵（回溯）、布阵导出 / 重建
    battle.rs          对局裁决：轮次、命中、连击、胜负、回放复算
    tests.rs           规则引擎单测
  app/                 服务层
    config.rs          config.json 加载 / 环境变量覆盖 / 原子落盘
    session.rs         会话与昵称占位、管理员复用、空闲回收
    solo.rs            单人练习（陪练机器人）
    ws.rs              极简 WebSocket 帧编解码 + SHA-1 / Accept-Key
    hub.rs             连接、邀请、房间、观战、聊天、长轮询队列、定时裁决
    server.rs          HTTP 路由、通道鉴权、网关自动会话、WS 升级、内嵌静态资源
    port.rs            独立端口管理器（热开关、占用顺延、失败回滚）
    web/               前端静态资源（原样复用 Go 版）
    tests/             应用层单测（含真实 HTTP / WS 客户端）
tools/                 前端 DOM 冒烟脚本（node 内置模块，零依赖）、pack_fpk.py（本地同构 fpk 打包）
deploy/                容器 compose / entrypoint / 说明
dist/pkg/planeduel/    fnOS 打包源（manifest、生命周期脚本 cmd/、config/、桌面入口 app/ui/、图标）
.github/workflows/     ci.yml（格式 + Clippy + 测试 + 前端冒烟 + 多平台构建）
                       build-fpk.yml（交叉编译 + fnpack 打 x86 / arm 两个 fpk，只上传工作流产物）
```

## 与 Go 版的对应关系

| Go 版（0.x） | 本仓库（1.0.0） |
| --- | --- |
| `internal/game/{shape,board,match}.go` | `src/game/{shape,board,battle}.rs` |
| `internal/app/{config,session,solo,ws,hub,server,port}.go` | `src/app/{config,session,solo,ws,hub,server,port}.rs` |
| `cmd/server/main.go` | `src/main.rs` |
| `internal/app/web/*` | `src/app/web/*`（逐字节相同） |
| `*_test.go` | `src/game/tests.rs`、`src/app/tests/*.rs` |
| 仅标准库 | `axum` + `tokio` + `serde_json` + `rand` + `base64` + `chrono`（无 TLS、无 WebSocket 框架） |
| `dist/pkg/`、`.github/workflows/build-fpk.yml` | 保留 fnOS 打包源与「Actions 上打 fpk」工作流（产物只作 Artifact 上传） |
| 发布 workflow（镜像 / Release） | 已移除；工作流只跑测试、构建与打 fpk 产物，不发布 |

错误文案、JSON 字段、WS 帧类型、HTTP 状态码与 Cookie 名均与 Go 版保持一致，前端与旧客户端无需改动即可对接。

## 许可

[MIT](LICENSE)
