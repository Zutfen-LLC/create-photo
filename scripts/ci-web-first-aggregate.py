#!/usr/bin/env python3
"""Fail-closed ready/main or extended verdict. Draft fast feedback is informational.

Reads job results from the environment (wired in the event-specific workflow's aggregate job):
  GATE_RESULT, WEB_RESULT, HEIF_RESULT, PLATFORMS_RESULT, PLATFORMS_WEB,
  LINUX_SKIP, GIT_SOURCES_RESULT, EVENT_NAME

Only successful selection with valid outputs can authorize an audited docs/CI-logic-only
web skip. A failed selector must widen coverage, not excuse missing legs.
Photo schedules explicitly skip HEIF and git-sources, not optimized web packaging.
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

    if event == "workflow_dispatch" and env.get("FAST_DISPATCH") == "true":
        # This run has a distinct, non-required check name. Never credit a partial heavy run.
        heavy = [gate, web] + [heif]
        if platforms == "success" and env.get("FAST_RESULT") == "success" and all(
                result == "skipped" for result in heavy):
            return []
        return ["informational dispatch failed or has unexpected heavy jobs"]
    if event == "pull_request":
        if env.get("PR_ACTION") not in {"opened", "synchronize", "reopened", "ready_for_review"}:
            return ["this PR activity cannot qualify a merge"]
        if env.get("PR_DRAFT") != "false":
            return ["draft fast feedback is not merge qualification"]
        if env.get("LIVE_PR_RESULT") != "success":
            return ["missing or stale exact PR qualification"]
    elif event not in {"push", "schedule", "workflow_dispatch"}:
        return ["unrecognized qualification event"]

    problems = []
    if env.get("FAST_RESULT") != "skipped":
        problems.append("full qualification must not use the informational job")
    scope = env.get("SCOPE")
    expected_web = {"docs": "false", "ci-logic": "false", "native": "true", "web": "true", "full": "true"}
    if platforms == "success" and (scope not in expected_web or expected_web[scope] != platforms_web):
        problems.append("missing or contradictory selector scope")
    if platforms == "success" and event != "pull_request" and scope != "full":
        problems.append("non-PR qualification must use full scope")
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
        if linux_skip != "none" and (event != "pull_request" or scope != "native" or
                                      not re.fullmatch(rf"{package}(?: {package})*", linux_skip)):
            problems.append(f"invalid selector Linux exclusion output for {event!r}: {linux_skip!r}")
            valid_selection = False
    elif platforms != "failure":
        problems.append(f"selector unexpectedly {platforms or 'missing'}")

    web_skip_ok = valid_selection and platforms_web == "false"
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
                "PLATFORMS_WEB", "LINUX_SKIP", "GIT_SOURCES_RESULT", "EVENT_NAME"):
        print(f"{key}={env.get(key, '')}")
    if problems:
        for problem in problems:
            print(f"::error::web-first aggregate: {problem}")
        return 1
    print("web-first aggregate: all applicable checks succeeded")
    return 0


if __name__ == "__main__":
    sys.exit(main())
