#!/usr/bin/env python3
"""Guard the workflow-level required-check and native-release trigger contracts."""
from pathlib import Path
import re
import unittest

WORKFLOWS = Path(__file__).resolve().parents[1] / '.github' / 'workflows'


def block(text, label, indent=0):
    match = re.search(rf'^{" " * indent}{re.escape(label)}:[ \t]*\n', text, re.M)
    if not match:
        raise AssertionError(f'missing {label} block')
    return re.split(rf'^(?= {{0,{indent}}}\S)', text[match.end():], maxsplit=1, flags=re.M)[0]


class WorkflowTriggers(unittest.TestCase):
    def test_labels_cannot_create_a_required_check(self):
        ci = (WORKFLOWS / 'ci.yml').read_text()
        triggers = block(ci, 'on')
        pr = block(triggers, 'pull_request', 2)
        self.assertRegex(pr, r'(?m)^    types: \[opened, synchronize, reopened\]$')
        self.assertNotIn('github.event.label', ci)
        self.assertRegex(triggers, r'(?m)^  workflow_dispatch:$')
        if '  test-without-heif:' in ci:
            self.assertIn('      desktop:', triggers)
            self.assertIn('      full_sweep:', triggers)

    def test_required_job_evaluates_failed_skipped_and_cancelled_dependencies(self):
        ci = (WORKFLOWS / 'ci.yml').read_text()
        job_id = re.search(r'(?m)^  ([\w-]+):\n(?:    #.*\n)*    name: web-first aggregate$', ci)
        self.assertIsNotNone(job_id)
        aggregate = block(ci, job_id[1], 2)
        # A status function overrides implicit success(), so dependency failures/skips
        # reach the evaluator. GitHub cancels this check on a workflow cancellation.
        self.assertRegex(aggregate, r'(?m)^    if: \$\{\{ !cancelled\(\) \}\}$')
        self.assertRegex(aggregate, r'(?m)^      - name: Check Tier 1 legs\n        env:$')
        self.assertIn('run: python3 scripts/ci-web-first-aggregate.py', aggregate)

    def test_native_release_needs_explicit_authorization(self):
        release = (WORKFLOWS / 'release.yml').read_text()
        signer = (WORKFLOWS / 'nightly-sign.yml').read_text()
        for workflow in (release, signer):
            with self.subTest(workflow=workflow.splitlines()[0]):
                triggers = block(workflow, 'on')
                self.assertEqual(re.findall(r'(?m)^  ([\w-]+):', triggers), ['workflow_dispatch'])
                opt_in = block(triggers, 'authorize_native_release', 6)
                self.assertIn('type: boolean', opt_in)
                self.assertIn('default: false', opt_in)
                jobs = block(workflow, 'jobs')
                for name in re.findall(r'(?m)^  ([\w-]+):$', jobs):
                    job = block(jobs, name, 2)
                    condition = re.search(r'(?m)^    if: (.*(?:\n      \S[^\n]*)*)', job)
                    self.assertIsNotNone(condition, name)
                    for guard in ("vars.NATIVE_RELEASE_ENABLED == 'true'", 'inputs.authorize_native_release'):
                        self.assertIn(guard, condition[1], name)


if __name__ == '__main__':
    unittest.main()
