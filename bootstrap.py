#!/usr/bin/env python3
"""
bootstrap.py - Unified local build/test/check script for oh-my-harness.

Cross-platform, Python 3, stdlib only.

What makes this repository different from a plain cargo workspace, and why a
script earns its place here:

  1. The release binary is **committed**. `bin/<triple>/omh[.exe]` is what a
     freshly cloned plugin runs, so a `cargo build --release` that is not
     followed by copying the result there leaves every host still running the
     previous binary - with no error, just stale behaviour. `b` does both.
  2. The **manifests are generated** from `crates/harness-cli/src/manifest.rs`
     into ten files, and a test fails when they drift. `m` regenerates them.
  3. The test suite is **two languages**: cargo tests plus bash suites under
     `skills/`, which nothing in cargo will run for you.
  4. `claude plugin validate --strict` and `agy plugin validate` are part of
     being correct, and they live outside cargo entirely.

Commands:
    b(uild)       cargo build --release, then ship it into bin/<triple>/
    t(est)        cargo test + the bash suites under skills/
    c(heck)       fmt --check + clippy -D warnings + plugin validate
    m(anifests)   regenerate the generated manifests and show what moved
    i(nstall)     register this runtime in coding agents (`omh install`)
    s(tatus)      where it is registered, plus `omh doctor`
    cl(ean)       cargo clean
    h(elp)        Print help

Flags:
    -d, --debug       debug profile for build/test
    -n, --nocapture   show test output
    --no-ship         build only; leave the committed binary alone
    --rust-only       skip the bash suites (t)

Examples:
    python bootstrap.py b
    python bootstrap.py t -n
    python bootstrap.py c
    python bootstrap.py m
    python bootstrap.py i --client codex
"""

from __future__ import annotations

import argparse
import os
import platform
import shutil
import subprocess
import sys
import time
from pathlib import Path


ROOT_DIR = Path(__file__).parent.resolve()
IS_WINDOWS = platform.system() == "Windows"
IS_MACOS = platform.system() == "Darwin"

BIN_NAME = "omh.exe" if IS_WINDOWS else "omh"

# The bash suites, run in order. Listed rather than globbed: a new suite should
# be a deliberate addition here, and a stray `*.sh` under skills/ is a library,
# not a test.
BASH_SUITES = [
    Path("skills/project-session-manager/tests/test-psm-prompt-injection.sh"),
    Path("skills/project-session-manager/tests/test-jira-provider.sh"),
]

# All ten manifests generated from `crates/harness-cli/src/manifest.rs`.
GENERATED_MANIFESTS = (
    Path(".claude-plugin/plugin.json"),
    Path(".claude-plugin/marketplace.json"),
    Path("mcp-servers.json"),
    Path("hooks/hooks.json"),
    Path(".cursor-plugin/plugin.json"),
    Path("hooks/hooks-cursor.json"),
    Path("plugin.json"),
    Path("mcp.json"),
    Path("hooks.json"),
    Path("mcp_config.json"),
)


class C:
    RST = "\033[0m"
    RED = "\033[91m"
    GRN = "\033[92m"
    YLW = "\033[93m"
    CYN = "\033[96m"
    WHT = "\033[97m"

    @classmethod
    def init(cls) -> None:
        if IS_WINDOWS:
            os.system("")


