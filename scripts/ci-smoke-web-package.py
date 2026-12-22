#!/usr/bin/env python3
"""Check the actual release ZIP, then boot its extracted site in hosted Chrome."""
from functools import partial
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path, PurePosixPath
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
from urllib.error import HTTPError, URLError
from urllib.parse import urlsplit
from urllib.request import Request, urlopen
from zipfile import ZipFile

PREFIX = '/ci/qualification/editor/'
NOTICES = ('README.md', 'LICENSE', 'LICENSE-MIT', 'LICENSE-APACHE',
           'COPYRIGHT', 'NOTICE', 'ATTRIBUTION.md', 'ASSETS.md')


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def unpack(package, site, editor, fonts):
    with ZipFile(package) as archive:
        files = [p for p in archive.namelist() if not p.endswith('/')]
        root = PurePosixPath(files[0]).parts[0] if files else ''
        require(root.startswith(f'{editor}-web-'), 'missing package root')
        require(len(set(files)) == len(files), 'duplicate ZIP members')
        for member in files:
            path = PurePosixPath(member)
            require(not path.is_absolute() and path.parts[0] == root and
                    len(path.parts) > 1 and '..' not in path.parts and '\\' not in member,
                    f'unsafe or unexpected package member: {member}')
            output = site.joinpath(*path.parts[1:])
            output.parent.mkdir(parents=True, exist_ok=True)
            with archive.open(member) as src, output.open('xb') as dst:
                shutil.copyfileobj(src, dst)
    require((site / 'index.html').is_file(), 'missing package index')
    excluded = 'ASSETS.md' if editor == 'photocraft' else 'ATTRIBUTION.md'
    notices = [Path(name) for name in NOTICES if name != excluded and Path(name).is_file()]
    if editor == 'vectorcraft':
        notices.extend(p for p in Path('licenses').rglob('*') if p.is_file())
    require(bool(notices), 'no source notices found')
    for source in notices:
        require((site / source).read_bytes() == source.read_bytes(), f'notice mismatch: {source}')
    print(f'Verified {len(files)} ZIP members and {len(notices)} source notices', flush=True)
    if editor == 'photocraft':
        manifest = Path('fonts/manifest.txt')
        expected = (fonts / manifest).read_bytes()
        require((site / manifest).read_bytes() == expected, 'served font manifest differs from pin')
        entries = {str(manifest)}
        for line in expected.decode().splitlines():
            if line.strip() and not line.lstrip().startswith('#'):
                fields = line.split(' | ')
                entries.add(fields[2])
                if len(fields) > 5 and fields[5]:
                    entries.add(fields[5])
        require(len(entries) > 1, 'served font manifest lists no assets')
        for path in sorted(entries):
            require((site / path).read_bytes() == (fonts / path).read_bytes(), f'font bytes differ: {path}')
        print(f'Verified {len(entries)} pinned served font assets, licenses and manifest', flush=True)


class Handler(SimpleHTTPRequestHandler):
    extensions_map = {**SimpleHTTPRequestHandler.extensions_map, '.wasm': 'application/wasm'}


def webdriver(url, method='GET', data=None):
    payload = None if data is None else json.dumps(data).encode()
    req = Request(url, data=payload, method=method, headers={'Content-Type': 'application/json'})
    try:
        with urlopen(req, timeout=30) as response:
            return json.load(response)['value']
    except HTTPError as exc:
        raise RuntimeError(f'ChromeDriver HTTP {exc.code}: {exc.read(4000).decode(errors="replace")}') from exc


def boot(base_url, editor):
    # The stock hosted image supplies matching Chrome and ChromeDriver. Bind the
    # driver and server to loopback, and use the actual app's WebGL2 fallback.
    driver = os.environ.get('CHROMEWEBDRIVER')
    binary = Path(driver) / 'chromedriver' if driver else shutil.which('chromedriver')
    require(binary is not None, 'hosted chromedriver missing')
    with socket.socket() as port:
        port.bind(('127.0.0.1', 0))
        driver_port = port.getsockname()[1]
    service = f'http://127.0.0.1:{driver_port}'
    process = subprocess.Popen([str(binary), f'--port={driver_port}', '--allowed-ips=127.0.0.1'])
    session = None
    try:
        for _ in range(50):
            try:
                if webdriver(service + '/status').get('ready'):
                    break
            except URLError:
                pass
            time.sleep(.2)
        else:
            raise RuntimeError('ChromeDriver did not start')
        result = webdriver(service + '/session', 'POST', {'capabilities': {'alwaysMatch': {
            'browserName': 'chrome', 'pageLoadStrategy': 'eager',
            'goog:chromeOptions': {'args': ['--headless=new', '--no-sandbox', '--disable-dev-shm-usage',
                                           '--window-size=1280,900', '--use-angle=swiftshader',
                                           '--enable-unsafe-swiftshader']},
        }}})
        session = f'{service}/session/{result["sessionId"]}'
        webdriver(session + '/url', 'POST', {'url': base_url + PREFIX + '?webgl'})
        start = time.monotonic()
        status = {}
        while time.monotonic() - start < 150:
            status = webdriver(session + '/execute/sync', 'POST', {'args': [editor], 'script': '''
                const editor = arguments[0];
                const canvas = document.getElementById(editor + '_canvas');
                return {loading: document.getElementById(editor + '_loading')?.innerText ?? null,
                        canvas: canvas && [canvas.width, canvas.height],
                        requests: performance.getEntriesByType('resource').map(r => r.name)};
            '''})
            if status['loading'] is None and status['canvas'] and min(status['canvas']) > 0:
                break
            if status['loading'] and 'failed to start' in status['loading'].lower():
                raise RuntimeError(status['loading'])
            time.sleep(.5)
        else:
            raise RuntimeError(f'Packaged app did not reach its startup-complete marker: {status}')
        fetched = [urlsplit(url) for url in status['requests'] if url.startswith(base_url + '/')]
        require(all(url.path.startswith(PREFIX) for url in fetched), 'application requested a root-relative resource')
        require(any(url.path.endswith('.wasm') for url in fetched), 'browser fetched no packaged WASM')
        if editor == 'photocraft':
            require(any('.part-' in url.path for url in fetched), 'browser fetched no Photo application parts')
        print(f'Chrome {result["capabilities"]["browserVersion"]} WebGL2 software startup: '
              f'{time.monotonic() - start:.1f} seconds, {len(fetched)} subpath resources, canvas {status["canvas"]}')
    finally:
        try:
            if session:
                webdriver(session, 'DELETE')
        finally:
            process.terminate()
            process.wait(timeout=15)


def main():
    package, editor, fonts = sys.argv[1:]
    with tempfile.TemporaryDirectory(prefix='ci-web-smoke-') as temp:
        site = Path(temp) / PREFIX.strip('/')
        unpack(Path(package), site, editor, Path(fonts))
        with ThreadingHTTPServer(('127.0.0.1', 0), partial(Handler, directory=temp)) as server:
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            thread.start()
            try:
                boot(f'http://127.0.0.1:{server.server_port}', editor)
            finally:
                server.shutdown()
                thread.join()


if __name__ == '__main__':
    main()
