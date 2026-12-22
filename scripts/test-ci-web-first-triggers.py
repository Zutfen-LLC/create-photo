#!/usr/bin/env python3
"""Guard the workflow-level required-check and native-release trigger contracts."""
from pathlib import Path
import re
import subprocess
import sys
import unittest

WORKFLOWS = Path(__file__).resolve().parents[1] / '.github' / 'workflows'


def block(text, label, indent=0):
    match = re.search(rf'^{" " * indent}{re.escape(label)}:[ \t]*\n', text, re.M)
    if not match:
        raise AssertionError(f'missing {label} block')
    return re.split(rf'^(?= {{0,{indent}}}\S)', text[match.end():], maxsplit=1, flags=re.M)[0]


class WorkflowTriggers(unittest.TestCase):
    def test_labels_and_dispatch_cannot_create_a_required_check(self):
        required = (WORKFLOWS / 'ci-qualification.yml').read_text()
        extended = (WORKFLOWS / 'ci.yml').read_text()
        triggers = block(required, 'on')
        self.assertEqual(re.findall(r'(?m)^  ([\w-]+):', triggers), ['pull_request'])
        pr = block(triggers, 'pull_request', 2)
        self.assertRegex(pr, r'(?m)^    types: \[opened, synchronize, reopened, ready_for_review, converted_to_draft\]$')
        self.assertNotIn('github.event.label', required + extended)
        self.assertNotRegex(extended, r'(?m)^    name: .*web-first aggregate')
        self.assertEqual(re.findall(r'(?m)^  ([\w-]+):', block(extended, 'on')),
                         ['push', 'schedule', 'workflow_dispatch'])
        if '  test-without-heif:' in extended:
            self.assertIn('      desktop:', block(extended, 'on'))
            self.assertIn('      full_sweep:', block(extended, 'on'))

    def test_main_push_gate_cold_build_input_is_always_boolean(self):
        # Regression: on push the inputs context is empty, so a bare `inputs.cold_full`
        # operand yields null for gate.yml's boolean-typed cold-build input; the reusable
        # call then never starts (no gate jobs, needs.gate.result == failure) and the
        # aggregate correctly fails closed. The operand must be a comparison so push,
        # schedule, dispatch and the generated PR view all yield a boolean.
        extended = (WORKFLOWS / 'ci.yml').read_text()
        gate = block(extended, 'gate', 2)
        cold_build = re.search(r'(?m)^      cold-build: (.*)$', gate)
        self.assertIsNotNone(cold_build)
        self.assertIn('inputs.cold_full == true', cold_build[1])
        required = (WORKFLOWS / 'ci-qualification.yml').read_text()
        pr_cold_build = re.search(r'(?m)^      cold-build: (.*)$', block(required, 'gate', 2))
        self.assertIsNotNone(pr_cold_build)
        self.assertIn('false == true', pr_cold_build[1])

    def test_pr_qualification_cannot_request_write_permissions(self):
        required = (WORKFLOWS / 'ci-qualification.yml').read_text()
        self.assertNotRegex(required, r'(?m)^ +[\w-]+: write(?:\s|$)')
        pr = block(required, 'gate', 2)
        self.assertNotIn('cache-replace: true', pr)
        self.assertNotIn('cold-cache-clear:', required)
        self.assertNotIn('cache-prune:', required)

    def test_required_job_evaluates_failed_skipped_and_cancelled_dependencies(self):
        required = (WORKFLOWS / 'ci-qualification.yml').read_text()
        aggregate = block(required, 'web-first', 2)
        self.assertRegex(aggregate, r'(?m)^    name: web-first aggregate$')
        self.assertRegex(aggregate, r'(?m)^    if: \$\{\{ !cancelled\(\) \}\}$')
        self.assertIn('steps.live-pr.outcome', aggregate)
        self.assertIn('git show -s --format=%P HEAD', aggregate)
        self.assertIn('.state == "open" and .draft == false and .base.sha == $base and .head.sha == $head', aggregate)
        self.assertIn('fetch-depth: 2', aggregate)
        self.assertIn('run: python3 scripts/ci-web-first-aggregate.py', aggregate)
        self.assertIn('run: python3 scripts/ci-generate-pr-workflow.py --check', aggregate)
        subprocess.run([sys.executable, str(WORKFLOWS.parents[1] /
                       'scripts/ci-generate-pr-workflow.py'), '--check'], check=True)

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
