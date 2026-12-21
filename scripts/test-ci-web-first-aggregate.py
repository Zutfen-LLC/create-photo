#!/usr/bin/env python3
"""Tests for scripts/ci-web-first-aggregate.py (run by the CI lint leg)."""
import importlib.util
from pathlib import Path
import unittest

spec = importlib.util.spec_from_file_location(
    "aggregate", Path(__file__).with_name("ci-web-first-aggregate.py"))
aggregate = importlib.util.module_from_spec(spec)
spec.loader.exec_module(aggregate)

GOOD = {
    "GATE_RESULT": "success",
    "WEB_RESULT": "success",
    "HEIF_RESULT": "success",
    "PLATFORMS_RESULT": "success",
    "PLATFORMS_WEB": "true",
    "LINUX_SKIP": "none",
    "GIT_SOURCES_RESULT": "success",
    "EVENT_NAME": "pull_request",
    "PR_ACTION": "synchronize",
    "PR_DRAFT": "false",
    "LIVE_PR_RESULT": "success",
    "FAST_RESULT": "skipped",
    "SCOPE": "full",
}


def evaluate(**overrides):
    env = dict(GOOD)
    env.update(overrides)
    return aggregate.evaluate(env)


class TestWebFirstAggregate(unittest.TestCase):
    def test_all_legs_success_passes(self):
        self.assertEqual(evaluate(), [])

    def test_docs_only_web_skip_passes(self):
        self.assertEqual(evaluate(WEB_RESULT="skipped", PLATFORMS_WEB="false", SCOPE="docs"), [])

    def test_web_skipped_when_selected_fails(self):
        self.assertTrue(evaluate(WEB_RESULT="skipped"))

    def test_bad_selector_result_cannot_justify_web_skip(self):
        for result in (None, "", "skipped", "cancelled", "unknown"):
            with self.subTest(result=result):
                env = dict(GOOD, WEB_RESULT="skipped", PLATFORMS_WEB="false")
                if result is None:
                    del env["PLATFORMS_RESULT"]
                else:
                    env["PLATFORMS_RESULT"] = result
                self.assertTrue(aggregate.evaluate(env))

    def test_success_requires_valid_web_output_even_if_web_succeeded(self):
        for web in ("skipped", "success"):
            for output in (None, "", "yes", "False", " false "):
                with self.subTest(web=web, output=output):
                    env = dict(GOOD, WEB_RESULT=web)
                    if output is None:
                        del env["PLATFORMS_WEB"]
                    else:
                        env["PLATFORMS_WEB"] = output
                    self.assertTrue(aggregate.evaluate(env))

    def test_docs_only_result_requires_explicit_skip_or_web_success(self):
        self.assertTrue(evaluate(WEB_RESULT="", PLATFORMS_WEB="false"))
        self.assertTrue(evaluate(WEB_RESULT="unknown", PLATFORMS_WEB="false"))
        for event in ("push", "workflow_dispatch", "schedule", ""):
            with self.subTest(event=event):
                self.assertTrue(evaluate(EVENT_NAME=event, WEB_RESULT="skipped", PLATFORMS_WEB="false"))

    def test_success_requires_valid_linux_skip_output(self):
        for output in ("", "bad package", "photocraft-io;", "none photocraft-io"):
            with self.subTest(output=output):
                self.assertTrue(evaluate(LINUX_SKIP=output))

    def test_failed_selector_cannot_justify_heif_skip(self):
        self.assertTrue(evaluate(PLATFORMS_RESULT="failure", LINUX_SKIP="photocraft-io",
                                 HEIF_RESULT="skipped"))

    def test_schedule_requires_explicit_results_for_its_exceptions(self):
        scheduled = dict(EVENT_NAME="schedule", PLATFORMS_RESULT="success", PLATFORMS_WEB="true",
                         LINUX_SKIP="none", WEB_RESULT="success", HEIF_RESULT="skipped",
                         GIT_SOURCES_RESULT="skipped")
        for key in ("PLATFORMS_RESULT", "WEB_RESULT", "HEIF_RESULT", "GIT_SOURCES_RESULT"):
            for result in ("", "cancelled", "unknown"):
                with self.subTest(key=key, result=result):
                    self.assertTrue(evaluate(**(scheduled | {key: result})))

    def test_web_failure_fails(self):
        self.assertTrue(evaluate(WEB_RESULT="failure"))

    def test_web_cancelled_fails(self):
        self.assertTrue(evaluate(WEB_RESULT="cancelled"))

    def test_platforms_failure_with_widened_legs_passes(self):
        # Selection failed but the fail-safe widened coverage ran: pass.
        self.assertEqual(evaluate(PLATFORMS_RESULT="failure", PLATFORMS_WEB=""), [])

    def test_platforms_failure_with_web_skipped_fails(self):
        self.assertTrue(evaluate(PLATFORMS_RESULT="failure", PLATFORMS_WEB="", WEB_RESULT="skipped"))

    def test_gate_skipped_fails(self):
        self.assertTrue(evaluate(GATE_RESULT="skipped"))

    def test_gate_failure_fails(self):
        self.assertTrue(evaluate(GATE_RESULT="failure"))

    def test_heif_skipped_by_selection_passes(self):
        self.assertEqual(
            evaluate(SCOPE="native", HEIF_RESULT="skipped", LINUX_SKIP="photocraft-io photocraft-text"), [])

    def test_non_native_scope_cannot_skip_linux_packages(self):
        self.assertTrue(evaluate(SCOPE="full", LINUX_SKIP="photocraft-io", HEIF_RESULT="skipped"))
        self.assertTrue(evaluate(SCOPE="full", LINUX_SKIP="photocraft-io"))

    def test_linux_exclusions_are_pr_only(self):
        for event in ("push", "workflow_dispatch"):
            with self.subTest(event=event):
                self.assertTrue(evaluate(EVENT_NAME=event, HEIF_RESULT="skipped",
                                         LINUX_SKIP="photocraft-io"))
                self.assertTrue(evaluate(EVENT_NAME=event, LINUX_SKIP="photocraft"))
                self.assertEqual(evaluate(EVENT_NAME=event, LINUX_SKIP="none"), [])

    def test_heif_skipped_unexpectedly_fails(self):
        self.assertTrue(evaluate(HEIF_RESULT="skipped"))

    def test_heif_skipped_on_schedule_passes(self):
        self.assertEqual(evaluate(
            EVENT_NAME="schedule", PLATFORMS_RESULT="success", PLATFORMS_WEB="true",
            LINUX_SKIP="none", WEB_RESULT="success", HEIF_RESULT="skipped",
            GIT_SOURCES_RESULT="skipped"), [])

    def test_git_sources_failure_fails(self):
        self.assertTrue(evaluate(GIT_SOURCES_RESULT="failure"))

    def test_git_sources_skipped_off_schedule_fails(self):
        self.assertTrue(evaluate(GIT_SOURCES_RESULT="skipped"))


    def test_only_live_ready_event_with_exact_head_can_qualify(self):
        self.assertEqual(evaluate(PR_ACTION="ready_for_review"), [])
        for kw in ({"PR_DRAFT": "true", "FAST_RESULT": "success"},
                   {"PR_DRAFT": ""}, {"PR_ACTION": "converted_to_draft"},
                   {"PR_ACTION": "labeled"}, {"LIVE_PR_RESULT": "failure"},
                   {"LIVE_PR_RESULT": "skipped"}, {"LIVE_PR_RESULT": "cancelled"},
                   {"LIVE_PR_RESULT": ""}, {"FAST_RESULT": "success"},
                   {"FAST_RESULT": ""}, {"SCOPE": "unknown"},
                   {"SCOPE": "docs", "PLATFORMS_WEB": "true"}):
            with self.subTest(**kw):
                self.assertTrue(evaluate(**kw))

    def test_docs_or_ci_logic_do_not_excuse_missing_native_gate(self):
        for scope in ("docs", "ci-logic"):
            self.assertEqual(evaluate(SCOPE=scope, PLATFORMS_WEB="false", WEB_RESULT="skipped"), [])
            self.assertTrue(evaluate(SCOPE=scope, PLATFORMS_WEB="false", WEB_RESULT="skipped", GATE_RESULT="skipped"))
            self.assertTrue(evaluate(SCOPE=scope, PLATFORMS_WEB="false", WEB_RESULT="skipped", EVENT_NAME="schedule"))


if __name__ == "__main__":
    unittest.main()
