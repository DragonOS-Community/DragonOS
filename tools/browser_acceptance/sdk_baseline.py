#!/usr/bin/env python3
"""Measure independent sessions restored from an official Cube browser template."""

import argparse
import json
from pathlib import Path, PurePosixPath
import signal
import time


def sample(sandbox, browser_pid=None):
    # The official image exposes the container subtree at /sys/fs/cgroup. The
    # SDK command may be in a child cgroup, while memory.current is hierarchical.
    command = r"""
set -eu
cd /sys/fs/cgroup
awk '$5 == "/sys/fs/cgroup" && / - cgroup2 / {print $4}' /proc/self/mountinfo
sed -n 's/^0:://p' /proc/self/cgroup
cat memory.current memory.peak memory.max
awk '$1 == "inactive_file" {print $2}' memory.stat
"""
    if browser_pid is not None:
        command += f"sed -n 's/^0:://p' /proc/{int(browser_pid)}/cgroup\n"
    fields = sandbox.commands.run(command, timeout=10).stdout.splitlines()
    root, member, current, peak, maximum, inactive, *browser = fields
    mount_root = PurePosixPath(root)
    if not mount_root.is_absolute() or ".." in mount_root.parts:
        raise ValueError("invalid cgroup mount root")
    if len(browser) != int(browser_pid is not None):
        raise ValueError("invalid cgroup sample")
    for path in (member, *browser):
        location = PurePosixPath(path)
        # Procfs uses parent components for tasks outside the namespace root.
        if ".." in location.parts or not location.is_relative_to(mount_root):
            raise ValueError("inconsistent cgroup membership")
    return {
        "cgroup_root": root,
        "command_cgroup": member,
        "browser_cgroup": browser[0] if browser else None,
        "current_bytes": int(current),
        "peak_bytes": int(peak),
        "limit_bytes": None if maximum == "max" else int(maximum),
        "inactive_file_bytes": int(inactive),
        "working_set_bytes": max(0, int(current) - int(inactive)),
    }


def measure(template, fixture):
    from e2b import Sandbox
    from playwright.sync_api import sync_playwright

    result = {"template_id": template, "samples": {}, "cleanup": "not_created"}
    stage = "create"
    sandbox = None
    start = time.monotonic()
    try:
        sandbox = Sandbox.create(template=template, timeout=180, request_timeout=30)
        result.update(create_s=time.monotonic() - start, sandbox_id=sandbox.sandbox_id)
        stage = "after_restore"
        result["samples"][stage] = sample(sandbox)
        stage = "browser"
        operations = {}
        clock = time.monotonic()
        timeline = {"start_unix_s": time.time(), "offsets_s": operations}
        result["browser_timing"] = timeline

        def mark(operation):
            operations[operation] = time.monotonic() - clock

        def record_failure(exc):
            timeline["end_s"] = time.monotonic() - clock
            result["failed_operation"] = next(reversed(operations), "playwright_start")
            result["operation_error_type"] = f"{type(exc).__module__}.{type(exc).__qualname__}"

        def timeout_browser(_signum, _frame):
            timeline["deadline_expired"] = True
            raise TimeoutError("browser deadline exceeded")

        previous = signal.signal(signal.SIGALRM, timeout_browser)
        signal.alarm(60)
        try:
            mark("playwright_start")
            with sync_playwright() as playwright:
                try:
                    mark("connect_over_cdp")
                    browser = playwright.chromium.connect_over_cdp(
                        f"https://{sandbox.get_host(9000)}/cdp?", timeout=20_000
                    )
                    mark("browser_process_info")
                    session = browser.new_browser_cdp_session()
                    processes = session.send("SystemInfo.getProcessInfo")["processInfo"]
                    pid = next(p["id"] for p in processes if p["type"] == "browser")
                    mark("new_context")
                    context = browser.new_context()
                    mark("new_page")
                    page = context.new_page()
                    page.set_default_timeout(15_000)
                    mark("set_content")
                    page.set_content(fixture)
                    mark("click")
                    page.get_by_role("button", name="Run").click()
                    mark("wait_for_clicked")
                    page.get_by_role("button", name="Clicked").wait_for()
                    mark("screenshot")
                    if not page.screenshot().startswith(b"\x89PNG\r\n\x1a\n"):
                        raise ValueError("invalid screenshot")
                    stage = "after_click_screenshot"
                    mark("after_click_sample")
                    result["samples"][stage] = sample(sandbox, pid)
                    stage = "close_context"
                    mark("close_context")
                    context.close()
                except Exception as exc:
                    record_failure(exc)
                    raise
                mark("playwright_stop")
        except Exception as exc:
            if "failed_operation" not in result:
                record_failure(exc)
            raise
        finally:
            signal.alarm(0)
            signal.signal(signal.SIGALRM, previous)
            timeline.setdefault("end_s", time.monotonic() - clock)
        stage = "before_kill"
        result["samples"][stage] = sample(sandbox, pid)
    except Exception as exc:
        result.update(failed_stage=stage, error_type=type(exc).__name__)
    finally:
        if sandbox is not None:
            start = time.monotonic()
            try:
                result["cleanup"] = "success" if sandbox.kill(request_timeout=90) else "absent"
            except Exception as exc:
                result.update(cleanup="error", cleanup_error_type=type(exc).__name__)
            result["kill_s"] = time.monotonic() - start
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--template", required=True)
    parser.add_argument("--sessions", type=int, default=1)
    args = parser.parse_args()
    if args.sessions < 1:
        parser.error("--sessions must be positive")
    fixture = Path(__file__).with_name("fixture.html").read_text()
    for _ in range(args.sessions):
        result = measure(args.template, fixture)
        print(json.dumps(result), flush=True)
        if "failed_stage" in result or result["cleanup"] != "success":
            return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
