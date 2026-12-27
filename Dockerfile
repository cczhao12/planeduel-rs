# 纸上打飞机 · 联机版（Rust 重写）—— 容器镜像
# 阶段：Rust(Alpine/musl) 静态构建 → 极小运行镜像（非 root 运行）。
# 说明：CI 不发布镜像，这里仅供本地 `docker build` / compose 使用。

FROM rust:1.85-alpine AS build
RUN apk add --no-cache musl-dev
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --locked

FROM alpine:3.22
RUN apk add --no-cache su-exec ca-certificates tzdata && \
    addgroup -S -g 1000 planeduel 2>/dev/null || true && \
    adduser -S -u 1000 -G planeduel planeduel 2>/dev/null || true
WORKDIR /app
COPY --from=build /src/target/release/planeduel /app/planeduel
COPY LICENSE /app/
COPY deploy/entrypoint.sh /entrypoint.sh
RUN chmod 0755 /entrypoint.sh

VOLUME ["/data"]
# 28082 = 对外游戏端口；18088 = 管理入口（容器内监听 0.0.0.0，由宿主端口映射到 127.0.0.1）
EXPOSE 28082 18088

ENTRYPOINT ["/entrypoint.sh"]
