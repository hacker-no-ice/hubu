"""A private, loopback-only image fixture. Each HTTP exchange gets a sequence number."""
import base64
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import threading
from urllib.parse import parse_qs, urlsplit

from runtime import append, now

PNG = base64.b64decode('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=')


class Provider(ThreadingHTTPServer):
    def __init__(self, path, *, billing_multiplier=1, pause=False, fail=False):
        if type(billing_multiplier) is not int or billing_multiplier < 1:
            raise ValueError('billing_multiplier must be a positive whole number')
        super().__init__(('127.0.0.1', 0), Handler)
        self.path = path
        self.billing_multiplier = billing_multiplier
        self.release = threading.Event()
        self.billed = threading.Event()
        if not pause:
            self.release.set()
        self.fail = fail
        self.sequence = 0
        self.lock = threading.Lock()
        self.jobs = {}

    def bill(self, quoted_cents):
        return dict(quoted_cents=quoted_cents, billing_multiplier=self.billing_multiplier,
                    cents=quoted_cents * self.billing_multiplier)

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

    def reply(self, status, data, *, job=None, bill=None, request=None, delay=False):
        image = isinstance(data, bytes)
        payload = data if image else json.dumps(data).encode()
        self.server.record(method=self.command, path=self.path, status=status, job=job,
                           request=request, **(bill or {'cents': None}))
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
                quoted_cents = {'1K': 1, '2K': 3}[body['response_format']['image_size']]
            else:
                quoted_cents = 1  # The async fixture pack quotes one cent per image.
        except (KeyError, IndexError, TypeError):
            return self.reply(400, {}, request=body)
        bill = self.server.bill(quoted_cents)
        if sync:
            return self.reply(200, {'id': job, 'steps': [{'type': 'model_output', 'content': [
                {'type': 'image', 'mime_type': 'image/png', 'data': base64.b64encode(PNG).decode()}]}]},
                job=job, bill=bill, request=body)
        self.server.jobs[job] = bill
        return self.reply(200, {'id': job, 'polling_url': 'https://api.eu.async-image.test/v1/get_result?id=' + job},
                          job=job, request=body)

    def do_GET(self):
        url = urlsplit(self.path)
        job = parse_qs(url.query).get('id', [None])[0]
        if url.path == '/v1/get_result' and job in self.server.jobs:
            bill = self.server.jobs[job]
            return self.reply(200, {'id': job, 'status': 'ready', 'cost': bill['cents'], 'result': {
                'sample': 'https://delivery.eu1.async-image.test/' + job + '.png'}},
                job=job, bill=bill, delay=True)
        job = url.path[1:-4]
        if url.path.endswith('.png') and job in self.server.jobs:
            return self.reply(200, PNG, job=job)
        self.reply(404, {})
