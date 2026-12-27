#!/usr/bin/env python3
"""把 fnOS 应用暂存目录打包成 .fpk —— 与官方 fnpack `build` 产物同构的本地替代实现。

用法:
    python tools/pack_fpk.py <暂存目录> -o <输出.fpk>

暂存目录布局（与 fnpack 的要求一致）:
    manifest  ICON.PNG  ICON_256.PNG
    cmd/*  config/*  wizard/*
    app/<应用内容...>      → 打成 app.tgz（条目是 app/ 下的相对路径：planeduel/...、ui/...，并附带顶层的 config/）

产物结构（tar.gz，与 fnpack 1.2.3 的实测输出一致）:
    app.tgz
    cmd/...  config/...  ICON.PNG  ICON_256.PNG  manifest  wizard/...

说明:
  * GitHub Actions（.github/workflows/build-fpk.yml）上使用官方 fnpack 打包；
  * 这个脚本只用于没有 Linux 执行环境的本地构建（例如 Windows 上交叉编译后打同构的 fpk）；
  * 归档使用 POSIX ustar、gzip mtime=0 / OS=unknown，条目属主统一 root:root，可复现。
"""

from __future__ import annotations

import argparse
import gzip
import io
import os
import sys
import tarfile
import time

# 外层归档里控制文件的排列顺序（与 fnpack 产物一致；其余未列出的顶层条目按名字排在后面）
OUTER_ORDER = ["cmd", "config", "ICON.PNG", "ICON_256.PNG", "manifest", "wizard"]


def _norm(info: tarfile.TarInfo, mode: int, mtime: int) -> tarfile.TarInfo:
    info.mode = mode
    info.uid = 0
    info.gid = 0
    info.uname = "root"
    info.gname = "root"
    info.mtime = mtime
    return info


def _file_mode(full: str, arcname: str) -> int:
    """文件的权限位：POSIX 上看实际可执行位（缺 +x 时也会按约定兜底）；Windows 上按路径约定。"""
    parts = arcname.replace("\\", "/").split("/")
    looks_exec = parts[0] == "cmd" or parts[-1].startswith("planeduel-server")
    if os.name != "nt":
        return 0o755 if (os.access(full, os.X_OK) or looks_exec) else 0o644
    return 0o755 if looks_exec else 0o644


def _add_path(tf: tarfile.TarFile, full: str, arcname: str, mtime: int) -> None:
    """递归写入一个文件或目录（目录在前、目录内条目按名字排序）。"""
    if os.path.isdir(full):
        ti = _norm(tarfile.TarInfo(arcname), 0o755, mtime)
        ti.type = tarfile.DIRTYPE
        tf.addfile(ti)
        for name in sorted(os.listdir(full)):
            _add_path(tf, os.path.join(full, name), arcname + "/" + name, mtime)
        return
    with open(full, "rb") as f:
        data = f.read()
    ti = _norm(tarfile.TarInfo(arcname), _file_mode(full, arcname), mtime)
    ti.size = len(data)
    tf.addfile(ti, io.BytesIO(data))


def _tar_bytes(fill, mtime: int) -> bytes:
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w", format=tarfile.USTAR_FORMAT) as tf:
        fill(tf)
    return buf.getvalue()


def _gzip_like_go(data: bytes) -> bytes:
    """gzip 压缩，并把头部改成 mtime=0 / XFL=0 / OS=255（与 fnpack 的 Go gzip 输出一致）。"""
    out = bytearray(gzip.compress(data, compresslevel=9, mtime=0))
    out[4:8] = b"\x00\x00\x00\x00"
    out[8] = 0
    out[9] = 0xFF
    return bytes(out)


def build_fpk(stage_dir: str, out_path: str, mtime: int | None = None) -> None:
    """把 stage_dir 打成 out_path（.fpk）。mtime 缺省取 SOURCE_DATE_EPOCH 或当前时间。"""
    stage_dir = os.path.abspath(stage_dir)
    app_dir = os.path.join(stage_dir, "app")
    if not os.path.isfile(os.path.join(stage_dir, "manifest")):
        raise SystemExit(f"暂存目录缺少 manifest: {stage_dir}")
    if not os.path.isdir(app_dir):
        raise SystemExit(f"暂存目录缺少 app/ 子目录: {stage_dir}")
    if mtime is None:
        mtime = int(os.environ.get("SOURCE_DATE_EPOCH", "") or time.time())

    # 1) app.tgz：app/ 目录下的全部内容（含顶层目录本身），外加顶层的 config/（权限与资源声明）；
    #    与 fnpack 1.2.3 的实测产物一致：app.tgz 里既有 planeduel/、ui/，也有 config/privilege、config/resource。
    def fill_app(tf: tarfile.TarFile) -> None:
        for name in sorted(os.listdir(app_dir)):
            _add_path(tf, os.path.join(app_dir, name), name, mtime)
        cfg = os.path.join(stage_dir, "config")
        if os.path.isdir(cfg):
            _add_path(tf, cfg, "config", mtime)

    app_tgz = _gzip_like_go(_tar_bytes(fill_app, mtime))

    # 2) 外层：app.tgz 打头，随后是控制文件
    top = sorted(n for n in os.listdir(stage_dir) if n != "app")
    ordered = [n for n in OUTER_ORDER if n in top] + [n for n in top if n not in OUTER_ORDER]

    def fill_outer(tf: tarfile.TarFile) -> None:
        ti = _norm(tarfile.TarInfo("app.tgz"), 0o644, mtime)
        ti.size = len(app_tgz)
        tf.addfile(ti, io.BytesIO(app_tgz))
        for name in ordered:
            _add_path(tf, os.path.join(stage_dir, name), name, mtime)

    blob = _gzip_like_go(_tar_bytes(fill_outer, mtime))

    os.makedirs(os.path.dirname(os.path.abspath(out_path)) or ".", exist_ok=True)
    with open(out_path, "wb") as f:
        f.write(blob)


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description="把 fnOS 应用暂存目录打包成 .fpk（fnpack build 的同构替代）")
    ap.add_argument("stage_dir", help="暂存目录（含 manifest、cmd/、config/、app/ 等）")
    ap.add_argument("-o", "--output", required=True, help="输出 .fpk 路径")
    args = ap.parse_args(argv)
    build_fpk(args.stage_dir, args.output)
    print(f">> 已生成 {args.output}（{os.path.getsize(args.output)} 字节）")
    return 0


if __name__ == "__main__":
    sys.exit(main())
