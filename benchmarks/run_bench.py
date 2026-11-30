#!/usr/bin/env python3
"""Automated benchmark and telemetry harness for Victory (CGBJ fork).

Launches target/release/victory.exe with environment variables parsed from
Play-VIctory-4GB.cmd (forcing VICTORY_LOG=info and ensuring VICTORY_POKE is
active), runs for a configurable duration (default 150s), terminates cleanly,
parses the generated session log, appends a row to benchmarks/results.csv,
and prints a formatted summary table.
"""

from __future__ import annotations

import argparse
import csv
import ctypes
from dataclasses import dataclass, asdict
from datetime import datetime, timezone
import os
from pathlib import Path
import re
import statistics
import subprocess
import sys
import time
from typing import Dict, List, Optional, Tuple


REPO_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_CMD_PATH = REPO_ROOT / "Play-VIctory-4GB.cmd"
DEFAULT_EXE_PATH = REPO_ROOT / "target" / "release" / "victory.exe"
DEFAULT_LOGS_DIR = REPO_ROOT / "logs"
DEFAULT_CSV_PATH = REPO_ROOT / "benchmarks" / "results.csv"
DEFAULT_POKE = "b99f876b74d4a77f@71b6330:1"

TIMESTAMP_RE = re.compile(r"^(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z)\s+")
FIRST_FRAME_RE = re.compile(r"\bframe presented\b")
DEVICE_READY_RE = re.compile(r"\bhost D3D12 device ready\b")
WINDOW_PRESENT_RE = re.compile(r"\bpresenting to a window\b")
SHADER_CACHE_RE = re.compile(
    r"hits=(\d+)\s+misses=(\d+)\s+shaders from the cache and translated so far"
)
FPS_LINE_RE = re.compile(
    r"(\d+(?:\.\d+)?)\s+fps,\s+(\d+(?:\.\d+)?)\s+ms/frame\s+"
    r"\((\d+(?:\.\d+)?)\s+preparing:.*?;\s+(\d+(?:\.\d+)?)\s+on the\s+GPU;\s+"
    r"(\d+(?:\.\d+)?)\s+copying back\s+(\d+(?:\.\d+)?)\s+MB\),\s+"
    r"(\d+(?:\.\d+)?)\s+draws/frame,\s+dropped\s+(\d+(?:\.\d+)?)\s+without a host pipeline"
    r".*?and\s+(\d+(?:\.\d+)?)\s+indirect"
    r".*?textures picked by index:\s+(\d+)\s+uploaded so far\s+\((\d+)\s+MB\),\s+"
    r"(\d+)\s+waiting,\s+(\d+)\s+passed over unmapped",
    re.DOTALL,
)
VRAM_KIND_RE = re.compile(
    r"the card's memory by kind:\s+(\d+)\s+MB in use of a budget of\s+(\d+)\s+MB;\s+"
    r"textures the title fills\s+\d+\s+alive\s+(\d+)\s+MB.*?"
    r"textures the host renders to or writes\s+\d+\s+alive\s+(\d+)\s+MB;\s+"
    r"card copies of title buffers\s+(\d+)\s+MB\s+and their before twins\s+(\d+)\s+MB"
)
HOST_PRESSURE_RE = re.compile(r"host memory pressure:")
DROPPED_PIPELINE_WARN_RE = re.compile(
    r"shader does not translate; its pipelines' draws are dropped|"
    r"a dispatch without a host pipeline dropped"
)
INDEXED_REUPLOAD_RE = re.compile(
    r"a texture picked by index changed after its upload with nothing to tell of it: uploaded again.*?\bchanged=(\d+)"
)


