#!/usr/bin/env python3
"""Run BEAM controls and retain private, machine-readable observations."""
import argparse
import hashlib
import json
import math
import os
import platform
import resource
import signal
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent
EXPECTED_CHECKSUM = 2974731200957136516
PHASES = ("cpu", "normal_nif", "dirty_cpu", "dirty_io", "alloc", "mailbox", "receive", "ets")
EXPECTED_PHASES = len(PHASES)


def checksum_from(path: Path) -> tuple[int | None, int]:
    checksum, phases = None, []
    for line in path.read_text(errors="replace").splitlines():
        try:
            row = json.loads(line)
        except json.JSONDecodeError:
            continue
        if not isinstance(row, dict):
            continue
        if row.get("type") == "phase":
            phases.append(row.get("phase"))
        elif row.get("type") == "run_end" and type(row.get("total_checksum")) is int:
            if checksum is not None or tuple(phases) != PHASES:
                return None, len(phases)
            checksum = row["total_checksum"]
    return checksum, len(phases)


def _terminate_group(proc, sig):
    try:
        os.killpg(proc.pid, sig)
    except ProcessLookupError:
        pass


def _group_alive(pid):
    try:
        os.killpg(pid, 0)
    except ProcessLookupError:
        return False
    return True


def _stop_group(proc, grace_seconds=5.0):
    _terminate_group(proc, signal.SIGTERM)
    deadline = time.monotonic() + grace_seconds
    while True:
        remaining = deadline - time.monotonic()
        if proc.poll() is None:
            if remaining <= 0:
                break
            try:
                proc.wait(timeout=min(0.05, remaining))
            except subprocess.TimeoutExpired:
                continue
        if not _group_alive(proc.pid):
            return
        if remaining <= 0:
            break
        time.sleep(min(0.05, remaining))
    _terminate_group(proc, signal.SIGKILL)
    if proc.poll() is None:
        proc.wait()


def run_one(name, cmd, cwd, logfile, timeout_seconds=120):
    start = time.monotonic()
    proc = subprocess.Popen(cmd, cwd=cwd, stdout=logfile, stderr=subprocess.STDOUT,
                            start_new_session=True)
    cancelled = False
    timed_out = False
    try:
        status = proc.wait(timeout=timeout_seconds)
    except subprocess.TimeoutExpired:
        timed_out = True
        _stop_group(proc)
        status = 124
    except KeyboardInterrupt:
        cancelled = True
        _stop_group(proc)
        status = 130
    return {"name": name, "workload_status": status, "cancelled": cancelled,
            "timed_out": timed_out, "elapsed_seconds": time.monotonic() - start,
            "log": logfile.name}


def sidecar_evidence(run_dir: Path, export: Path) -> dict[str, object]:
    evidence: dict[str, object] = {"joined": False}
    if not export.is_file():
        return evidence
    with export.open("rb") as raw:
        evidence["export_sha256"] = hashlib.file_digest(raw, "sha256").hexdigest()
    try:
        summary = json.loads((run_dir / "beam" / "summary.json").read_text())
        capture = json.loads((run_dir / "beam" / "capture.json").read_text())
        if capture.get("record_target") != "beam_sidecar":
            return evidence
        evidence.update(process_records=summary["process_records"],
                        dropped_procs=summary["dropped_procs"],
                        joined=summary["process_records"] > 0 and summary["has_footer"] is True)
    except (OSError, ValueError, KeyError, TypeError, AttributeError) as error:
        evidence["read_error"] = str(error)
    return evidence


