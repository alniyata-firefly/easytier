"""Run project-owned test commands without silently skipping missing tools."""
import argparse
import json
import shlex
import subprocess
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SCOPES = {
    "checks": [
        "python3 -m unittest discover -s scripts/validation -p test_*.py",
        "python3 ci/test_artifacts.py",
        "python3 -m unittest discover -s ci/android -p test_*.py",
        "python3 -m unittest discover -s ci/gui -p test_*.py",
        "cargo test --locked --manifest-path ci/android/lease-tests/Cargo.toml",
    ],
    "rust": [
        "python3 ci/check_runtime.py",
        "cargo test --locked -p easytier-core --features lzo,zstd --lib packet::compressor::",
        "cargo test --locked -p easytier-core --lib peers::conn::fec::",
    ],
    "ui": [
        "pnpm --dir easytier-web/frontend-lib codegen:proto",
        "pnpm --dir easytier-web/frontend-lib test",
        *[f"pnpm --dir easytier-web/frontend {task}" for task in
          ("typecheck", "test", "build", "test:browser:transport", "test:browser:resources",
           "test:browser:acl", "test:browser:connections", "test:browser:logs")],
        *[f"pnpm --dir easytier-gui {task}" for task in
          ("typecheck", "test:react", "test:native", "build")],
    ],
    "sdk": ["go -C easytier-go test -count=1 ./...", "pnpm --dir easytier-js check"],
    "controller": [
        "cargo build --locked -p easytier -p easytier-web",
        "pnpm --dir easytier-web/frontend test:e2e:native",
        "pnpm --dir easytier-web/frontend test:e2e:transport",
    ],
    "linux-vm": [
        "cargo test --locked -p easytier -p easytier-core -p easytier-proto -p easytier-web -- --test-threads=1",
    ],
}


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("scopes", nargs="+", choices=SCOPES)
    parser.add_argument("--out", type=Path)
    parser.add_argument("--list", action="store_true")
    parser.add_argument("--isolated", action="store_true", help="confirm disposable guest environment")
    args = parser.parse_args()
    commands = [c for scope in args.scopes for c in SCOPES[scope]]
    if args.list:
        print("\n".join(commands))
        return
    if not args.out:
        parser.error("supply a new --out directory")
    if not args.isolated and {"linux-vm", "controller"}.intersection(args.scopes):
        parser.error("run privileged or native integration suites in a disposable VM with --isolated")
    args.out.mkdir(parents=True, exist_ok=False)
    results = []
    sha = subprocess.check_output(["git","rev-parse","HEAD"], cwd=ROOT, text=True).strip()
    for i, cmd in enumerate(commands):
        print(cmd, flush=True)
        log = args.out / f"{i:02d}.log"
        start = time.monotonic()
        with log.open("w") as stream:
            try:
                rc = subprocess.run(shlex.split(cmd), cwd=ROOT, stdout=stream,
                                    stderr=subprocess.STDOUT).returncode
            except OSError as e:
                print(e, file=stream)
                rc = 127
        if cmd.startswith("cargo test") and "0 passed; 0 failed" in log.read_text(errors="replace") and " --lib " in cmd:
            rc = 1
        results.append(dict(command=cmd, exit=rc, log=log.name, seconds=round(time.monotonic()-start,2)))
        (args.out/"status.json").write_text(json.dumps(dict(commit=sha, planned=len(commands),
                                             results=results), indent=2))
        if rc:
            raise SystemExit(f"Failed: {log}")


if __name__ == "__main__":
    main()
