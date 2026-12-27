# 纸上打飞机 · 联机版（Rust 重写）
#
#   make test       跑全部单测（规则引擎 / 房间 / 重连 / 观战 / 长轮询 / WebSocket）
#   make lint       clippy（-D warnings）
#   make fmt-check  格式检查
#   make ui-test    前端渲染冒烟（需要 node，无需 npm 依赖）
#   make check      fmt-check + lint + test + ui-test
#   make build      发布构建（target/release/planeduel）
#   make run        本地运行（数据目录 ./data）
#   make docker     本地构建容器镜像（需要 docker）
#   make clean      清理构建产物

APP        := planeduel
VERSION    := $(shell sed -n 's/^version[[:space:]]*=[[:space:]]*"\(.*\)"/\1/p' Cargo.toml | head -n 1)
WEB        := src/app/web/app.js

.PHONY: help build test fmt fmt-check lint ui-test check run docker clean

help: ## 显示可用命令
	@awk 'BEGIN{FS=":.*## "} /^[a-zA-Z_-]+:.*## /{printf "  \033[36m%-10s\033[0m %s\n", $$1, $$2}' $(MAKEFILE_LIST)

build: ## 发布构建
	cargo build --release --locked
	@echo ">> $(APP) v$(VERSION) -> target/release/$(APP)"

test: ## 跑全部单测
	cargo test --all-targets --locked

fmt: ## 代码格式化
	cargo fmt --all

fmt-check: ## 格式检查
	cargo fmt --all -- --check

lint: ## 静态检查
	cargo clippy --all-targets --locked -- -D warnings

ui-test: ## 前端渲染冒烟测试（需要 node）
	node tools/ui_smoke.js $(WEB)
	node tools/placing_domtest.js $(WEB)
	node tools/ink_domtest.js $(WEB)
	node tools/offline_domtest.js $(WEB)
	node tools/chat_domtest.js $(WEB)
	node tools/nick_domtest.js $(WEB)

check: fmt-check lint test ui-test ## 全套检查（不含构建）

run: ## 本地运行（本机管理入口 http://127.0.0.1:8081）
	cargo run -- -data ./data

docker: ## 本地构建容器镜像
	docker build -t $(APP)-rs:$(VERSION) .

clean: ## 清理构建产物与本地数据
	cargo clean
	rm -rf data
