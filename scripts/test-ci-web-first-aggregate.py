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
    "LINUX_SKIP": "",
    "GIT_SOURCES_RESULT": "success",
    "EVENT_NAME": "pull_request",
}


def evaluate(**overrides):
    env = dict(GOOD)
    env.update(overrides)
    return aggregate.evaluate(env)


class TestWebFirstAggregate(unittest.TestCase):
    def test_all_legs_success_passes(self):
        self.assertEqual(evaluate(), [])

    def test_docs_only_web_skip_passes(self):
        self.assertEqual(evaluate(WEB_RESULT="skipped", PLATFORMS_WEB="false"), [])

    def test_web_skipped_when_selected_fails(self):
        self.assertTrue(evaluate(WEB_RESULT="skipped"))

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
            evaluate(HEIF_RESULT="skipped", LINUX_SKIP="photocraft-io photocraft-text"), [])

    def test_heif_skipped_unexpectedly_fails(self):
        self.assertTrue(evaluate(HEIF_RESULT="skipped"))

    def test_heif_skipped_on_schedule_passes(self):
        self.assertEqual(evaluate(
            EVENT_NAME="schedule", PLATFORMS_RESULT="skipped", PLATFORMS_WEB="",
            WEB_RESULT="skipped", HEIF_RESULT="skipped", GIT_SOURCES_RESULT="skipped"), [])

    def test_git_sources_failure_fails(self):
        self.assertTrue(evaluate(GIT_SOURCES_RESULT="failure"))

    def test_git_sources_skipped_off_schedule_fails(self):
        self.assertTrue(evaluate(GIT_SOURCES_RESULT="skipped"))


if __name__ == "__main__":
    unittest.main()