def main(argv=None):
    parser = argparse.ArgumentParser()
    parser.add_argument("output", type=Path)
    parser.add_argument("--with-sidecar", action="store_true",
                        help="run an additional consenting Mix VM with scheduler accounting")
    parser.add_argument("--helper", nargs="+", help="authorized helper command (argv is never recorded)")
    parser.add_argument("--timeout-seconds", type=float, default=120.0,
                        help="per-step timeout in seconds")
    args = parser.parse_args(argv)
    if not math.isfinite(args.timeout_seconds) or args.timeout_seconds <= 0:
        parser.error("--timeout-seconds must be positive")
    os.umask(0o077)
    out = args.output.expanduser().resolve()
    if out.exists():
        if not out.is_dir() or any(out.iterdir()):
            parser.error("output must be a new or empty directory")
    else:
        out.mkdir(parents=True, mode=0o700)
    if out.stat().st_uid != os.geteuid() or out.stat().st_mode & 0o077:
        parser.error("output must be private to the current user")
    if args.helper and any(not part for part in args.helper):
        parser.error("helper arguments cannot be empty")

    hotlap = Path(os.environ.get("HOTLAP_BIN", "hotlap")).expanduser()
    hotlap = str(hotlap.resolve()) if "/" in str(hotlap) else str(hotlap)
    # Compile once, outside both measured windows and without a compiler VM in perf.
    subprocess.run(["mix", "compile"], cwd=ROOT, check=True, timeout=args.timeout_seconds)
    commands = [
        ("unprofiled", ["mix", "run", "--no-compile", "bench.exs"]),
        ("native", [hotlap, "cpu", "--json", "--out", str(out / "hotlap-cpu"), "--", "mix", "run", "--no-compile", "bench.exs"]),
    ]
    if args.with_sidecar:
        ebin = out / "ebin"
        ebin.mkdir()
        source = ROOT.parents[1] / "crates/hotlap-beam/src/hotlap_beam.erl"
        subprocess.run(["erlc", "-Werror", "-o", ebin, source], check=True)
        export = out / "runtime.jsonl"
        commands.append(("sidecar", [hotlap, "cpu", "--json", "--out", str(out / "joined"),
                                      "--beam-sidecar", str(export), "--", "mix", "run",
                                      "--no-compile", "sidecar.exs", str(ebin), str(export)]))
    if args.helper:
        commands.append(("authorized_helper", args.helper))
    observations = {"platform": platform.platform(), "machine": platform.machine(),
        "limits": {"open_files": resource.getrlimit(resource.RLIMIT_NOFILE),
                   "processes": resource.getrlimit(resource.RLIMIT_NPROC) if hasattr(resource, "RLIMIT_NPROC") else None},
        "hotlap_binary": hotlap, "runs": []}
    try:
        for name, cmd in commands:
            with (out / f"{name}.log").open("x") as log:
                row = run_one(name, cmd, ROOT, log, timeout_seconds=args.timeout_seconds)
            run_dir = out / ("joined" if name == "sidecar" else "hotlap-cpu")
            if name in ("native", "sidecar"):
                row["profiler_status"] = row.pop("workload_status")
                run_json = run_dir / "run.json"
                try:
                    recorded = json.loads(run_json.read_text())
                    row["workload_status"] = recorded.get("exit_status")
                except (OSError, json.JSONDecodeError):
                    row["workload_status"] = None
            else:
                row["profiler_status"] = None
            if name == "sidecar":
                row.update(sidecar_evidence(run_dir, out / "runtime.jsonl"))
            if name in ("unprofiled", "native", "sidecar"):
                path = out / "unprofiled.log" if name == "unprofiled" else run_dir / "stdout.log"
                checksum, phases = checksum_from(path) if path.exists() else (None, 0)
                row.update(checksum=checksum, completed_phases=phases,
                           checksum_ok=checksum == EXPECTED_CHECKSUM and phases == EXPECTED_PHASES)
            observations["runs"].append(row)
            if row["cancelled"]:
                observations["cancelled"] = True
                break
    except KeyboardInterrupt:
        observations["cancelled"] = True
    versions = {}
    for exe, argv2 in (("erl", ["-noshell", "-eval", 'io:format("OTP ~s ERTS ~s~n", [erlang:system_info(otp_release), erlang:system_info(version)]), halt().']), ("elixir", ["--version"]), ("hotlap", ["--version"])):
        binary = hotlap if exe == "hotlap" else exe
        try:
            versions[exe] = subprocess.run([binary] + argv2, cwd=ROOT, text=True, stdout=subprocess.PIPE,
                                           stderr=subprocess.STDOUT, timeout=5).stdout.strip()
        except Exception as exc:
            versions[exe] = f"unavailable: {exc}"
    observations["versions"] = versions
    (out / "observations.json").write_text(json.dumps(observations, indent=2, default=list) + "\n")
    print(out / "observations.json")
    required = [r for r in observations["runs"] if r["name"] != "authorized_helper"]
    if observations.get("cancelled"):
        return 130
    helper_failed = any(row["name"] == "authorized_helper" and (row["workload_status"] != 0 or row.get("timed_out"))
                        for row in observations["runs"])
    return int(helper_failed or len(required) != 2 + int(args.with_sidecar) or any(
        r.get("joined") is False or r["workload_status"] != 0 or r.get("timed_out") or r.get("profiler_status") not in (None, 0) or not r.get("checksum_ok")
        for r in required))


if __name__ == "__main__":
    raise SystemExit(main())
