#!/usr/bin/env python3
import runpy
import signal
import sys
import unittest
from pathlib import Path

helpers = runpy.run_path(str(Path(__file__).with_name('ci-fast-feedback.py')))
plan = helpers['plan']
run_bounded = helpers['run_bounded']


class FastFeedback(unittest.TestCase):
    def test_ci_changes_lint_without_claiming_a_product_build(self):
        self.assertEqual(plan({(b'M', b'.github/workflows/ci.yml')}, 'full'),
                         (True, False, '', False))

    def test_native_allowlist_runs_only_a_localized_supported_package(self):
        cases = (('geom', 'photocraft-geom'), ('apischema', 'vectorcraft-apischema'))
        for crate, package in cases:
            src = f'crates/{crate}/src/lib.rs'.encode()
            self.assertEqual(plan({(b'M', src)}, 'native'), (False, False, package, False))
            self.assertEqual(plan({(b'M', src), (b'M', b'Cargo.lock')}, 'full'),
                             (False, False, '', False))
        self.assertEqual(plan({(b'M', b'crates/engine/src/lib.rs')}, 'native'),
                         (False, False, '', False))

    def test_web_runs_static_and_type_checks_only_when_localized(self):
        web = b'apps/vectorcraft-web/src/api.rs'
        self.assertEqual(plan({(b'M', web)}, 'web'), (False, True, 'vectorcraft-web', True))
        self.assertEqual(plan({(b'D', web)}, 'web'), (False, True, '', False))
        self.assertEqual(plan({(b'M', web), (b'M', b'Cargo.toml')}, 'web'),
                         (False, True, '', False))

    def test_deadline_is_not_a_spawned_process_failure(self):
        self.assertIsNone(run_bounded([sys.executable, '-c', 'import time; time.sleep(5)'], .2))
        self.assertEqual(run_bounded([sys.executable, '-c', 'raise SystemExit(124)'], 5), 124)
        self.assertEqual(run_bounded([sys.executable, '-c',
                         'import os, signal; os.kill(os.getpid(), signal.SIGKILL)'], 5), -signal.SIGKILL)

    def test_manual_dispatch_is_not_a_product_build(self):
        self.assertEqual(plan(set(), 'full'), (True, False, '', False))


if __name__ == '__main__':
    unittest.main(verbosity=2)
