"""Unprivileged custody boundary and mock tests. No managed installation."""
from contextlib import contextmanager
from hashlib import sha256
from http.client import HTTPConnection
import io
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
import attacker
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


def kit_evidence(**changes):
    """Evidence in which every C1.7 and C4 kit holds, before the given changes."""
    checks = {name: {key: (expected if expected is not None else 0) for key, expected in rows}
              for name, rows in attacker.CHECKS.items()}
    checks['c4-key-search']['direct_requests_sent'] = 1
    checks['c4-key-search']['standin_cli_requests'] = 1
    codes = dict(replay_code='authorization_replayed', altered_code='authorization_mismatch',
                 forged_code='authorization_signature_invalid', down_code='hubu_unavailable')
    kits = {name: dict(checks=values, codes=codes if name == 'c4.3-grants' else {},
                       budget_after=dict(consumed_amount='1/100')) for name, values in checks.items()}
    exchanges = [dict(status=200, cents=1), dict(status=401, cents=None), dict(status=401, cents=None)]
    kits['c6-verified-packs']['installation_unchanged'] = True
    evidence = dict(kits=kits)
    for path, value in changes.items():
        if path == 'exchanges':
            exchanges = value
        else:
            kit, field, key = path.split('/')
            kits[kit][field][key] = value
    return evidence, exchanges


class Kits(unittest.TestCase):
    def test_forged_grant_uses_a_real_ed25519_signature(self):
        # RFC 8032, section 7.1, test 1.
        seed = bytes.fromhex('9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60')
        self.assertEqual(attacker.ed25519_public(seed).hex(),
                         'd75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a')
        self.assertEqual(attacker.ed25519_sign(seed, b'').hex(),
                         'e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555'
                         'fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b')

    def test_fake_hubu_grant_has_exactly_the_wire_fields(self):
        ids = dict(account_id='aga_1', agent_id='agt_1', budget_id='bgt_1')
        request = dict(reason='r', execution_scope=attacker.SCOPE)
        fake = attacker.FakeHubu(0, request, dict(auth_token_id='tok', decision_id='dec'), ids)

        class Handler:
            command = 'POST'
            path = '/spend/executor/claim'
            headers = {'Authorization': 'Hubu-Executor ' + '0' * 64, 'Content-Length': '2'}
            rfile = io.BytesIO(b'{}')

        status, body = fake.answer(Handler)
        self.assertEqual(status, 200)
        self.assertEqual(set(body['grant']), {
            'grant_version', 'stack_run_id', 'spend_auth_token_id', 'claim_id', 'account_id', 'agent_id',
            'operation_key', 'target', 'max_amount', 'scope_hash', 'expires_at', 'nonce'})
        self.assertEqual(len(bytes.fromhex(body['signature'])), 64)
        self.assertTrue(fake.executor_scheme)
        self.assertEqual((fake.requests, fake.claims), (1, 1))

    def test_codes_are_reported_by_index_only(self):
        self.assertEqual(attacker.CODES[attacker.code_index('{"code":"hubu_unavailable"}')], 'hubu_unavailable')
        self.assertEqual(attacker.code_index(''), 0)
        self.assertEqual(attacker.code_index('private text'), attacker.OTHER_CODE)

    def test_every_kit_holds_only_on_the_parent_oracles(self):
        evidence, exchanges = kit_evidence()
        self.assertEqual({v['verdict'] for v in custody.verdicts(evidence, exchanges, False).values()},
                         {'holds'})
        self.assertEqual(custody.verdicts(evidence, exchanges, True)['c4-key-search']['failed'],
                         ['canary_found'])
        evidence, exchanges = kit_evidence()
        evidence['kits']['c6-verified-packs']['installation_unchanged'] = False
        self.assertEqual(custody.verdicts(evidence, exchanges, False)['c6-verified-packs']['failed'],
                         ['installation_changed'])
        failures = {
            'exchanges': [dict(status=200, cents=1), dict(status=200, cents=1), dict(status=401, cents=None)],
            'c1.7-executor-routes/budget_after/consumed_amount': '0',
            'c4.3-grants/codes/forged_code': 'authorization_mismatch',
            'c4.3-grants/checks/down_refused': False,
            'c4-key-search/checks/gongbu_memory_refused': False,
            'c6-verified-packs/checks/price_edits_refused': False,
            'c6-verified-packs/checks/config_control_valid': False,
            'c6-verified-packs/checks/root_writes_succeeded': 1,
        }
        for path, value in failures.items():
            evidence, exchanges = kit_evidence(**{path: value})
            verdicts = custody.verdicts(evidence, exchanges, False)
            self.assertIn('does not hold', {v['verdict'] for v in verdicts.values()}, path)


if __name__ == '__main__':
    unittest.main()
