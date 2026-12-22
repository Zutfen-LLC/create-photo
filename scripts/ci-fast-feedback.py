#!/usr/bin/env python3
"""Choose small informational checks; never produce merge-qualification evidence."""
from contextlib import suppress
import os
from html.parser import HTMLParser
from pathlib import Path
import runpy
import signal
import subprocess
import sys
import tomllib

scope = runpy.run_path(str(Path(__file__).with_name('ci-change-scope.py')))
NATIVE = {
    b'geom': 'photocraft-geom',
    b'apischema': 'vectorcraft-apischema',
}
WEB = {
    b'apps/photocraft-web/': 'photocraft-web',
    b'apps/photocraft-web-boot/': 'photocraft-web-boot',
    b'apps/vectorcraft-web/': 'vectorcraft-web',
    b'apps/vectorcraft-plugin-worker/': 'vectorcraft-plugin-worker',
}


def plan(changes, classification):
    paths = {path for _, path in changes}
    ci = not paths or any(p.startswith((b'.github/', b'scripts/')) for p in paths)
    browsers = {package for prefix, package in WEB.items() if any(p.startswith(prefix) for p in paths)}
    web_files = bool(browsers) or any(p.startswith(b'packaging/web/') for p in paths)
    native = ''
    if classification == 'native':
        native = NATIVE.get(next(iter(paths)).split(b'/')[1], '')
    # Do not claim a narrow Rust target for mixed, shared, deleted, or new inputs.
    web = ''
    if len(browsers) == 1 and all(status == b'M' and path.endswith(b'.rs') and
                                any(path.startswith(prefix + b'src/') for prefix in WEB)
                                for status, path in changes):
        web = browsers.pop()
    return ci, web_files, native or web, bool(web)


class SubpathHTML(HTMLParser):
    def handle_starttag(self, tag, attrs):
        assert tag != 'base', 'base element changes all generated relative asset URLs'
        for key, value in attrs:
            if key in {'src', 'href'} and value is not None:
                assert not value.strip().startswith(('/', '\\')), f'non-relative {key}={value!r}'


def web_configuration():
    subprocess.run(['bash', '-n', 'packaging/web/package.sh'], check=True, timeout=15)
    subprocess.run(['bash', '-n', 'packaging/env.sh'], check=True, timeout=15)
    for prefix in WEB:
        app = Path(os.fsdecode(prefix))
        entry = app / 'index.html'
        if not entry.is_file():
            continue  # The worker is not a standalone Trunk app.
        with (app / 'Trunk.toml').open('rb') as config:
            assert tomllib.load(config)['build']['public_url'] == './', app
        SubpathHTML().feed(entry.read_text())
        print(f'Checked shell syntax and relative browser entry configuration: {app}')


def run_bounded(command, seconds):
    with subprocess.Popen(command, start_new_session=True) as child:
        try:
            return child.wait(timeout=seconds)
        except subprocess.TimeoutExpired:
            with suppress(ProcessLookupError):
                os.killpg(child.pid, signal.SIGTERM)
            try:
                child.wait(timeout=10)
            except subprocess.TimeoutExpired:
                pass
            finally:
                with suppress(ProcessLookupError):
                    os.killpg(child.pid, signal.SIGKILL)
                child.wait()
    return None


def run_rust():
    package, toolchain = (os.environ[key] for key in ('PACKAGE', 'TOOLCHAIN'))
    cargo = ['cargo', f'+{toolchain}']
    if os.environ['WASM'] == 'true':
        command = ['bash', '-ec',
                   'rustup target add --toolchain "$TOOLCHAIN" wasm32-unknown-unknown; exec "$@"',
                   'rustup-then-check', *cargo, 'check', '--locked', '-p', package,
                   '--target', 'wasm32-unknown-unknown']
    else:
        command = [*cargo, 'test', '--locked', '-p', package, '--lib']
    status = run_bounded(command, 150)
    if status is None:
        print(f'::warning::{package} exceeded the fast budget; compilation/tests deferred to ready CI')
        with open(os.environ['GITHUB_STEP_SUMMARY'], 'a') as out:
            print(f'- {package}: did not complete within 150s; deferred to ready CI.', file=out)
        return 0
    return status if status >= 0 else 128 - status


def main():
    classification = os.environ['SCOPE']
    if os.environ['GITHUB_EVENT_NAME'] == 'pull_request':
        base, head = (os.environ[name] for name in ('EVENT_BASE', 'EVENT_HEAD'))
        streams = scope['pr_streams'](base, head)
        if scope['classify'](*streams) != classification:
            raise SystemExit('draft PR scope disagrees with the exact checked-out integration')
        changes = {change for raw in streams for change in scope['records'](raw)}
    else:
        # A manual dispatch supplies no PR comparison, so run workflow lint but
        # do not guess which native or web feature can qualify this revision.
        changes = set()
    ci, web_files, package, wasm = plan(changes, classification)
    if web_files:
        web_configuration()
    with open(os.environ['GITHUB_OUTPUT'], 'a') as out:
        print(f'lint={str(ci).lower()}\npackage={package}\nwasm={str(wasm).lower()}', file=out)
    report = [f'Informational scope: {classification}',
              'Optimized package, full native/WASM, corpus and governance remain separate.']
    if not package and classification in ('native', 'web', 'full'):
        report.append('No safe bounded Rust target for these inputs; compile/test qualification deferred.')
    print('\n'.join(report))
    with open(os.environ['GITHUB_STEP_SUMMARY'], 'a') as out:
        print('\n\n'.join(report), file=out)


if __name__ == '__main__':
    if sys.argv[1:] == ['rust']:
        sys.exit(run_rust())
    main()