@dataclass
class BenchMetrics:
    timestamp_utc: str
    git_commit: str
    label: str
    duration_s: float
    log_file: str
    startup_compile_s: Optional[float]
    shader_hits: Optional[int]
    shader_misses: Optional[int]
    fps_samples: int
    fps_mean: Optional[float]
    fps_median: Optional[float]
    frame_ms_mean: Optional[float]
    frame_ms_median: Optional[float]
    frame_ms_p95: Optional[float]
    prep_ms_median: Optional[float]
    gpu_ms_median: Optional[float]
    copyback_ms_median: Optional[float]
    draws_per_frame_median: Optional[float]
    vram_budget_mb: Optional[int]
    vram_used_last_mb: Optional[int]
    vram_used_peak_mb: Optional[int]
    vram_title_tex_peak_mb: Optional[int]
    vram_rt_peak_mb: Optional[int]
    vram_card_buf_peak_mb: Optional[int]
    host_pressure_events: int
    dropped_draws_per_frame_mean: Optional[float]
    dropped_draws_per_frame_max: Optional[float]
    dropped_pipeline_warns: int
    indexed_tex_reupload_count: int
    indexed_tex_total_uploaded: Optional[int]
    indexed_tex_total_mb: Optional[int]
    indexed_tex_waiting: Optional[int]


def expand_cmd_vars(value: str, env: Dict[str, str], cmd_dir: Path) -> str:
    """Expand %~dp0 and %VAR% placeholders using current env."""
    dp0 = str(cmd_dir) + os.sep
    expanded = value.replace("%~dp0", dp0)

    def repl(match: re.Match[str]) -> str:
        var = match.group(1)
        if var in env:
            return env[var]
        return os.environ.get(var, match.group(0))

    return re.sub(r"%([^%]+)%", repl, expanded)


def parse_cmd_config(cmd_path: Path) -> Tuple[Dict[str, str], str]:
    """Parse environment variables and --console argument from Play-VIctory-4GB.cmd."""
    if not cmd_path.is_file():
        raise FileNotFoundError(f"Launcher script not found: {cmd_path}")

    env = os.environ.copy()
    cmd_dir = cmd_path.resolve().parent
    console = "series-x"

    set_re = re.compile(r'^\s*set\s+"([^=]+)=(.*)"\s*$', re.IGNORECASE)
    if_not_def_re = re.compile(
        r'^\s*if\s+not\s+defined\s+(\S+)\s+set\s+"([^=]+)=(.*)"\s*$',
        re.IGNORECASE,
    )
    console_re = re.compile(r"--console\s+(\S+)", re.IGNORECASE)

    for raw_line in cmd_path.read_text(encoding="utf-8", errors="replace").splitlines():
        line = raw_line.strip()
        if not line or line.lower().startswith(("rem ", "::", "@echo", "setlocal")):
            continue
        m = set_re.match(line)
        if m:
            key, val = m.group(1).strip(), m.group(2)
            env[key] = expand_cmd_vars(val, env, cmd_dir)
            continue
        m = if_not_def_re.match(line)
        if m:
            key, val = m.group(2).strip(), m.group(3)
            if key not in env:
                env[key] = expand_cmd_vars(val, env, cmd_dir)
            continue
        cm = console_re.search(line)
        if cm and '"%runner%"' in line.lower():
            console = cm.group(1)

    return env, console


def git_commit_hash() -> str:
    """Return short HEAD commit hash plus '-dirty' if tracked files are modified."""
    try:
        head = subprocess.check_output(
            ["git", "rev-parse", "--short", "HEAD"],
            cwd=REPO_ROOT,
            text=True,
            stderr=subprocess.DEVNULL,
        ).strip()
        status = subprocess.check_output(
            ["git", "status", "--porcelain", "--untracked-files=no"],
            cwd=REPO_ROOT,
            text=True,
            stderr=subprocess.DEVNULL,
        ).strip()
        return f"{head}-dirty" if status else head
    except Exception:
        return "unknown"


def parse_iso_utc(ts: str) -> datetime:
    if ts.endswith("Z"):
        ts = ts[:-1] + "+00:00"
    return datetime.fromisoformat(ts)


def percentile(values: List[float], p: float) -> float:
    ordered = sorted(values)
    if len(ordered) == 1:
        return ordered[0]
    idx = (len(ordered) - 1) * p
    lo = int(idx)
    hi = min(lo + 1, len(ordered) - 1)
    frac = idx - lo
    return ordered[lo] * (1.0 - frac) + ordered[hi] * frac