def fmt_time(ms: float) -> str:
    if ms < 1000:
        return f"{ms:.0f}ms"
    if ms < 60000:
        return f"{ms / 1000:.1f}s"
    mins = int(ms // 60000)
    secs = (ms % 60000) / 1000
    return f"{mins}m{secs:.0f}s"


def header(text: str) -> None:
    line = "=" * 60
    print(f"\n{C.CYN}{line}\n{text}\n{line}{C.RST}")


def step(text: str) -> None:
    print(f"  {C.WHT}{text}{C.RST}")


def ok(text: str) -> None:
    print(f"  {C.GRN}[OK] {text}{C.RST}")


def warn(text: str) -> None:
    print(f"  {C.YLW}[WARN] {text}{C.RST}")


def err(text: str) -> None:
    print(f"  {C.RED}[ERR] {text}{C.RST}")


def run(
    args: list[str],
    cwd: Path | None = None,
    capture: bool = False,
    env: dict[str, str] | None = None,
) -> tuple[int, str, float]:
    start = time.perf_counter()
    merged = {**os.environ, **env} if env else None
    result = subprocess.run(
        args, cwd=cwd or ROOT_DIR, capture_output=capture, text=True, env=merged
    )
    elapsed_ms = (time.perf_counter() - start) * 1000
    output = (result.stdout or "") + (result.stderr or "") if capture else ""
    return result.returncode, output, elapsed_ms


def which(cmd: str) -> Path | None:
    found = shutil.which(cmd)
    return Path(found) if found else None


def check_cargo() -> bool:
    if not which("cargo"):
        err("Rust/Cargo not found")
        step("Install Rust from https://rustup.rs/")
        return False
    return True


def host_triple() -> str:
    """The triple the launchers and `paths::host_triple` use to find the binary.

    Kept in sync with `crates/harness-core/src/paths.rs` by hand: this script
    must name the directory *before* anything is built, so it cannot ask the
    binary that would tell it.
    """
    machine = platform.machine().lower()
    arch = "aarch64" if machine in ("arm64", "aarch64") else "x86_64"
    if IS_WINDOWS:
        return f"{arch}-pc-windows-msvc"
    if IS_MACOS:
        return f"{arch}-apple-darwin"
    return f"{arch}-unknown-linux-gnu"


def shipped_binary() -> Path:
    return ROOT_DIR / "bin" / host_triple() / BIN_NAME


def built_binary(debug: bool) -> Path:
    profile = "debug" if debug else "release"
    return ROOT_DIR / "target" / profile / BIN_NAME


def bash() -> Path | None:
    """A bash that is *not* WSL.

    On Windows `bash` on PATH is often the WSL shim, which cannot see the repo's
    Windows paths the way these suites expect. Git's bash is looked for first
    and by full path, so the answer does not depend on PATH order.
    """
    if not IS_WINDOWS:
        return which("bash")

    # Git's own bash sits beside git, but how far beside depends on the install:
    # `<git>/bin/git.exe` and `<git>/mingw64/bin/git.exe` are both normal, and
    # portable installs put the whole tree anywhere at all. So the search walks
    # up from whatever `git` resolves to rather than guessing Program Files -
    # which on this machine would have found nothing.
    git = which("git")
    if git:
        for base in git.parents:
            for relative in (("bin", "bash.exe"), ("usr", "bin", "bash.exe")):
                candidate = base.joinpath(*relative)
                if candidate.is_file():
                    return candidate
            if base.name.lower() == "git":
                break

    # Last resort: PATH. On Windows this is often the WSL shim, whose view of
    # the filesystem these suites are not written for, so it is checked for and
    # rejected rather than used and blamed later.
    found = which("bash")
    if found and "system32" in str(found).lower():
        return None
    return found


def _rename_aside(target: Path) -> Path | None:
    """Rename an existing binary aside to `.old` (or `.old.N` if `.old` is locked)."""
    if not target.exists():
        return None
    # Sweep any unlocked `.old*` copies left by earlier runs.
    for old_file in target.parent.glob(f"{target.name}.*.old*"):
        try:
            old_file.unlink(missing_ok=True)
        except OSError:
            pass
    base_old = target.with_name(f"{target.name}.old")
    try:
        base_old.unlink(missing_ok=True)
    except OSError:
        pass

    candidates = [base_old] + [
        target.with_name(f"{target.name}.{idx}.old") for idx in range(1, 33)
    ] + [target.with_name(f"{target.name}.{os.getpid()}.old")]
    for cand in candidates:
        try:
            if cand.exists():
                cand.unlink()
        except OSError:
            continue
        try:
            target.rename(cand)
            return cand
        except OSError:
            continue
    return None


def _copy_replacing_locked(source: Path, target: Path) -> None:
    target.parent.mkdir(parents=True, exist_ok=True)
    # Always rename the existing binary aside first so a running MCP server,
    # hook, or statusLine process on Windows never blocks replacement.
    retired = _rename_aside(target)
    staged = target.with_name(f"{target.name}.{os.getpid()}.new")
    shutil.copy2(source, staged)
    try:
        staged.replace(target)
    except OSError:
        if retired and retired.exists() and not target.exists():
            try:
                retired.rename(target)
            except OSError:
                pass
        try:
            staged.unlink(missing_ok=True)
        except OSError:
            pass
        raise
    if retired and retired.exists():
        try:
            retired.unlink(missing_ok=True)
        except OSError:
            pass


def ship(debug: bool) -> bool:
    """Copy the built binary over the committed one and refresh local mirrors.

    This is the step that is easy to forget and silent when missed: the plugin
    keeps running the previous binary and nothing says so.
    """
    source = built_binary(debug)
    if not source.is_file():
        err(f"built binary missing: {source}")
        return False

    source_bytes = source.read_bytes()
    target = shipped_binary()
    if target.is_file() and target.read_bytes() == source_bytes:
        ok(f"shipped binary already current: {target.relative_to(ROOT_DIR)}")
    else:
        _copy_replacing_locked(source, target)
        ok(f"shipped: {target.relative_to(ROOT_DIR)} ({target.stat().st_size // 1024} KiB)")

    triple = host_triple()
    home = Path.home()
    cargo_home = Path(os.environ.get("CARGO_HOME") or (home / ".cargo"))
    claude_plugins = home / ".claude" / "plugins"
    claude_data = claude_plugins / "data" / "oh-my-harness-oh-my-harness"
    claude_mkt = claude_plugins / "marketplaces" / "oh-my-harness"
    claude_cache_root = claude_plugins / "cache" / "oh-my-harness" / "oh-my-harness"
    codex_cache_root = home / ".codex" / "plugins" / "cache" / "oh-my-harness" / "oh-my-harness"
    agy_plugin_dirs = [
        home / ".gemini" / root_name / "plugins" / "oh-my-harness"
        for root_name in ("config", "antigravity", "antigravity-cli", "antigravity-ide")
    ]

    mirrors: list[tuple[Path, bool]] = [
        (home / ".omh" / "bin" / triple / BIN_NAME, (home / ".omh").is_dir()),
        (claude_data / "bin" / triple / BIN_NAME, claude_data.is_dir()),
        (claude_mkt / "bin" / triple / BIN_NAME, claude_mkt.is_dir()),
        (cargo_home / "bin" / BIN_NAME, (cargo_home / "bin").is_dir()),
    ]
    for agy_dir in agy_plugin_dirs:
        if agy_dir.is_dir():
            mirrors.append((agy_dir / "bin" / triple / BIN_NAME, True))
    for cache_root in (claude_cache_root, codex_cache_root):
        if cache_root.is_dir():
            for ver_dir in sorted(cache_root.iterdir()):
                if ver_dir.is_dir():
                    mirrors.append((ver_dir / "bin" / triple / BIN_NAME, True))

    for mirror, enabled in mirrors:
        if not enabled:
            continue
        if mirror.is_file() and mirror.read_bytes() == source_bytes:
            continue
        _copy_replacing_locked(source, mirror)
        ok(f"synced mirror: {mirror}")

    # Also keep all ten generated plugin, hook, and MCP manifests in sync across
    # marketplace and active cache clones.
    for rel_manifest in GENERATED_MANIFESTS:
        src_manifest = ROOT_DIR / rel_manifest
        if not src_manifest.is_file():
            continue
        manifest_bytes = src_manifest.read_bytes()
        targets: list[Path] = []
        if claude_mkt.is_dir():
            targets.append(claude_mkt / rel_manifest)
        for agy_dir in agy_plugin_dirs:
            if agy_dir.is_dir():
                targets.append(agy_dir / rel_manifest)
        for cache_root in (claude_cache_root, codex_cache_root):
            if cache_root.is_dir():
                for ver_dir in sorted(cache_root.iterdir()):
                    if ver_dir.is_dir():
                        targets.append(ver_dir / rel_manifest)
        for ht in targets:
            if not ht.is_file() or ht.read_bytes() != manifest_bytes:
                ht.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(src_manifest, ht)
                ok(f"synced manifest: {ht}")

    return True


def run_build(args: argparse.Namespace) -> int:
    header("BUILD")
    # If `target/{release,debug}/omh.exe` is currently held open on Windows,
    # rename it aside before invoking `cargo build` so the linker never fails.
    out_bin = built_binary(args.debug)
    if IS_WINDOWS and out_bin.is_file():
        try:
            with out_bin.open("ab"):
                pass
        except OSError:
            _rename_aside(out_bin)

    cmd = ["cargo", "build"]
    if args.debug:
        step("Mode: debug")
    else:
        cmd.append("--release")
        step("Mode: release")

    code, _, elapsed = run(cmd)
    if code != 0:
        err("build failed")
        print()
        return code
    ok(f"cargo build ({fmt_time(elapsed)})")

    if args.no_ship:
        warn("--no-ship: the committed binary still holds the previous build")
    elif args.debug:
        # Shipping a debug build would commit a binary several times the size
        # and slower on every hook. Refused rather than done quietly.
        warn("debug build is not shipped; use `b` without -d to refresh bin/")
    elif not ship(args.debug):
        print()
        return 1

    print()
    return 0


def run_test(args: argparse.Namespace) -> int:
    header("TEST")
    passed = True

    cmd = ["cargo", "test"]
    if args.package:
        cmd.extend(["-p", args.package])
    else:
        cmd.append("--workspace")
    if not args.debug:
        cmd.append("--release")
    if args.filter:
        cmd.append(args.filter)
    extra_test_args: list[str] = list(args.rest)
    if args.nocapture and "--nocapture" not in extra_test_args:
        extra_test_args.append("--nocapture")
    if extra_test_args:
        cmd.extend(["--", *extra_test_args])

    code, _, elapsed = run(cmd)
    if code == 0:
        ok(f"cargo test ({fmt_time(elapsed)})")
    else:
        err("cargo test failed")
        passed = False

    targeted = bool(args.package or args.filter or args.rest)
    if args.rust_only or targeted:
        step("targeted/rust-only: bash suites skipped")
    else:
        shell = bash()
        if shell is None:
            warn("no non-WSL bash found; bash suites skipped")
        else:
            step(f"bash: {shell}")
            for suite in BASH_SUITES:
                full = ROOT_DIR / suite
                if not full.is_file():
                    err(f"missing suite: {suite}")
                    passed = False
                    continue
                code, _, elapsed = run([str(shell), str(full)])
                if code == 0:
                    ok(f"{suite.name} ({fmt_time(elapsed)})")
                else:
                    err(f"{suite.name} failed")
                    passed = False

    print()
    return 0 if passed else 1


def run_check(args: argparse.Namespace) -> int:
    header("CHECK")
    passed = True

    code, _, _ = run(["cargo", "fmt", "--all", "--check"])
    if code == 0:
        ok("cargo fmt --check")
    else:
        err("formatting differs - run `cargo fmt --all`")
        passed = False

    code, _, elapsed = run(
        ["cargo", "clippy", "--workspace", "--all-targets", "--release", "--", "-D", "warnings"]
    )
    if code == 0:
        ok(f"clippy ({fmt_time(elapsed)})")
    else:
        err("clippy failed")
        passed = False

    code, _, elapsed = run(
        [
            "cargo",
            "doc",
            "--workspace",
            "--no-deps",
            "--document-private-items",
            "--quiet",
        ],
        env={"RUSTDOCFLAGS": "-D warnings"},
    )
    if code == 0:
        ok(f"cargo doc ({fmt_time(elapsed)})")
    else:
        err("cargo doc failed")
        passed = False

    # The manifests are generated; a drifted committed copy is a real defect,
    # not a formatting nit, so it belongs in `check` rather than only in `test`.
    code, _, _ = run(["cargo", "test", "--release", "-p", "harness-cli", "manifest"])
    if code == 0:
        ok("manifests match their definition")
    else:
        err("manifests are stale - run `python bootstrap.py m`")
        passed = False

    # End-to-end subprocess hook contract verifier across all three dialects
    # (antigravity, claude, cursor), including strict protojson field whitelists,
    # malformed-stdin fail-open, and emergency kill-switch verification.
    code, out, elapsed = run(
        ["cargo", "run", "--release", "--quiet", "-p", "harness-cli", "--", "hook", "test"],
        capture=True,
    )
    if code == 0:
        ok(f"omh hook test ({fmt_time(elapsed)})")
    else:
        err("omh hook test failed")
        for line in out.strip().splitlines()[-10:]:
            print(f"      {line}")
        passed = False

    if which("claude"):
        code, out, _ = run(["claude", "plugin", "validate", ".", "--strict"], capture=True)
        if code == 0:
            ok("claude plugin validate --strict")
        else:
            err("claude plugin validation failed")
            for line in out.strip().splitlines()[-10:]:
                print(f"      {line}")
            passed = False
    else:
        warn("`claude` not on PATH; claude plugin validation skipped")

    if which("agy"):
        code, out, _ = run(["agy", "plugin", "validate", "."], capture=True)
        if code == 0:
            ok("agy plugin validate")
        else:
            err("agy plugin validation failed")
            for line in out.strip().splitlines()[-10:]:
                print(f"      {line}")
            passed = False
    else:
        warn("`agy` not on PATH; agy plugin validation skipped")

    print()
    if passed:
        ok("All checks passed")
    else:
        err("Some checks failed")
    print()
    return 0 if passed else 1


def run_manifests(args: argparse.Namespace) -> int:
    header("MANIFESTS")
    step("Source: crates/harness-cli/src/manifest.rs")

    code, _, elapsed = run(
        ["cargo", "test", "--release", "-p", "harness-cli", "manifest"],
        env={"UPDATE_MANIFESTS": "1"},
    )
    if code != 0:
        err("generation failed")
        print()
        return code
    ok(f"regenerated ({fmt_time(elapsed)})")

    if which("git"):
        code, out, _ = run(["git", "status", "--short", "--"], capture=True)
        changed = [
            line
            for line in out.splitlines()
            if line.strip().endswith((".json",)) and line.strip()
        ]
        if changed:
            step("Changed:")
            for line in changed:
                print(f"      {line.strip()}")
        else:
            ok("no manifest changed")
    print()
    return 0


def omh(args: list[str]) -> int:
    """Run the current omh binary, preferring the fresher of target/release and bin/<triple>/."""
    built = built_binary(debug=False)
    shipped = shipped_binary()
    candidates = [p for p in (built, shipped) if p.is_file()]
    if candidates:
        exe = max(candidates, key=lambda p: p.stat().st_mtime_ns)
    else:
        if "--json" in args:
            print(f"  {C.YLW}[WARN] release binary missing - building first{C.RST}", file=sys.stderr)
        else:
            warn("release binary missing - building first")
        code, _, _ = run(["cargo", "build", "--release"])
        if code != 0 or not built.is_file():
            if "--json" in args:
                print(f"  {C.RED}[ERR] build failed{C.RST}", file=sys.stderr)
            else:
                err("build failed")
            return 1
        exe = built
    code, _, _ = run([str(exe), *args])
    return code


def run_install(args: argparse.Namespace) -> int:
    header("INSTALL")
    step("Registering this runtime in coding agents")
    code = omh(["install", *args.rest])
    print()
    return code


def run_status(args: argparse.Namespace) -> int:
    if "--json" in args.rest:
        return omh(["status", *args.rest])
    header("STATUS")
    code = omh(["status", *args.rest])
    header("DOCTOR")
    doctor = omh(["doctor"])
    print()
    return code or doctor


def run_clean(args: argparse.Namespace) -> int:
    header("CLEAN")
    code, _, elapsed = run(["cargo", "clean"])
    if code == 0:
        ok(f"cargo clean ({fmt_time(elapsed)})")
        step("The committed binary under bin/ is left alone: it is tracked content")
    else:
        err("cargo clean failed")
    print()
    return code


HELP_TEXT = """
OH-MY-HARNESS BUILD SYSTEM

One binary (`omh`) serves every hook, the status line and the MCP server. The
release build is committed under bin/<triple>/ because that is what a cloned
plugin runs, so `b` copies it there - a build alone leaves hosts on the old one.

COMMANDS
  b       cargo build --release, then ship it into bin/<triple>/
            --no-ship   build only, leave the committed binary alone
  t       cargo test --workspace + the bash suites under skills/
            --rust-only skip the bash suites
  c       fmt --check + clippy -D warnings + manifest sync + plugin validate
  m       regenerate the generated manifests (ten files, one definition)
  i       `omh install` - register in coding agents; extra args pass through
  s       `omh status` + `omh doctor`
  cl      cargo clean
  h       help

OPTIONS
  -d, --debug         debug profile for build/test (never shipped)
  -n, --nocapture     show test output

EXAMPLES
  python bootstrap.py b
  python bootstrap.py t -n
  python bootstrap.py t --rust-only
  python bootstrap.py c
  python bootstrap.py m
  python bootstrap.py i --client codex
  python bootstrap.py i --scope project --client claude
  python bootstrap.py s
"""

COMMAND_ALIASES = {
    "b": "b",
    "build": "b",
    "t": "t",
    "test": "t",
    "c": "c",
    "check": "c",
    "m": "m",
    "manifest": "m",
    "manifests": "m",
    "i": "i",
    "install": "i",
    "s": "s",
    "status": "s",
    "cl": "cl",
    "clean": "cl",
    "h": "h",
    "help": "h",
}
COMMANDS = list(COMMAND_ALIASES.keys())

# Commands that forward their unparsed tail to the binary rather than to argparse.
PASSTHROUGH = {"i", "install", "s", "status"}


def main() -> int:
    if hasattr(sys.stdout, "reconfigure"):
        sys.stdout.reconfigure(line_buffering=True)

    C.init()

    parser = argparse.ArgumentParser(
        description="oh-my-harness build system",
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    parser.add_argument("command", nargs="?", choices=COMMANDS, default="h", help=", ".join(["b/build", "t/test", "c/check", "m/manifests", "i/install", "s/status", "cl/clean", "h/help"]))
    parser.add_argument("filter", nargs="?", default=None, help="Optional test name filter for `t`/`test`")
    parser.add_argument("-p", "--package", default=None, help="Target a specific crate for `t`/`test`")
    parser.add_argument("-d", "--debug", action="store_true", help="Debug profile")
    parser.add_argument("-n", "--nocapture", action="store_true", help="Show test output")
    parser.add_argument("--no-ship", action="store_true", help="Do not refresh bin/ after build")
    parser.add_argument("--rust-only", action="store_true", help="Skip the bash suites (t)")

    # `i` and `s` take the binary's own flags (--client, --scope, --json), which
    # this parser must not try to understand. Also support `-- <args>` passthrough.
    argv = sys.argv[1:]
    rest: list[str] = []
    if "--" in argv:
        sep = argv.index("--")
        rest = argv[sep + 1 :]
        argv = argv[:sep]
    elif argv and argv[0] in PASSTHROUGH:
        rest = argv[1:]
        argv = argv[:1]

    args = parser.parse_args(argv)
    args.command = COMMAND_ALIASES.get(args.command, "h")
    args.rest = rest

    if args.command == "h":
        print(HELP_TEXT)
        return 0

    if not check_cargo():
        return 1

    dispatch = {
        "b": run_build,
        "t": run_test,
        "c": run_check,
        "m": run_manifests,
        "i": run_install,
        "s": run_status,
        "cl": run_clean,
    }
    handler = dispatch.get(args.command)
    if handler:
        return handler(args)

    print(HELP_TEXT)
    return 0


if __name__ == "__main__":
    sys.exit(main())
