#!/usr/bin/env python3
"""Run paired direct and delegated trials on independent copies of a fixed Git commit."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import signal
import statistics
import subprocess
import tempfile
import time


STRATEGIES = ("direct", "delegated")
TOKEN_FIELDS = ("gpt_input_tokens", "gpt_output_tokens", "local_input_tokens", "local_output_tokens")


def command(value):
    if not isinstance(value, list) or not value or not all(isinstance(arg, str) and arg for arg in value):
        raise ValueError("commands must be nonempty argument arrays")
    return value


def run(argv, cwd, timeout, payload=None, stdout=subprocess.PIPE):
    with subprocess.Popen(argv, cwd=cwd, start_new_session=True, stdin=subprocess.PIPE,
                          stdout=stdout, stderr=subprocess.DEVNULL) as child:
        try:
            output, _ = child.communicate(payload, timeout=timeout)
        except subprocess.TimeoutExpired:
            try:
                os.killpg(child.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            child.communicate()
            return None, None
        return child.returncode, output


def git(worktree, *args, stdout=subprocess.PIPE):
    code, output = run(["git", *args], worktree, 120, stdout=stdout)
    if code != 0:
        raise ValueError(f"Git {args[0]} failed")
    return output


def driver_report(output):
    report = json.loads(output)
    if not isinstance(report, dict) or set(report) - {*TOKEN_FIELDS, "revisions"}:
        raise ValueError("driver JSON has unexpected fields")
    for field, value in report.items():
        if type(value) is not int or value < 0:
            raise ValueError(f"{field} must be a nonnegative integer")
    return report


def checkout(source, baseline, worktree):
    object_format = "sha256" if len(baseline) == 64 else "sha1"
    git(worktree, "init", "--quiet", "--template=", f"--object-format={object_format}")
    # Fetch copies objects without importing the source repository's local Git config.
    git(worktree, "fetch", "--quiet", "--no-tags", str(source), baseline)
    git(worktree, "checkout", "--quiet", "--detach", baseline)


def trial(source, baseline, task, strategy, driver, verification, timeout, patch_path):
    with tempfile.TemporaryDirectory(prefix="delegation-benchmark-") as directory:
        worktree = Path(directory)
        checkout(source, baseline, worktree)
        started = time.monotonic()
        code, output = run(driver, worktree, timeout, json.dumps(task).encode())
        elapsed = time.monotonic() - started
        metrics = {}
        status = "timed_out" if code is None else "failed"
        if code == 0:
            try:
                metrics = driver_report(output)
                status = "completed"
            except (ValueError, UnicodeError):
                status = "invalid_report"
        git(worktree, "add", "--all")
        with patch_path.open("wb") as patch:
            git(worktree, "diff", "--cached", "--binary", "--no-ext-diff", "--no-textconv",
                baseline, "--", stdout=patch)
    with tempfile.TemporaryDirectory(prefix="delegation-verification-") as directory:
        worktree = Path(directory)
        checkout(source, baseline, worktree)
        if patch_path.stat().st_size:
            git(worktree, "apply", "--", str(patch_path.resolve()))
        check_code, _ = run(verification, worktree, timeout, stdout=subprocess.DEVNULL)
    return {
        "strategy": strategy,
        "driver_status": status,
        "driver_exit_code": code,
        "elapsed_secs": round(elapsed, 3),
        "verification_exit_code": check_code,
        "verification_passed": check_code == 0,
        "patch": patch_path.name,
        "revisions": metrics.get("revisions"),
        **{field: metrics.get(field) for field in TOKEN_FIELDS},
    }


def summarize(trials, reviews):
    def median(rows, field):
        observed = [row[field] for row in rows if row[field] is not None]
        return {"median": statistics.median(observed) if observed else None, "observed": len(observed)}

    summary = {}
    for strategy in STRATEGIES:
        rows = [row for row in trials if row["strategy"] == strategy]
        fields = ("elapsed_secs", "revisions", *TOKEN_FIELDS, "review_score")
        scores = [{**row, "review_score": reviews.get(row["patch"])} for row in rows]
        summary[strategy] = {
            "trials": len(rows),
            "completed": sum(row["driver_status"] == "completed" for row in rows),
            "verification_passed": sum(row["verification_passed"] for row in rows),
            "verification_pass_rate": sum(row["verification_passed"] for row in rows) / len(rows),
            **{field: median(scores, field) for field in fields},
        }
    return summary


def compare(plan, output):
    baseline = plan["base_commit"]
    if not re.fullmatch(r"(?:[a-f0-9]{40}|[a-f0-9]{64})", baseline):
        raise ValueError("base_commit must be a full lowercase Git object ID")
    source = Path(plan["project"]).resolve(strict=True)
    if git(source, "rev-parse", "--verify", baseline + "^{commit}").decode().strip() != baseline:
        raise ValueError("base_commit must identify a commit")
    task = {key: plan[key] for key in ("instruction", "acceptance_criteria", "base_commit")}
    if not isinstance(task["instruction"], str) or not task["instruction"].strip():
        raise ValueError("instruction must be a nonempty string")
    criteria = command(task["acceptance_criteria"])
    verification = command(plan["verify"])
    drivers = {name: command(plan[name]) for name in STRATEGIES}
    repetitions = plan.get("repetitions", 1)
    timeout = plan.get("timeout_secs", 900)
    if type(repetitions) is not int or not 1 <= repetitions <= 100:
        raise ValueError("repetitions must be between 1 and 100")
    if type(timeout) is not int or timeout < 1:
        raise ValueError("timeout_secs must be positive")
    output.mkdir(mode=0o700)
    trials = []
    for number in range(1, repetitions + 1):
        # Alternate execution order to reduce warmup and contention bias.
        order = STRATEGIES if number % 2 else reversed(STRATEGIES)
        for strategy in order:
            patch = output / f"{number:03}-{strategy}.patch"
            row = trial(source, baseline, task, strategy, drivers[strategy], verification, timeout, patch)
            trials.append({"pair": number, **row})
    task_digest = hashlib.sha256(json.dumps(task, sort_keys=True).encode()).hexdigest()
    report = {"base_commit": baseline, "task_sha256": task_digest, "acceptance_criteria": criteria,
              "trials": trials, "review_scores": {}, "summary": summarize(trials, {})}
    (output / "report.json").write_text(json.dumps(report, ensure_ascii=False, indent=2) + "\n")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("plan", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--score", type=Path, help="update an existing report with patch scores")
    args = parser.parse_args()
    if args.score:
        # The plan argument is the report to review in scoring mode.
        report = json.loads(args.plan.read_text())
        reviews = json.loads(args.score.read_text())
        expected = {row["patch"] for row in report["trials"]}
        if not isinstance(reviews, dict) or set(reviews) - expected or any(
            type(score) is not int or not 1 <= score <= 5 for score in reviews.values()
        ):
            parser.error("scores must map patch names to integers from 1 to 5")
        report["review_scores"] = reviews
        report["summary"] = summarize(report["trials"], reviews)
        with args.output.open("x") as result:
            json.dump(report, result, ensure_ascii=False, indent=2)
            result.write("\n")
    else:
        compare(json.loads(args.plan.read_text()), args.output)


if __name__ == "__main__":
    main()
