#!/usr/bin/env python3
"""发布流程共用的版本格式校验。"""

from __future__ import annotations

import re
from pathlib import Path

VERSION_RE = re.compile(
    r"(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)"
    r"(?P<prerelease>-(?:alpha|beta|rc)\.[1-9][0-9]*)?"
)


def is_valid_version(version: str) -> bool:
    return isinstance(version, str) and VERSION_RE.fullmatch(version) is not None


def is_prerelease_version(version: str) -> bool:
    match = VERSION_RE.fullmatch(version) if isinstance(version, str) else None
    return match is not None and match.group("prerelease") is not None


def tag_matches_version(tag: str, version: str) -> bool:
    return tag == f"v{version}"


def should_publish(event_name: str, ref: str, version: str) -> bool:
    if not is_valid_version(version):
        return False
    prerelease = is_prerelease_version(version)
    if event_name == "push":
        if ref == f"refs/tags/v{version}":
            return True
        return not prerelease and ref == "refs/heads/main"
    if event_name == "workflow_dispatch":
        return not prerelease and ref == "refs/heads/main"
    return False


def read_workspace_version(cargo_toml: Path) -> str:
    import tomllib

    try:
        with cargo_toml.open("rb") as handle:
            data = tomllib.load(handle)
    except OSError as error:
        raise ValueError(f"无法读取 {cargo_toml}：{error}") from error
    except tomllib.TOMLDecodeError as error:
        raise ValueError(f"无法解析 {cargo_toml}：{error}") from error
    try:
        version = data["workspace"]["package"]["version"]
    except (KeyError, TypeError) as error:
        raise ValueError(f"{cargo_toml} 缺少 workspace.package.version") from error
    if not isinstance(version, str) or not is_valid_version(version):
        raise ValueError(f"workspace.package.version {version!r} 不是受支持的版本号")
    return version
