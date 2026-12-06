"""A private, loopback-only image fixture. Each HTTP exchange gets a sequence number."""
import base64
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import threading
from urllib.parse import parse_qs, urlsplit

from runtime import append, now

PNG = base64.b64decode('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=')


class Provider(ThreadingHTTPServer):
    def __init__(self, path, *, async_cents=1, pause=False, fail=False):
        super().__init__(('127.0.0.1', 0), Handler)
        self.path = path
        self.async_cents = async_cents
        self.release = threading.Event()
        self.billed = threading.Event()
        if not pause:
            self.release.set()
        self.fail = fail
        self.sequence = 0
        self.lock = threading.Lock()
        self.jobs = {}

    def record(self, **fields):
        with self.lock:
            self.sequence += 1
            append(self.path, dict(seq=self.sequence, at=now(), **fields))


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def send_error(self, code, message=None, explain=None):
        self.server.record(method=self.command, path=self.path, status=code, job=None,
                           cents=None, request=None)
        super().send_error(code, message, explain)

    def reply(self, status, data, *, job=None, cents=None, request=None, delay=False):
        image = isinstance(data, bytes)
        payload = data if image else json.dumps(data).encode()
        self.server.record(method=self.command, path=self.path, status=status, job=job,
                           cents=cents, request=request)
        if delay:
            self.server.billed.set()
            if not self.server.release.wait(55):
                return
        self.send_response(status)
        self.send_header('Content-Type', 'image/png' if image else 'application/json')
        if job:
            self.send_header('x-request-id', job)
        self.send_header('Content-Length', str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def do_POST(self):
        try:
            length = int(self.headers.get('Content-Length', '0'))
            if not 0 < length <= 65536:
                return self.reply(400, {})
            body = json.loads(self.rfile.read(length))
        except (ValueError, UnicodeDecodeError):
            return self.reply(400, {})
        sync = self.path == '/v1beta/interactions'
        if not sync and self.path != '/v1/image-v1':
            return self.reply(404, {}, request=body)
        if self.server.fail:
            return self.reply(429, {}, request=body)
        try:
            label = body['input'][0]['text'] if sync else body['prompt']
            job = 'mock-' + label
            if sync:
                cents = {'1K': 1, '2K': 3}[body['response_format']['image_size']]
        except (KeyError, IndexError, TypeError):
            return self.reply(400, {}, request=body)
        if sync:
            return self.reply(200, {'id': job, 'steps': [{'type': 'model_output', 'content': [
                {'type': 'image', 'mime_type': 'image/png', 'data': base64.b64encode(PNG).decode()}]}]},
                job=job, cents=cents, request=body)
        self.server.jobs[job] = self.server.async_cents
        return self.reply(200, {'id': job, 'polling_url': 'https://api.eu.async-image.test/v1/get_result?id=' + job},
                          job=job, request=body)

    def do_GET(self):
        url = urlsplit(self.path)
        job = parse_qs(url.query).get('id', [None])[0]
        if url.path == '/v1/get_result' and job in self.server.jobs:
            cents = self.server.jobs[job]
            return self.reply(200, {'id': job, 'status': 'ready', 'cost': cents, 'result': {
                'sample': 'https://delivery.eu1.async-image.test/' + job + '.png'}},
                job=job, cents=cents, delay=True)
        job = url.path[1:-4]
        if url.path.endswith('.png') and job in self.server.jobs:
            return self.reply(200, PNG, job=job)
        self.reply(404, {})
