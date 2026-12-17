#!/usr/bin/env python3
"""校验仓库编码约束：禁用 UI Emoji、行尾统一 LF、禁止前端源码单行高密度堆积。"""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path, PurePosixPath
import re
import subprocess


# UI 与前端代码目录（严禁出现 Emoji，严禁单行压缩堆积）
UI_SOURCE_PREFIXES = (
    "easytier-web/frontend/src/",
    "easytier-gui/src/",
    "easytier-web/frontend-lib/src/",
)
UI_EXTENSIONS = {".ts", ".tsx", ".css", ".vue"}

# 需要强制 UTF-8 + LF 行尾的核心源码目录
LF_SOURCE_PREFIXES = (
    "easytier/src/",
    "easytier-core/src/",
    "easytier-web/src/",
    "easytier-web/frontend/src/",
    "easytier-gui/src/",
    "easytier-gui/src-tauri/src/",
    "ci/",
)
LF_EXTENSIONS = {".rs", ".ts", ".tsx", ".css", ".vue", ".py", ".kt"}

# 覆盖彩色 Emoji 与变体选择符范围（保留常见纯排版符号如 ✓/×/•/—）
EMOJI_PATTERN = re.compile(
    "["
    "\U0001F300-\U0001FAFF"
    "\U0000FE0F"
    "\U000023E9-\U000023FA"
    "\U00002705\U0000274C\U0000274E\U00002728\U00002757\U00002753\U00002764"
    "]"
)

# 超过此阈值且非 SVG 路径/数据 URI/字体分片声明的源码行视为单行堆积
MAX_UI_LINE_LENGTH = 400
EXEMPT_LONG_LINE = re.compile(
    r"(?:data:image/|https?://|\bd=[\"']|viewBox=|base64,|stroke-dasharray|unicode-range:)"
)
SKIP_UI_SUFFIXES = (".d.ts",)


def list_tracked_files(root: Path) -> list[str]:
    result = subprocess.run(
        ["git", "ls-files", "-z"],
        cwd=root,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        check=True,
    )
    return [os.fsdecode(item) for item in result.stdout.split(b"\0") if item]


def check_repo(root: Path) -> dict:
    root = Path(root).resolve()
    findings: list[dict[str, object]] = []
    checked = 0

    for relative in list_tracked_files(root):
        suffix = PurePosixPath(relative).suffix.lower()
        check_ui = (
            relative.startswith(UI_SOURCE_PREFIXES)
            and suffix in UI_EXTENSIONS
            and not relative.endswith(SKIP_UI_SUFFIXES)
        )
        check_lf = relative.startswith(LF_SOURCE_PREFIXES) and suffix in LF_EXTENSIONS
        if not (check_ui or check_lf):
            continue

        file_path = root / relative
        if not file_path.is_file() or file_path.is_symlink():
            continue

        checked += 1
        raw = file_path.read_bytes()
        if check_lf and b"\r\n" in raw:
            findings.append({"path": relative, "rule": "crlf-line-ending"})

        try:
            text = raw.decode("utf-8")
        except UnicodeDecodeError:
            findings.append({"path": relative, "rule": "non-utf8-source"})
            continue

        if check_ui:
            for line_no, line in enumerate(text.splitlines(), start=1):
                if EMOJI_PATTERN.search(line):
                    findings.append({"path": relative, "line": line_no, "rule": "forbidden-ui-emoji"})
                if len(line) > MAX_UI_LINE_LENGTH and not EXEMPT_LONG_LINE.search(line):
                    stripped = line.lstrip()
                    if not stripped.startswith(("//", "/*", "*")):
                        findings.append(
                            {
                                "path": relative,
                                "line": line_no,
                                "length": len(line),
                                "rule": "minified-or-overlong-ui-line",
                            }
                        )

    return {
        "status": "FAIL" if findings else "PASS",
        "files_checked": checked,
        "findings": findings,
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source", type=Path, default=Path(__file__).resolve().parents[1])
    args = parser.parse_args()
    report = check_repo(args.source)
    print(json.dumps(report, indent=2, ensure_ascii=False))
    return int(report["status"] != "PASS")


if __name__ == "__main__":
    raise SystemExit(main())
