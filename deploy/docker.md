# 容器部署（Docker / Podman）

本仓库**不自带发布镜像**（CI 只跑测试与构建，不推镜像、不发 Release）。需要容器时本地自建：

```bash
docker build -t planeduel-rs:1.0.0 .
```

架构由构建机决定（`linux/amd64` 或 `linux/arm64` 都能直接构建，纯 Rust 无 C 依赖）。

## 一、直接运行

```bash
docker run -d --name planeduel \
  -p 28082:28082 \
  -p 127.0.0.1:18088:18088 \
  -e PD_PUBLIC_PORT_ENABLED=1 \
  -v planeduel-data:/data \
  --restart unless-stopped \
  planeduel-rs:1.0.0
```

打开 `http://<宿主机IP>:28082/` 即可开局；管理入口是 `http://127.0.0.1:18088/`。

> **警告**：18088 映射到 `127.0.0.1:18088`。管理权限按入口判定——本机回环就是管理员。
> 直接暴露 `18088:18088` 等于把管理面板交给整个局域网。

## 二、docker compose

```bash
cd deploy
docker compose up -d --build
```

可用 `.env` 变量：

| 变量 | 默认 | 说明 |
| --- | --- | --- |
| `PLANEDUEL_PORT` | `28082` | 对外端口 |
| `PLANEDUEL_BIND` | `0.0.0.0` | 绑定地址（只想局域网用可改 `192.168.x.x`） |
| `PUID` / `PGID` | `1000` | 容器用户，需对数据目录有读写权限 |
| `TZ` | `Asia/Shanghai` | 时区 |

## 三、环境变量（容器部署常用）

| 变量 | 示例 | 说明 |
| --- | --- | --- |
| `PD_PUBLIC_PORT` | `28082` | 对外端口号 |
| `PD_PUBLIC_PORT_ENABLED` | `1` | 打开独立端口（配置文件默认是关的） |
| `PD_NICK_TTL_DAYS` | `30` | 游客昵称兜底保留天数 |
| `PD_DATA` | `/data` | 数据目录 |
| `ADMIN_LISTEN`（entrypoint） | `0.0.0.0:18088` | 容器内管理监听地址（容器内需要 0.0.0.0，由端口映射限制为回环） |

环境变量优先级高于 `config.json`，**每次启动都生效**；如果想让面板里改的端口持久生效，就不要再覆盖同名变量。

## 四、数据与备份

容器只持久化一个目录 `/data`，里面只有 `config.json`（不含对局数据，聊天与对局都在内存里）：

```bash
docker run --rm -v planeduel-data:/data -v "$PWD":/backup alpine \
  tar -czf /backup/planeduel-data.tgz -C /data .
```

## 五、和飞牛网关模式的区别

| 能力 | 飞牛 fnOS（网关 + 自启动） | 容器 |
| --- | --- | --- |
| 统一网关免登录 | ✅（网关入口固定「管理员」） | ❌（没有网关，走独立端口） |
| 独立端口 | 由面板开关控制，默认关 | 默认开启（`PD_PUBLIC_PORT_ENABLED=1`） |
| 管理入口 | `127.0.0.1:8081` | 同样存在，需要自己映射并限制回环 |
| 数据目录 | fnOS 应用数据目录 | `/data` |
