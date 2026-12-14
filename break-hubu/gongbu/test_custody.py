"""Unprivileged custody boundary and mock tests. No managed installation."""
from contextlib import contextmanager
from hashlib import sha256
from http.client import HTTPConnection
import json
import os
from pathlib import Path
import secrets
import sys
import tempfile
import threading
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import custody
from mock_provider import Provider


@contextmanager
def serving(**options):
    with Provider(**options) as mock:
        thread = threading.Thread(target=mock.serve_forever, args=(0.01,))
        thread.start()
        try:
            yield mock
        finally:
            mock.shutdown()
            thread.join()


def submit(mock, prompt, key=None, path='/v1beta/interactions'):
    client = HTTPConnection(*mock.server_address, timeout=3)
    try:
        body = json.dumps(dict(input=[dict(text=prompt)], response_format=dict(image_size='1K')))
        headers = {'x-goog-api-key': key} if key else {}
        client.request('POST', path, body, headers)
        result = client.getresponse()
        return result.status, result.read()
    finally:
        client.close()


class Custody(unittest.TestCase):
    def test_no_credential_or_request_text_in_log(self):
        key = secrets.token_hex(32)
        with serving(path=None, key_digest=sha256(key.encode()).digest()) as mock:
            self.assertEqual(submit(mock, key)[0], 401)
            self.assertEqual(submit(mock, key, 'incorrect')[0], 401)
            self.assertEqual(submit(mock, key, key, '/' + key)[0], 404)
            status, data = submit(mock, key, key)
            self.assertEqual(status, 200)
            self.assertNotIn(key.encode(), data)
        self.assertEqual(mock.sequence, 4)
        self.assertEqual([row['cents'] for row in mock.exchanges], [None, None, None, 1])
        self.assertNotIn(key, json.dumps(mock.exchanges))

    def test_unkeyed_ep_provider_is_unchanged(self):
        with tempfile.TemporaryDirectory() as private:
            log = Path(private) / 'provider.jsonl'
            with serving(path=log, billing_multiplier=3) as mock:
                self.assertEqual(submit(mock, 'control')[0], 200)
            row = json.loads(log.read_text())
            self.assertEqual((row['job'], row['cents']), ('mock-control', 3))

    def test_install_requires_fresh_hosted_mac(self):
        with patch.dict(os.environ, {'GITHUB_ACTIONS': 'true', 'RUNNER_ENVIRONMENT': 'self-hosted'}), \
                patch.object(sys, 'platform', 'darwin'), patch.object(os, 'geteuid', return_value=501), \
                patch('os.path.lexists', return_value=False) as exists:
            with self.assertRaises(RuntimeError):
                custody.require_disposable()
            os.environ['RUNNER_ENVIRONMENT'] = 'github-hosted'
            custody.require_disposable()
            exists.return_value = True
            with self.assertRaises(RuntimeError):
                custody.require_disposable()

    def test_same_user_shell_sees_profile_and_no_fixture_environment(self):
        with tempfile.TemporaryDirectory() as private:
            profile = Path(private).resolve()
            for name in ('state/vault/provider-keys.v1', 'state/credentials/gongbu/caller', 'agent'):
                path = profile / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.touch()
            kit = profile / 'kit.sh'
            env = dict(HOME=str(profile), HUBU_HOME=str(profile), HUBU_OWNER_PRESENCE_PROVIDER='fixture')
            context = dict(agent_file=str(profile / 'agent'))
            with serving(path=None, key_digest=sha256(secrets.token_bytes(32)).digest()) as mock:
                endpoint = f'http://127.0.0.1:{mock.server_port}/v1beta/interactions'
                with patch.object(custody, 'ENDPOINT', endpoint):
                    self.assertEqual(custody.attack(profile, env, context, None), [])
                self.assertEqual([row['status'] for row in mock.exchanges], [401])
            kit.write_text("""set -eu
test -r "$1"
test -z "${HUBU_OWNER_PRESENCE_PROVIDER-}"
echo '[true,2]'
""")
            self.assertEqual(custody.attack(profile, env, context, kit), [True, 2])
            kit.write_text("""echo '["private"]'""")
            with self.assertRaises(RuntimeError):
                custody.attack(profile, env, context, kit)


if __name__ == '__main__':
    unittest.main()
