"""Start a fresh Temporal dev service, Gongbu worker/HTTP API and mock for one kit."""
from contextlib import contextmanager, ExitStack
import json
from pathlib import Path
import secrets
import shutil
import socket
import subprocess
import threading
import time
import urllib.error
import urllib.request

from mock_provider import Provider
from runtime import append, now, redact, save


def port():
    with socket.socket() as listener:
        listener.bind(('127.0.0.1', 0))
        return listener.getsockname()[1]


def wait_ready(child, probe):
    deadline = time.monotonic() + 45
    while time.monotonic() < deadline:
        if child.poll() is not None:
            raise RuntimeError(f'{Path(child.args[0]).name} exited {child.returncode} during startup')
        try:
            if probe():
                return
        except (OSError, urllib.error.URLError):
            pass
        time.sleep(0.1)
    raise TimeoutError(f'{Path(child.args[0]).name} readiness timed out')


def start(resources, rt, args, name):
    log = resources.enter_context((rt.output / (name + '.log')).open('w'))
    command = list(map(str, args))
    options = dict(cwd=rt.private, env=rt.environment(), stdout=log, stderr=subprocess.STDOUT)
    if name == 'gongbu' and rt.bootstrap:
        child = rt.bootstrap.start(command, gongbu=True, **options)
    else:
        child = subprocess.Popen(command, **options)

    def stop():
        if child.poll() is None:
            child.terminate()
            try:
                child.wait(timeout=5)
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait()
    resources.callback(stop)
    return child


class Gongbu:
    def __init__(self, rt, listen, token, service):
        self.service = service
        self.rt = rt
        self.url = f'http://127.0.0.1:{listen}'
        self.token = token

    def request(self, route, body=None):
        data = None if body is None else json.dumps(body).encode()
        req = urllib.request.Request(self.url + route, data, {
            'Authorization': 'Bearer ' + self.token, 'Content-Type': 'application/json'})
        with urllib.request.urlopen(req, timeout=15) as response:
            return json.load(response)

    def submission(self, authorization, label, *, asynchronous=False, size='1k'):
        model = 'image-v1' if asynchronous else 'inline-image-v1'
        inputs = {'prompt': label}
        if not asynchronous:
            inputs['image_size'] = size
        return dict(schema_version=2, spend_auth_token_id=authorization['body']['auth_token_id'],
                    input=inputs, input_schema_version=1, target_id=self.targets[model])

    def submit(self, authorization, label, *, asynchronous=False, size='1k'):
        body = self.submission(authorization, label, asynchronous=asynchronous, size=size)
        admitted = self.request('/v2/executions', body)
        append(self.rt.output / 'gongbu.jsonl', dict(at=now(), label=label, input=redact(body),
               decision_id=authorization['body']['decision_id'], admission=redact(admitted)))
        return admitted['execution_id']

    def finish(self, execution_id):
        deadline = time.monotonic() + 90
        while time.monotonic() < deadline:
            row = self.request('/v1/executions/' + execution_id)
            if row['status'] in ('succeeded', 'failed', 'released', 'reconciliation_required'):
                append(self.rt.output / 'gongbu.jsonl', dict(at=now(), terminal=redact(row)))
                return row
            time.sleep(0.1)
        raise TimeoutError(f'Gongbu execution {execution_id} did not finish')


@contextmanager
def stack(rt, *, billing_multiplier=1, pause=False):
    with ExitStack() as resources:
        mock = resources.enter_context(Provider(rt.output / 'provider.jsonl', billing_multiplier=billing_multiplier, pause=pause))
        thread = threading.Thread(target=mock.serve_forever, daemon=True)
        thread.start()
        resources.callback(thread.join)
        resources.callback(mock.shutdown)
        resources.callback(mock.release.set)
        rpc = port()
        temporal = shutil.which('temporal')
        if not temporal:
            raise RuntimeError('Install the Temporal CLI with brew install temporal')
        child = start(resources, rt, [temporal, 'server', 'start-dev', '--ip', '127.0.0.1', '--port',
                      rpc, '--headless', '--db-filename', rt.private / 'temporal.sqlite'], 'temporal')

        def listening():
            with socket.create_connection(('127.0.0.1', rpc), timeout=0.3):
                return True
        wait_ready(child, listening)
        listen = port()
        token = secrets.token_urlsafe(32)
        (rt.private / 'gongbu.token').write_text(token)
        binary = Path(rt.context['binary_directory']) / 'examples/gongbu-proof'
        service = start(resources, rt, [binary, rt.private, listen, rpc, rt.url.rsplit(':', 1)[1],
                                        mock.server_port], 'gongbu')
        api = Gongbu(rt, listen, token, service)
        wait_ready(service, lambda: api.request('/readyz'))
        catalog = api.request('/v2/execution-targets')
        save(rt.output / 'targets.json', catalog)
        api.targets = {target['model']: target['target_id'] for target in catalog['targets']}
        try:
            yield api, mock
        finally:
            # Close the capture after the sender and mock have stopped.
            resources.close()
            append(rt.output / 'provider.jsonl', dict(event='closed', requests=mock.sequence, at=now()))