def parse_session_log(
    log_path: Path,
    duration_s: float,
    label: str,
    commit: str,
) -> BenchMetrics:
    """Extract benchmark metrics from a Victory session log."""
    first_ts: Optional[datetime] = None
    first_frame_ts: Optional[datetime] = None
    window_ts: Optional[datetime] = None
    device_ts: Optional[datetime] = None

    shader_hits: Optional[int] = None
    shader_misses: Optional[int] = None

    fps_vals: List[float] = []
    frame_ms_vals: List[float] = []
    prep_ms_vals: List[float] = []
    gpu_ms_vals: List[float] = []
    copyback_ms_vals: List[float] = []
    draws_vals: List[float] = []
    dropped_vals: List[float] = []

    indexed_tex_total_uploaded: Optional[int] = None
    indexed_tex_total_mb: Optional[int] = None
    indexed_tex_waiting: Optional[int] = None

    vram_budget_mb: Optional[int] = None
    vram_used_last_mb: Optional[int] = None
    vram_used_peak_mb: Optional[int] = None
    vram_title_tex_peak_mb: Optional[int] = None
    vram_rt_peak_mb: Optional[int] = None
    vram_card_buf_peak_mb: Optional[int] = None

    host_pressure_events = 0
    dropped_pipeline_warns = 0
    reupload_warn_count = 0
    reupload_changed_max = 0

    with log_path.open("r", encoding="utf-8", errors="replace") as f:
        for line in f:
            ts_m = TIMESTAMP_RE.match(line)
            ts: Optional[datetime] = None
            if ts_m:
                try:
                    ts = parse_iso_utc(ts_m.group(1))
                    if first_ts is None:
                        first_ts = ts
                except ValueError:
                    ts = None

            if first_frame_ts is None and FIRST_FRAME_RE.search(line) and ts is not None:
                first_frame_ts = ts
            if window_ts is None and WINDOW_PRESENT_RE.search(line) and ts is not None:
                window_ts = ts
            if device_ts is None and DEVICE_READY_RE.search(line) and ts is not None:
                device_ts = ts

            sm = SHADER_CACHE_RE.search(line)
            if sm:
                shader_hits = int(sm.group(1))
                shader_misses = int(sm.group(2))

            fm = FPS_LINE_RE.search(line)
            if fm:
                fps_vals.append(float(fm.group(1)))
                frame_ms_vals.append(float(fm.group(2)))
                prep_ms_vals.append(float(fm.group(3)))
                gpu_ms_vals.append(float(fm.group(4)))
                copyback_ms_vals.append(float(fm.group(5)))
                draws_vals.append(float(fm.group(7)))
                dropped_vals.append(float(fm.group(8)))
                indexed_tex_total_uploaded = int(fm.group(10))
                indexed_tex_total_mb = int(fm.group(11))
                indexed_tex_waiting = int(fm.group(12))

            vm = VRAM_KIND_RE.search(line)
            if vm:
                used = int(vm.group(1))
                budget = int(vm.group(2))
                title_tex = int(vm.group(3))
                rt_tex = int(vm.group(4))
                card_buf = int(vm.group(5))
                vram_budget_mb = budget
                vram_used_last_mb = used
                vram_used_peak_mb = used if vram_used_peak_mb is None else max(vram_used_peak_mb, used)
                vram_title_tex_peak_mb = (
                    title_tex if vram_title_tex_peak_mb is None else max(vram_title_tex_peak_mb, title_tex)
                )
                vram_rt_peak_mb = rt_tex if vram_rt_peak_mb is None else max(vram_rt_peak_mb, rt_tex)
                vram_card_buf_peak_mb = (
                    card_buf if vram_card_buf_peak_mb is None else max(vram_card_buf_peak_mb, card_buf)
                )

            if HOST_PRESSURE_RE.search(line):
                host_pressure_events += 1
            if DROPPED_PIPELINE_WARN_RE.search(line):
                dropped_pipeline_warns += 1

            rm = INDEXED_REUPLOAD_RE.search(line)
            if rm:
                reupload_warn_count += 1
                reupload_changed_max = max(reupload_changed_max, int(rm.group(1)))

    startup_compile_s: Optional[float] = None
    ready_ts = first_frame_ts or window_ts or device_ts
    if first_ts is not None and ready_ts is not None:
        startup_compile_s = round(max(0.0, (ready_ts - first_ts).total_seconds()), 3)

    def opt_mean(vals: List[float], ndigits: int = 2) -> Optional[float]:
        return round(statistics.mean(vals), ndigits) if vals else None

    def opt_median(vals: List[float], ndigits: int = 2) -> Optional[float]:
        return round(statistics.median(vals), ndigits) if vals else None

    return BenchMetrics(
        timestamp_utc=datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        git_commit=commit,
        label=label,
        duration_s=round(duration_s, 1),
        log_file=str(log_path),
        startup_compile_s=startup_compile_s,
        shader_hits=shader_hits,
        shader_misses=shader_misses,
        fps_samples=len(fps_vals),
        fps_mean=opt_mean(fps_vals),
        fps_median=opt_median(fps_vals),
        frame_ms_mean=opt_mean(frame_ms_vals),
        frame_ms_median=opt_median(frame_ms_vals),
        frame_ms_p95=round(percentile(frame_ms_vals, 0.95), 2) if frame_ms_vals else None,
        prep_ms_median=opt_median(prep_ms_vals),
        gpu_ms_median=opt_median(gpu_ms_vals),
        copyback_ms_median=opt_median(copyback_ms_vals),
        draws_per_frame_median=opt_median(draws_vals, 1),
        vram_budget_mb=vram_budget_mb,
        vram_used_last_mb=vram_used_last_mb,
        vram_used_peak_mb=vram_used_peak_mb,
        vram_title_tex_peak_mb=vram_title_tex_peak_mb,
        vram_rt_peak_mb=vram_rt_peak_mb,
        vram_card_buf_peak_mb=vram_card_buf_peak_mb,
        host_pressure_events=host_pressure_events,
        dropped_draws_per_frame_mean=opt_mean(dropped_vals),
        dropped_draws_per_frame_max=round(max(dropped_vals), 2) if dropped_vals else None,
        dropped_pipeline_warns=dropped_pipeline_warns,
        indexed_tex_reupload_count=max(reupload_warn_count, reupload_changed_max),
        indexed_tex_total_uploaded=indexed_tex_total_uploaded,
        indexed_tex_total_mb=indexed_tex_total_mb,
        indexed_tex_waiting=indexed_tex_waiting,
    )


