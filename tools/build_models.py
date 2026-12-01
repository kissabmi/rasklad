#!/usr/bin/env python3
"""Reproducible dictionary & n-gram model builder for rasklad.

Downloads pinned upstream frequency lists (verified by SHA-256) and compiles
embedded FST maps and character 2/3-gram tables into crates/rasklad-core/data/.
"""
from __future__ import annotations

import hashlib
import subprocess
import sys
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
RAW_DIR = ROOT / "data" / "raw"
FW_COMMIT = "525f9b560de45753a5ea01069454e72e9aa541c6"

SOURCES = {
    "ru_full.txt": (
        f"https://raw.githubusercontent.com/hermitdave/FrequencyWords/{FW_COMMIT}/content/2018/ru/ru_full.txt",
        "32dfd94138aea2667ec455dcc8512029e39bd4b8ea70b09410d569b69d511a30",
    ),
    "en_full.txt": (
        f"https://raw.githubusercontent.com/hermitdave/FrequencyWords/{FW_COMMIT}/content/2018/en/en_full.txt",
        "7fea67ab954e2c01df6c608c9826e594cf36f8823b3243554f88245fb75dc506",
    ),
}


def sha256(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def ensure_sources() -> None:
    RAW_DIR.mkdir(parents=True, exist_ok=True)
    for name, (url, expected_sha) in SOURCES.items():
        dest = RAW_DIR / name
        if dest.exists() and sha256(dest) == expected_sha:
            print(f"[ok] {name} (cached, sha256 verified)")
            continue
        print(f"[fetch] {url}")
        urllib.request.urlretrieve(url, dest)
        got = sha256(dest)
        if got != expected_sha:
            dest.unlink(missing_ok=True)
            raise SystemExit(
                f"SHA-256 mismatch for {name}: expected {expected_sha}, got {got}"
            )
        print(f"[ok] {name} (downloaded, sha256 verified)")


def main() -> int:
    ensure_sources()
    cmd = ["cargo", "run", "--release", "-p", "model-compiler", "--", str(ROOT)]
    print("[run]", " ".join(cmd))
    subprocess.run(cmd, cwd=ROOT, check=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
