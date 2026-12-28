#!/usr/bin/env python3
"""Helpers for deterministic Cargo cache reuse in CI."""

from __future__ import annotations

import argparse
import os
import subprocess
import sys
from pathlib import Path

# 2020-01-01T00:00:00Z; keep all stamped mtimes strictly in the past (2020-2025).
EPOCH_BASE_SEC = 1_577_836_800
EPOCH_SPAN_SEC = 157_680_000  # 5 years

# Extensions to prune from target/debug/build before caching (bulky executables & PDBs).
PRUNE_EXTENSIONS = {".exe", ".pdb", ".dwp", ".dsym"}
KEEP_EXTENSIONS = {
    ".a",
    ".d",
    ".dll",
    ".dylib",
    ".h",
    ".inc",
    ".json",
    ".lib",
    ".o",
    ".obj",
    ".rlib",
    ".rmeta",
    ".rs",
    ".so",
    ".toml",
    ".txt",
    ".wasm",
}


def stamp_mtimes() -> None:
    """Stamp tracked source files with deterministic content-derived mtimes.

    `actions/checkout` assigns the current wall-clock time to every file, which
    invalidates Cargo fingerprints for untouched workspace crates restored from
    cache. Deriving `(sec, nsec)` from each file's Git blob OID ensures
    identical content gets the exact same timestamp on every runner (aligned to
    100ns for Windows NTFS) while any edit changes the timestamp and forces
    recompilation.
    """
    output = subprocess.check_output(
        ["git", "ls-files", "-s", "-z"],
        stderr=subprocess.PIPE,
    )
    stamped = 0
    for entry in output.split(b"\0"):
        if not entry:
            continue
        meta, sep, raw_path = entry.partition(b"\t")
        if not sep:
            continue
        parts = meta.split()
        if len(parts) < 2:
            continue
        mode = parts[0]
        # Skip gitlinks (submodules) and symlinks.
        if mode in (b"160000", b"120000"):
            continue
        oid_hex = parts[1].decode("ascii")
        oid_hi = int(oid_hex[:8], 16)
        oid_lo = int(oid_hex[8:16], 16)
        sec = EPOCH_BASE_SEC + (oid_hi % EPOCH_SPAN_SEC)
        # 100ns granularity so Linux ext4 and Windows NTFS preserve the exact value.
        nsec = (oid_lo % 10_000_000) * 100
        ts_ns = sec * 1_000_000_000 + nsec
        path = os.fsdecode(raw_path)
        try:
            os.utime(path, ns=(ts_ns, ts_ns))
            stamped += 1
        except OSError:
            continue
    print(f"Stamped deterministic mtimes on {stamped} tracked files")


def prune_target(root: Path, max_bin_bytes: int) -> None:
    """Drop bulky test/app executables and PDBs before uploading the Cargo cache.

    Keeps `.rlib`, `.rmeta`, proc-macros, and build-script outputs for both
    dependencies and workspace crates so subsequent runs skip recompiling
    untouched crates.
    """
    if not root.is_dir():
        print(f"Target build dir {root} does not exist; skipping prune")
        return
    removed_files = 0
    removed_bytes = 0
    for dirpath, _, filenames in os.walk(root):
        for name in filenames:
            path = Path(dirpath) / name
            suffix = path.suffix.lower()
            try:
                size = path.stat().st_size
            except OSError:
                continue
            should_prune = suffix in PRUNE_EXTENSIONS
            if not should_prune and suffix not in KEEP_EXTENSIONS and size >= max_bin_bytes:
                # Extensionless Linux test/app binaries inside `out/` (e.g. `pumpkin_core-<hash>`).
                if Path(dirpath).name == "out" and not name.startswith("build_script_"):
                    should_prune = True
            if should_prune:
                try:
                    path.unlink()
                    removed_files += 1
                    removed_bytes += size
                except OSError:
                    continue
    mb = removed_bytes / (1024 * 1024)
    print(f"Pruned {removed_files} bulky artifacts ({mb:.1f} MiB) from {root}")


def main() -> int:
    parser = argparse.ArgumentParser()
    sub = parser.add_subparsers(dest="cmd", required=True)
    sub.add_parser("stamp-mtimes")
    prune = sub.add_parser("prune-target")
    prune.add_argument("--root", default="target/debug/build")
    prune.add_argument("--max-bin-mb", type=int, default=4)
    args = parser.parse_args()
    if args.cmd == "stamp-mtimes":
        stamp_mtimes()
    elif args.cmd == "prune-target":
        prune_target(Path(args.root), args.max_bin_mb * 1024 * 1024)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
