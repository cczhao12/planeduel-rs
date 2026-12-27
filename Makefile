# 纸上打飞机 · 联机版（Rust 重写）
#
#   make check       fmt-check + lint + test + ui-test
#   make test        跑全部单测（规则引擎 / 房间 / 重连 / 观战 / 长轮询 / WebSocket）
#   make lint        clippy（-D warnings）
#   make ui-test     前端渲染冒烟（需要 node，无需 npm 依赖）
#   make release     本机发布构建（target/release/planeduel）
#   make build       交叉编译 linux x86_64 + aarch64（musl 静态）到打包目录
#   make pack        打包 fnOS 安装包（x86 与 arm 各一个，自动下载 fnpack）
#   make all         test + pack
#   make run         本地运行（数据目录 ./data）
#   make docker      本地构建容器镜像（需要 docker）
#   make clean       清理构建产物
#
# 交叉编译需要 rustup 目标：x86_64-unknown-linux-musl、aarch64-unknown-linux-musl
# （rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl）。
# fnOS 的 manifest 里 platform 只能填单值（x86 / arm / all），所以双架构出两个包。

APP        := planeduel
PKGDIR     := dist/pkg/$(APP)
MANIFEST   := $(PKGDIR)/manifest
PKG_VERSION := $(shell sed -n 's/^version[[:space:]]*=[[:space:]]*//p' $(MANIFEST) | tr -d ' ')
VERSION    := $(shell sed -n 's/^version[[:space:]]*=[[:space:]]*"\(.*\)"/\1/p' Cargo.toml | head -n 1)
BINDIR     := $(PKGDIR)/app/$(APP)
WEB        := src/app/web/app.js

TARGET_X86 ?= x86_64-unknown-linux-musl
TARGET_ARM ?= aarch64-unknown-linux-musl

# 两个 musl 目标都用 rustc 自带的 rust-lld 链接（自包含 crt / libc，无需交叉 gcc）：
#   * 在 Linux 上交叉编 aarch64 时系统 cc（x86_64 ld.bfd）不认 aarch64 选项，必须显式指定；
#   * 在 Windows 上本机没有 cc，同样靠 rust-lld 才能产出 linux 二进制。
LINKER_X86 ?= rust-lld
LINKER_ARM ?= rust-lld

FNPACK_VER ?= 1.2.3
FNPACK     ?= $(CURDIR)/fnpack
FNPACK_URL ?= https://static2.fnnas.com/fnpack/fnpack-$(FNPACK_VER)-linux-amd64

# cargo target:二进制后缀:fnOS platform
ARCHS      := $(TARGET_X86):x86_64:x86 $(TARGET_ARM):aarch64:arm

.PHONY: help release build build-amd64 build-arm64 test fmt fmt-check lint ui-test check run pack fnpack docker clean all

help: ## 显示可用命令
	@awk 'BEGIN{FS=":.*## "} /^[a-zA-Z_-]+:.*## /{printf "  \033[36m%-12s\033[0m %s\n", $$1, $$2}' $(MAKEFILE_LIST)

release: ## 本机发布构建
	cargo build --release --locked
	@echo ">> $(APP) v$(VERSION) -> target/release/$(APP)"

build-amd64: ## 交叉编译 linux/amd64（musl 静态）
	@mkdir -p $(BINDIR)
	CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=$(LINKER_X86) \
		cargo build --release --locked --target $(TARGET_X86)
	@cp target/$(TARGET_X86)/release/$(APP) $(BINDIR)/$(APP)-server-x86_64
	@chmod +x $(BINDIR)/$(APP)-server-x86_64
	@ls -lh $(BINDIR)/$(APP)-server-x86_64

build-arm64: ## 交叉编译 linux/arm64（musl 静态）
	@mkdir -p $(BINDIR)
	CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=$(LINKER_ARM) \
		cargo build --release --locked --target $(TARGET_ARM)
	@cp target/$(TARGET_ARM)/release/$(APP) $(BINDIR)/$(APP)-server-aarch64
	@chmod +x $(BINDIR)/$(APP)-server-aarch64
	@ls -lh $(BINDIR)/$(APP)-server-aarch64

build: build-amd64 build-arm64 ## 交叉编译 x86_64 + aarch64 到打包目录
	@ls -lh $(BINDIR)/$(APP)-server-*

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

fnpack: ## 下载 fnpack 打包工具
	@if [ -x "$(FNPACK)" ]; then \
		echo ">> fnpack 已就绪: $(FNPACK)"; \
	else \
		echo ">> 下载 fnpack $(FNPACK_VER)"; \
		curl -fSL --retry 3 -o "$(FNPACK)" "$(FNPACK_URL)"; \
		chmod +x "$(FNPACK)"; \
	fi

pack: build fnpack ## 打包成两个 fnOS 安装包（x86 / arm 各一个）
	@set -e; \
	mkdir -p dist/build; \
	for pair in $(ARCHS); do \
		_target=$${pair%%:*}; _rest=$${pair#*:}; _suffix=$${_rest%%:*}; _plat=$${_rest##*:}; \
		_stage=dist/build/$(APP)-$$_plat; \
		echo ">> 打包 $$_plat（$${_target}，二进制 $(APP)-server-$$_suffix）"; \
		rm -rf "$$_stage"; \
		cp -R $(PKGDIR) "$$_stage"; \
		rm -f "$$_stage"/*.fpk "$$_stage"/app/$(APP)/$(APP)-server-*; \
		cp $(BINDIR)/$(APP)-server-$$_suffix "$$_stage"/app/$(APP)/; \
		sed -i "s/^platform[[:space:]]*=.*/platform              = $$_plat/" "$$_stage"/manifest; \
		chmod +x "$$_stage"/cmd/* "$$_stage"/app/$(APP)/$(APP)-server-$$_suffix; \
		( cd "$$_stage" && "$(FNPACK)" build ); \
		_out=dist/$(APP)_$${_plat}_v$(PKG_VERSION).fpk; \
		mv "$$_stage"/*.fpk "$$_out"; \
		( cd dist && (sha256sum "$$(basename "$$_out")" > "$$(basename "$$_out").sha256" 2>/dev/null || \
			shasum -a 256 "$$(basename "$$_out")" > "$$(basename "$$_out").sha256" 2>/dev/null || true) ); \
	done
	@ls -lh dist/*.fpk dist/*.sha256
	@# 兜底：两个包缺一个就失败，别静默出一个
	@set -e; for _p in x86 arm; do _f="dist/$(APP)_$${_p}_v$(PKG_VERSION).fpk"; \
		if [ ! -f "$$_f" ]; then echo "ERROR: 缺少安装包 $$_f" >&2; exit 1; fi; \
	done; echo ">> 两个架构的安装包都齐了（v$(PKG_VERSION)）"
	@echo ">> x86 包给 AMD / Intel 机型，arm 包给 ARM64 机型"

all: test pack ## 测试 + 打包

docker: ## 本地构建容器镜像
	docker build -t $(APP)-rs:$(VERSION) .

clean: ## 清理构建产物与本地数据
	cargo clean
	rm -rf dist/build dist/*.fpk dist/*.sha256 dist/pkg/$(APP)/app/$(APP)/$(APP)-server-* $(FNPACK) data
