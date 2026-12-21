#!/usr/bin/env python3
"""Web-first aggregate gate (#57): fail unless every applicable Tier 1 leg succeeded.

Reads job results from the environment (wired in ci.yml's `web-first aggregate` job):
  GATE_RESULT, WEB_RESULT, HEIF_RESULT, PLATFORMS_RESULT, PLATFORMS_WEB,
  LINUX_SKIP, GIT_SOURCES_RESULT, EVENT_NAME, RUN_CANCELLED

Only successful selection with valid outputs can authorize a docs-only
web skip. A failed selector must widen coverage, not excuse missing legs.
Photo schedules explicitly skip the selector, web, HEIF and git-sources.
"""
import os
import re
import sys


def evaluate(env):
    gate = env.get("GATE_RESULT")
    web = env.get("WEB_RESULT")
    platforms = env.get("PLATFORMS_RESULT")
    platforms_web = env.get("PLATFORMS_WEB")
    event = env.get("EVENT_NAME")
    heif = env.get("HEIF_RESULT")
    linux_skip = env.get("LINUX_SKIP") or ""
    git_sources = env.get("GIT_SOURCES_RESULT")
    schedule = event == "schedule"
    schedule_without_selector = schedule and platforms == "skipped"

    problems = []
    if env.get("RUN_CANCELLED") != "false":
        problems.append("workflow is cancelled or cancellation status is missing/invalid")
    if gate != "success":
        problems.append(f"gate leg must succeed (result: {gate or 'missing'})")

    valid_selection = platforms == "success" and platforms_web in ("true", "false")
    if platforms == "success":
        if platforms_web not in ("true", "false"):
            problems.append(f"invalid selector web output: {platforms_web!r}")
        elif platforms_web == "false" and event != "pull_request":
            problems.append("documentation-only web selection is restricted to pull requests")
            valid_selection = False
        # `none` is an explicit empty exclusion list; an absent output is not valid.
        package = r"(?:photocraft(?:-[a-z0-9-]+)?|xtask)"
        if linux_skip != "none" and not re.fullmatch(rf"{package}(?: {package})*", linux_skip):
            problems.append(f"invalid selector Linux exclusion output: {linux_skip!r}")
            valid_selection = False
    elif platforms != "failure" and not schedule_without_selector:
        problems.append(f"selector unexpectedly {platforms or 'missing'}")

    web_skip_ok = valid_selection and platforms_web == "false"
    web_skip_ok = web_skip_ok or schedule_without_selector
    if web != "success" and not (web == "skipped" and web_skip_ok):
        problems.append(f"web leg unexpectedly {web or 'missing'}")

    heif_skip_ok = schedule or (valid_selection and "photocraft-io" in linux_skip.split())
    if heif != "success" and not (heif == "skipped" and heif_skip_ok):
        problems.append(f"test (without heif) leg unexpectedly {heif or 'missing'}")
    if git_sources != "success" and not (git_sources == "skipped" and schedule):
        problems.append(f"git-sources leg unexpectedly {git_sources or 'missing'}")

    return problems


def main():
    env = dict(os.environ)
    problems = evaluate(env)
    for key in ("GATE_RESULT", "WEB_RESULT", "HEIF_RESULT", "PLATFORMS_RESULT",
                "PLATFORMS_WEB", "LINUX_SKIP", "GIT_SOURCES_RESULT", "EVENT_NAME", "RUN_CANCELLED"):
        print(f"{key}={env.get(key, '')}")
    if problems:
        for problem in problems:
            print(f"::error::web-first aggregate: {problem}")
        return 1
    print("web-first aggregate: all applicable Tier 1 legs succeeded")
    return 0


if __name__ == "__main__":
    sys.exit(main())