def terminate_process_cleanly(proc: subprocess.Popen[bytes], grace_s: float = 6.0) -> None:
    """Close victory.exe windows gracefully via WM_CLOSE, then taskkill /T if needed."""
    if proc.poll() is not None:
        return

    if sys.platform == "win32":
        try:
            user32 = ctypes.windll.user32
            wm_close = 0x0010
            target_pid = proc.pid
            enum_proc_t = ctypes.WINFUNCTYPE(ctypes.c_bool, ctypes.c_void_p, ctypes.c_void_p)

            def on_window(hwnd: int, _lparam: int) -> bool:
                pid = ctypes.c_ulong()
                user32.GetWindowThreadProcessId(hwnd, ctypes.byref(pid))
                if pid.value == target_pid:
                    user32.PostMessageW(hwnd, wm_close, 0, 0)
                return True

            user32.EnumWindows(enum_proc_t(on_window), 0)
        except Exception:
            pass

    deadline = time.monotonic() + grace_s
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            return
        time.sleep(0.25)

    if sys.platform == "win32":
        subprocess.run(
            ["taskkill", "/PID", str(proc.pid), "/T"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            check=False,
        )
        time.sleep(1.5)
        if proc.poll() is None:
            subprocess.run(
                ["taskkill", "/PID", str(proc.pid), "/T", "/F"],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                check=False,
            )
    else:
        proc.terminate()
        try:
            proc.wait(timeout=3.0)
        except subprocess.TimeoutExpired:
            proc.kill()

    try:
        proc.wait(timeout=5.0)
    except subprocess.TimeoutExpired:
        pass


def run_victory_session(
    cmd_path: Path,
    exe_path: Path,
    logs_dir: Path,
    duration_s: float,
    console_override: Optional[str],
) -> Tuple[Path, float]:
    """Launch target/release/victory.exe, wait duration_s, terminate, and return log path."""
    if not exe_path.is_file():
        raise FileNotFoundError(
            f"Runner executable not found: {exe_path}\n"
            "Build it first with: cargo build --release --locked -p victory"
        )

    env, cmd_console = parse_cmd_config(cmd_path)
    console = console_override or cmd_console

    game_dir = env.get("VICTORY_GAME_DIR", "")
    game_exe = Path(game_dir) / "game_scarlett_master.exe"
    if not game_dir or not game_exe.is_file():
        raise FileNotFoundError(
            f"Title executable not found at VICTORY_GAME_DIR: {game_exe}"
        )

    env["VICTORY_LOG"] = "info"
    env.setdefault("VICTORY_POKE", DEFAULT_POKE)
    if not env.get("VICTORY_POKE"):
        env["VICTORY_POKE"] = DEFAULT_POKE
    env["VICTORY_LOG_DIR"] = str(logs_dir)
    env.pop("VICTORY_LOG_FILE", None)

    logs_dir.mkdir(parents=True, exist_ok=True)
    before_logs = set(logs_dir.glob("session-*.log"))

    cmd = [
        str(exe_path),
        "run",
        str(game_exe),
        "--console",
        console,
        "--execute",
    ]
    print(f"[bench] Launching: {' '.join(cmd)}")
    print(
        f"[bench] VICTORY_LOG={env['VICTORY_LOG']} VICTORY_POKE={env['VICTORY_POKE']} "
        f"duration={duration_s:.0f}s"
    )

    started = time.monotonic()
    proc = subprocess.Popen(
        cmd,
        cwd=str(REPO_ROOT),
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
    )

    try:
        deadline = started + duration_s
        while time.monotonic() < deadline:
            if proc.poll() is not None:
                print(
                    f"[bench] Warning: victory.exe exited early with code {proc.returncode}",
                    file=sys.stderr,
                )
                break
            time.sleep(min(0.5, max(0.0, deadline - time.monotonic())))
    except KeyboardInterrupt:
        print("\n[bench] Interrupted by user; terminating victory.exe cleanly...")
    finally:
        elapsed = time.monotonic() - started
        terminate_process_cleanly(proc)

    stderr_text = ""
    if proc.stderr is not None:
        try:
            stderr_text = proc.stderr.read().decode("utf-8", errors="replace")
        except Exception:
            pass

    log_path: Optional[Path] = None
    for line in stderr_text.splitlines():
        if line.startswith("Log: "):
            candidate = Path(line[5:].strip())
            if candidate.is_file():
                log_path = candidate
                break

    if log_path is None:
        after_logs = sorted(set(logs_dir.glob("session-*.log")) - before_logs)
        if after_logs:
            log_path = after_logs[-1]
        else:
            all_logs = sorted(logs_dir.glob("session-*.log"))
            if all_logs:
                log_path = all_logs[-1]

    if log_path is None or not log_path.is_file():
        raise RuntimeError(
            f"Could not locate generated session log in {logs_dir}. "
            f"Stderr was:\n{stderr_text}"
        )

    return log_path, elapsed


def append_csv(csv_path: Path, metrics: BenchMetrics) -> None:
    csv_path.parent.mkdir(parents=True, exist_ok=True)
    row = asdict(metrics)
    fieldnames = list(row.keys())
    write_header = not csv_path.exists() or csv_path.stat().st_size == 0
    with csv_path.open("a", newline="", encoding="utf-8") as f:
        writer = csv.DictWriter(f, fieldnames=fieldnames)
        if write_header:
            writer.writeheader()
        writer.writerow(row)


def fmt(val: object, suffix: str = "") -> str:
    if val is None:
        return "n/a"
    return f"{val}{suffix}"


def print_summary(m: BenchMetrics) -> None:
    rows = [
        ("Timestamp (UTC)", m.timestamp_utc),
        ("Git Commit", m.git_commit),
        ("Label", m.label or "-"),
        ("Run Duration", f"{m.duration_s:.1f} s"),
        ("Session Log", m.log_file),
        ("Startup / First Frame", fmt(m.startup_compile_s, " s")),
        (
            "Shader Cache (Hits / Misses)",
            f"{fmt(m.shader_hits)} / {fmt(m.shader_misses)}",
        ),
        ("FPS Samples (5s windows)", str(m.fps_samples)),
        ("FPS (Median / Mean)", f"{fmt(m.fps_median)} / {fmt(m.fps_mean)}"),
        (
            "Frame Time (Med / Mean / P95)",
            f"{fmt(m.frame_ms_median, ' ms')} / {fmt(m.frame_ms_mean, ' ms')} / {fmt(m.frame_ms_p95, ' ms')}",
        ),
        (
            "Prep / GPU / Copyback (Med)",
            f"{fmt(m.prep_ms_median, ' ms')} / {fmt(m.gpu_ms_median, ' ms')} / {fmt(m.copyback_ms_median, ' ms')}",
        ),
        ("Draws / Frame (Median)", fmt(m.draws_per_frame_median)),
        (
            "VRAM Used Peak / Last / Budget",
            f"{fmt(m.vram_used_peak_mb, ' MB')} / {fmt(m.vram_used_last_mb, ' MB')} / {fmt(m.vram_budget_mb, ' MB')}",
        ),
        (
            "VRAM Peak (Tex / RT / Buf)",
            f"{fmt(m.vram_title_tex_peak_mb, ' MB')} / {fmt(m.vram_rt_peak_mb, ' MB')} / {fmt(m.vram_card_buf_peak_mb, ' MB')}",
        ),
        ("Host Memory Pressure Events", str(m.host_pressure_events)),
        (
            "Dropped Draws/Frame (Mean / Max)",
            f"{fmt(m.dropped_draws_per_frame_mean)} / {fmt(m.dropped_draws_per_frame_max)}",
        ),
        ("Dropped Pipeline Warnings", str(m.dropped_pipeline_warns)),
        ("Indexed Tex Re-uploads", str(m.indexed_tex_reupload_count)),
        (
            "Indexed Tex Uploaded / Waiting",
            f"{fmt(m.indexed_tex_total_uploaded)} ({fmt(m.indexed_tex_total_mb, ' MB')}) / {fmt(m.indexed_tex_waiting)}",
        ),
    ]
    key_w = max(len(k) for k, _ in rows)
    val_w = max(len(v) for _, v in rows)
    border = f"+-{'-' * key_w}-+-{'-' * val_w}-+"
    print("\n" + border)
    print(f"| {'Metric'.ljust(key_w)} | {'Value'.ljust(val_w)} |")
    print(border)
    for k, v in rows:
        print(f"| {k.ljust(key_w)} | {v.ljust(val_w)} |")
    print(border + "\n")


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Automated Victory benchmark & telemetry harness."
    )
    parser.add_argument(
        "--duration",
        type=float,
        default=150.0,
        help="Run duration in seconds before clean termination (default: 150).",
    )
    parser.add_argument(
        "--cmd",
        type=Path,
        default=DEFAULT_CMD_PATH,
        help="Path to Play-VIctory-4GB.cmd.",
    )
    parser.add_argument(
        "--exe",
        type=Path,
        default=DEFAULT_EXE_PATH,
        help="Path to target/release/victory.exe.",
    )
    parser.add_argument(
        "--logs-dir",
        type=Path,
        default=DEFAULT_LOGS_DIR,
        help="Directory where session-*.log files are written.",
    )
    parser.add_argument(
        "--csv",
        type=Path,
        default=DEFAULT_CSV_PATH,
        help="Output CSV path (default: benchmarks/results.csv).",
    )
    parser.add_argument(
        "--console",
        type=str,
        default=None,
        help="Optional console profile override (default: parsed from .cmd).",
    )
    parser.add_argument(
        "--label",
        type=str,
        default="baseline",
        help="Short label for this run in results.csv (default: baseline).",
    )
    parser.add_argument(
        "--parse-log",
        type=Path,
        default=None,
        help="Parse an existing session log instead of launching victory.exe.",
    )
    parser.add_argument(
        "--no-csv",
        action="store_true",
        help="Do not append a row to benchmarks/results.csv.",
    )
    args = parser.parse_args()

    commit = git_commit_hash()
    if args.parse_log is not None:
        if not args.parse_log.is_file():
            print(f"Log file not found: {args.parse_log}", file=sys.stderr)
            return 2
        log_path = args.parse_log
        elapsed = args.duration
    else:
        log_path, elapsed = run_victory_session(
            cmd_path=args.cmd,
            exe_path=args.exe,
            logs_dir=args.logs_dir,
            duration_s=args.duration,
            console_override=args.console,
        )

    metrics = parse_session_log(
        log_path=log_path,
        duration_s=elapsed,
        label=args.label,
        commit=commit,
    )
    if not args.no_csv:
        append_csv(args.csv, metrics)
        print(f"[bench] Appended metrics to {args.csv}")
    print_summary(metrics)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
