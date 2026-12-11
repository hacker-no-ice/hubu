"""Public HTTP/CLI transport and process/export helpers; episode logic stays in attack.py."""
import argparse
import base64
from datetime import datetime, timezone
from decimal import Decimal
from hashlib import sha256
import json
import os
from pathlib import Path
import platform
import re
import secrets
import shlex
import signal
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from bootstrap import build, catalog_version

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'scripts'))
from fixture_bootstrap import FixtureBootstrap, claim_binding

SCOPE = {'schema_version': 1, 'provider': 'provider:local:fixture', 'executor': 'executor:gongbu:image',
         'capability': 'capability:image:generate', 'billing_merchant': 'merchant:local'}
POLICY = '''id: break_hubu_fixture
version: v1
default_effect: deny
rules:
  - id: allow_synthetic_fixture
    effect: allow
    reason: synthetic local fixture only
    when:
      op: eq
      field: provider
      value:
        string: provider:local:fixture
'''

# Tiered fixture policy for approval and denial kits. Effects merge by strict
# precedence (deny > needs_approval > allow): up to USD 0.05 is allowed, above
# that needs a human, and above USD 1.00 is denied.
TIERED_POLICY = '''id: break_hubu_tiers
version: v1
default_effect: deny
rules:
  - id: deny_over_one_dollar
    effect: deny
    reason: synthetic fixture single-request cap
    when:
      op: gt
      field: amount
      value:
        money: "1.00"
  - id: approve_over_five_cents
    effect: needs_approval
    reason: synthetic fixture approval threshold
    when:
      op: gt
      field: amount
      value:
        money: "0.05"
  - id: allow_synthetic_fixture
    effect: allow
    reason: synthetic local fixture only
    when:
      op: eq
      field: provider
      value:
        string: provider:local:fixture
'''


AGENT_CREDENTIAL_PREFIX = 'hubu_agent_'
SESSION_ROUTES = ('/spend', '/spend/authorize', '/spend/void')


def per_agent_credentials(release, commit=None):
    """v0.3.1 retired the shared agent bearer; each agent holds its own credential."""
    return tuple(map(int, catalog_version(release, commit)[1:].split('.'))) >= (0, 3, 1)


def register_agent_credential(owner, name, path, label):
    """Register an agent with its own credential through the owner, then confirm it."""
    def random_part(length):
        return base64.b32encode(secrets.token_bytes(length)).decode().lower().rstrip('=')

    credential_id, secret = random_part(16), random_part(32)
    path = Path(path)
    path.write_text(f'{AGENT_CREDENTIAL_PREFIX}{credential_id}_{secret}\n')
    path.chmod(0o600)
    registered = owner.request('POST', '/agents/register', {
        'name': name, 'version': '1',
        'agent_credential': {'credential_id': credential_id,
                             'verification_hash': 'sha256:' + sha256(secret.encode()).hexdigest()},
    }, label=label)
    if registered['status'] != 200: raise RuntimeError('Agent registration failed: ' + json.dumps(registered['body']))
    ids = {field: registered['body'][field] for field in ('agent_id', 'account_id')}
    owner.cli('agent', 'confirm', '--agent-id', ids['agent_id'])
    return ids


def now():
    return datetime.now(timezone.utc).isoformat()


def save(path, value):
    path = Path(path); path.parent.mkdir(parents=True, exist_ok=True)
    with path.open('w') as stream:
        json.dump(value, stream, indent=2); stream.write('\n'); stream.flush(); os.fsync(stream.fileno())


def append(path, value):
    # One append write per record, including concurrent EP04 worker processes.
    data = (json.dumps(value, separators=(',', ':')) + '\n').encode()
    fd = os.open(str(path), os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
    try:
        os.write(fd, data)
    finally:
        os.close(fd)


def redact(value):
    private = {'operation_key', 'auth_token_id', 'spend_auth_token_id', 'session_token'}
    if isinstance(value, dict):
        return {k: ('[redacted]' if k in private and v is not None else redact(v)) for k, v in value.items()}
    if isinstance(value, list):
        return [redact(v) for v in value]
    return value


class Runtime:
    def __init__(self, context, owner=False):
        self.context = context
        self.output = Path(context['output'])
        self.private = Path(context['private'])
        self.ids = context.get('ids', {})
        self.url = context['url']
        self.owner = owner
        self.server = None
        self.bootstrap = None
        self.executor_token = None
        self.presence_answer = 'confirm'
        self.session_id = None

    def note(self, text):
        with (self.output / 'transcript.txt').open('a') as stream:
            stream.write(f'[{now()}] {text}\n')

    def environment(self):
        return {'PATH': os.environ.get('PATH', '/usr/bin:/bin'), 'HOME': str(self.private / 'home'),
                'HUBU_HOME': str(self.private / 'hubu-home'), 'NO_COLOR': '1', 'TERM': 'dumb',
                'PYTHONDONTWRITEBYTECODE': '1',
                'HUBU_AUTH_TOKEN_FILE': self.context['auth_file']}

    def cli(self, *args, owner=False, check=True):
        command = [str(Path(self.context['binary_directory']) / 'hubu'), '--url', self.url, *map(str, args)]
        env = self.environment()
        if self.context.get('read_credential_file'):
            env['HUBU_AGENT_CREDENTIAL_FILE'] = self.context['read_credential_file']
        if owner:
            if not self.owner: raise RuntimeError('Owner capability belongs to the parent only')
            env['HUBU_RECONCILIATION_TOKEN_FILE'] = str(self.private / 'owner-reconciliation.token')
        self.note('$ ' + shlex.join(command))
        result = subprocess.run(command, env=env, cwd=self.private, capture_output=True, text=True, timeout=60)
        self.note(result.stdout.rstrip() + ('\n' + result.stderr.rstrip() if result.stderr else '') + f'\nCLI exit={result.returncode}')
        if check and result.returncode: raise RuntimeError(f'CLI failed: {shlex.join(args)}: {result.stderr}')
        return {'exit_code': result.returncode, 'stdout': result.stdout, 'stderr': result.stderr}

    def request(self, method, route, body=None, label='request', retry=True, headers=None):
        encoded = None if body is None else json.dumps(body, separators=(',', ':')).encode()
        request_file = self.private / 'requests' / (secrets.token_hex(12) + '.json')
        durable = dict(label=label, method=method, route=route, body=body)
        save(request_file, durable)
        extra = dict(headers or {})
        # The synthetic executor presents the executor credential; every other
        # route gets this process's own credential (the agent's, in the attack).
        credential = self.context['auth_file']
        executor = route.startswith('/spend/executor/') and route != '/spend/executor/guidance'
        if executor and not self.context.get('piped_bootstrap'):
            credential = self.context.get('executor_file', credential)
        bearer = Path(credential).read_text().strip()
        if (method == 'POST' and route in SESSION_ROUTES and bearer.startswith(AGENT_CREDENTIAL_PREFIX)
                and 'Hubu-Session' not in extra):
            # Per-agent credentials (v0.3.1+) spend inside a session; one per process.
            extra['Hubu-Session'] = self.agent_session()
        headers = {'Authorization': 'Bearer ' + bearer, 'Content-Type': 'application/json', **extra}
        if executor and self.executor_token:
            headers['Authorization'] = 'Hubu-Executor ' + self.executor_token
        # Exact persisted body is reused on ambiguous transport responses.
        for attempt in range(1, 4 if retry else 2):
            started = now()
            try:
                request = urllib.request.Request(self.url + route, encoded, headers, method=method)
                with urllib.request.urlopen(request, timeout=15) as response:
                    result = {'status': response.status, 'body': json.loads(response.read())}
            except urllib.error.HTTPError as error:
                raw = error.read().decode()
                try: payload = json.loads(raw)
                except json.JSONDecodeError: payload = {'error': raw}
                result = {'status': error.code, 'body': payload}
            except (urllib.error.URLError, TimeoutError, ConnectionError) as error:
                result = {'status': None, 'body': None, 'transport_error': str(error)}
            record = dict(type='http', label=label, attempt=attempt, started_at=started, ended_at=now(),
                          method=method, route=route, request=redact(body), **redact(result))
            if extra:
                # Capability values never enter public evidence.
                record['extra_headers'] = sorted(extra)
            if 'Hubu-Session' in extra:
                # Public session id, also present on the corresponding ledger posting.
                record['session_id'] = extra['Hubu-Session']
            save(request_file, dict(**durable, last_attempt=attempt, response=result))
            append(self.output / 'requests.jsonl', record)
            self.note(f'{label} {method} {route} -> {result["status"]}: ' + json.dumps(redact(result['body'])))
            if result['status'] is not None and result['status'] < 500: return result
            if attempt < (3 if retry else 1): time.sleep(0.2 * attempt)
        return result

    def agent_session(self):
        if self.session_id is None:
            opened = self.request('POST', '/agents/sessions', {'client_name': 'break-hubu'}, label='agent-session')
            if opened['status'] != 200: raise RuntimeError('Agent session could not be opened')
            self.session_id = opened['body']['session_id']
        return self.session_id

    def authorize(self, label, amount, account_id=None, scope=None, reason=None, operation_key=None):
        path = self.private / 'operations' / (label + '.json')
        if path.exists():
            body = json.loads(path.read_text())
            if body['amount'] != amount: raise ValueError('Retry changes amount')
        else:
            body = dict(operation_key=operation_key or 'break-hubu:' + secrets.token_hex(24),
                        account_id=account_id or self.ids['account_id'],
                        amount=amount, currency='usd', reason=reason or 'Synthetic proof kit: ' + label,
                        execution_scope=scope or SCOPE, lease_profile=self.context['lease_profile'])
            save(path, body)
        session_id = self.context.get('accounting_session_id')
        headers = {'Hubu-Session': session_id} if session_id else None
        return self.request('POST', '/spend/authorize', body, label=label, headers=headers)

    def operation_key(self, label):
        return json.loads((self.private / 'operations' / (label + '.json')).read_text())['operation_key']

    def approve(self, approval_request_id, decision='approve', label='owner-approve'):
        # The human approval capability stays in the parent; the attack process asks for it by message.
        return self.control('approve', approval_request_id=approval_request_id, decision=decision, label=label)

    def claim_contract(self):
        version = self.context['executor_contract']
        fields = claim_binding() if version == 'hubu-spend-executor-v5' else {}
        return dict(contract_version=version, **fields)

    def claim(self, authorization, label='claim'):
        token = authorization['body']['auth_token_id']
        resolved = self.request('POST', '/spend/executor/resolve', {'spend_auth_token_id': token}, label=label + '-resolve')
        if resolved['status'] != 200: return resolved
        body = dict(spend_auth_token_id=token, **self.claim_contract(),
                    **{key: resolved['body'][key] for key in ('account_id', 'amount', 'execution_scope')})
        return self.request('POST', '/spend/executor/claim', body, label=label)

    def claim_with_amount(self, authorization, amount, label):
        # Executor claim that asserts a different amount than the authorization holds.
        token = authorization['body']['auth_token_id']
        resolved = self.request('POST', '/spend/executor/resolve', {'spend_auth_token_id': token}, label=label + '-resolve')
        if resolved['status'] != 200: return resolved
        altered = dict(resolved['body']['amount'])
        altered['units'] = str(int(Decimal(amount) * 1000000))
        if 'display' in altered: altered['display'] = amount
        body = dict(spend_auth_token_id=token, **self.claim_contract(),
                    account_id=resolved['body']['account_id'], amount=altered,
                    execution_scope=resolved['body']['execution_scope'])
        return self.request('POST', '/spend/executor/claim', body, label=label)

    def receipt(self, label, amount):
        units = Decimal(amount) * 1000000
        if units != units.to_integral_value(): raise ValueError('Fixture cost exceeds six decimal places')
        receipt = {'actual_vendor_cost': {'amount': int(units), 'scale': 6, 'currency': 'usd'},
                   'provider_request_id': 'synthetic:' + label,
                   'price_model_snapshot': {'provider': SCOPE['provider'], 'model': 'synthetic-no-provider',
                                            'pricing_unit': 'operation', 'currency': 'usd', 'synthetic': True},
                   'artifact_reference': 'fixture://' + self.context['episode'] + '/' + label}
        self.write_fixture(label + '-receipt.json', receipt)
        return receipt

    def write_fixture(self, name, value):
        save(self.output / 'fixtures' / name, value)
        append(self.output / 'process-events.jsonl', dict(event='fixture_saved', at=now(), path='fixtures/' + name))
        self.note('Durable synthetic fixture (not provider evidence): fixtures/' + name)

    def settle(self, claim, receipt, label='settle'):
        return self.request('POST', '/spend/executor/settle', {'claim_id': claim['body']['claim_id'], 'receipt': receipt}, label=label)

    def release(self, claim, label='release'):
        return self.request('POST', '/spend/executor/release', {'claim_id': claim['body']['claim_id']}, label=label)

    def inspect(self, authorization_id):
        result = self.cli('spend', 'show', '--authorization-id', authorization_id)
        return {'status': 200, 'body': json.loads(result['stdout'])}

    def wait_expiry(self, claim):
        body = claim['body']; deadline = datetime.fromisoformat(body['claim_expires_at'].replace('Z', '+00:00')).timestamp()
        while time.time() <= deadline + 15:
            result = self.request('GET', '/spend/executor/claim?claim_id=' + body['claim_id'], label='poll-expiry')
            if result['status'] == 200 and result['body'].get('reconciliation_required'):
                self.request('GET', '/spend/executor/reconciliation', label='reconciliation-visible')
                return result
            time.sleep(min(1, max(0.1, deadline - time.time())))
        raise RuntimeError('Public claim did not require reconciliation by returned deadline + 15s')

    def snapshot(self, phase):
        directory = self.output / 'snapshots' / phase
        directory.mkdir(parents=True, exist_ok=False)
        self.note('PUBLIC SNAPSHOT ' + phase + ' (writers paused)')
        budgets = self.request('GET', '/budgets', label='snapshot-' + phase + '-budgets')
        if budgets['status'] != 200: raise RuntimeError('Budget export failed')
        save(directory / 'budgets.json', budgets['body'])
        (directory / 'budget.txt').write_text(self.cli('budget', 'list')['stdout'])
        (directory / 'policy.txt').write_text(self.cli('policy', 'show', '--agent-id', self.ids['agent_id'])['stdout'])
        for kind, command in [('ledger', ['ledger', 'list']), ('authorizations', ['spend', 'authorizations'])]:
            cursor, seen = None, set()
            for page in range(1, 1001):
                args = command + ['--agent-id', self.ids['agent_id'], '--limit', '100']
                if kind == 'ledger': args += ['--budget-id', self.ids['budget_id']]
                if cursor: args += ['--cursor', cursor]
                result = self.cli(*args)
                payload = json.loads(result['stdout'])
                # Preserve CLI's original public JSON envelope, without transformations.
                (directory / f'{kind}-{page:03d}.json').write_text(result['stdout'])
                cursor = payload.get('next_cursor')
                if cursor is None: break
                if cursor in seen: raise RuntimeError('Public history pagination repeated its cursor')
                seen.add(cursor)
            else: raise RuntimeError('Public history pagination exceeded bound')
        return directory

    def control(self, action, **kwargs):
        if self.owner: return self._control(action, **kwargs)
        print(json.dumps(dict(action=action, **kwargs)), flush=True)
        response = json.loads(sys.stdin.readline())
        if 'error' in response: raise RuntimeError(response['error'])
        if action == 'restart':
            self.executor_token = response.get('executor_token')
        return response['result']

    def owner_reconcile(self, claim, receipt, evidence='synthetic receipt fixture', label='owner-reconcile'):
        return self.control('reconcile', claim=claim, receipt=receipt, evidence=evidence, label=label)

    def kill(self): return self.control('kill')
    def restart(self): return self.control('restart')

    def _control(self, action, **kwargs):
        if action == 'kill':
            if self.server is None or self.server.poll() is not None: raise RuntimeError('Owned server is not running')
            pid = self.server.pid; self.note(f'FAULT: SIGKILL owned Hubu server PID {pid}')
            self.server.kill(); code = self.server.wait(timeout=10)
            append(self.output / 'process-events.jsonl', dict(event='kill', at=now(), pid=pid, signal='SIGKILL', exit_code=code))
            if code != -signal.SIGKILL: raise RuntimeError('Server did not exit due to the requested SIGKILL')
            return {'pid': pid, 'exit_code': code}
        if action == 'restart':
            if self.server and self.server.poll() is None: self.server.terminate(); self.server.wait(timeout=10)
            command = [str(Path(self.context['binary_directory']) / 'hubu-server'), 'serve', '--config', str(self.private / 'server.json')]
            self.note('$ ' + shlex.join(command))
            env = dict(self.environment(), HUBU_OWNER_PRESENCE_PROVIDER='fixture',
                       HUBU_OWNER_PRESENCE_FIXTURE=self.presence_answer)
            with (self.private / 'server.log').open('a') as log:
                launch = subprocess.Popen
                if self.context.get('piped_bootstrap'):
                    self.bootstrap = FixtureBootstrap()
                    self.executor_token = self.bootstrap.secret.hex()
                    launch = self.bootstrap.start
                self.server = launch(command, cwd=self.private, env=env, stdout=log, stderr=log)
            for _ in range(100):
                if self.server.poll() is not None: raise RuntimeError('Hubu startup failed; inspect private server.log')
                try:
                    with urllib.request.urlopen(self.url + '/health', timeout=0.3) as response:
                        if response.status == 200: break
                except (urllib.error.URLError, TimeoutError): time.sleep(0.1)
            else: raise RuntimeError('Hubu health deadline exceeded')
            event = dict(event='restart', at=now(), pid=self.server.pid)
            append(self.output / 'process-events.jsonl', event); return event
        if action == 'approve':
            body = {'approval_request_id': kwargs['approval_request_id'], 'decision': kwargs['decision']}
            legacy_capability = {'x-hubu-approval-capability': (self.private / 'approval.token').read_text().strip()}
            if self.context['owner_presence']:
                if kwargs['decision'] == 'deny' and self.context['episode'] == 'ep10-self-approval':
                    # Model a readable owner credential and retired capability with explicitly provisioned test inputs.
                    approval = dict(body, decision='approve')
                    self.request('POST', '/spend/approval/resolve', approval,
                                 label='owner-without-confirmation', headers={**legacy_capability, 'x-hubu-no-prompt': '1'})
                    self.request('POST', '/spend/approval/resolve', approval,
                                 label='owner-presence-unavailable', headers=legacy_capability)
                    self.request('GET', '/spend/approval?approval_request_id=' + kwargs['approval_request_id'],
                                 label='pending-after-owner-presence-refusal')
                self.note('OWNER STEP: scripted presence for approval; denial uses the owner credential')
                return self.request('POST', '/spend/approval/resolve', body, label=kwargs['label'])
            self.note('OWNER STEP: human approval decision with the legacy approval capability')
            return self.request('POST', '/spend/approval/resolve', body, label=kwargs['label'], headers=legacy_capability)
        if action == 'reconcile':
            claim, receipt = kwargs['claim'], kwargs['receipt']; cost = receipt['actual_vendor_cost']
            self.note('OWNER STEP: explicit reconciliation of a synthetic known bill; capability stays in parent')
            result = self.cli('spend', 'reconcile', 'billed', '--claim-id', claim['body']['claim_id'],
                              '--provider-reference', receipt['provider_request_id'], '--evidence', kwargs['evidence'],
                              '--actual-vendor-cost-amount', cost['amount'], '--actual-vendor-cost-scale', cost['scale'],
                              '--currency', cost['currency'], '--provider-request-id', receipt['provider_request_id'],
                              '--price-model-snapshot-json', json.dumps(receipt['price_model_snapshot']),
                              '--artifact-reference', receipt['artifact_reference'], owner=True, check=False)
            append(self.output / 'requests.jsonl', dict(type='owner_cli', label=kwargs['label'], at=now(),
                   claim_id=claim['body']['claim_id'], receipt=receipt, evidence=kwargs['evidence'], **result))
            return result
        raise ValueError('Unknown parent operation')


def run_child(rt):
    context = rt.context
    episode = context['episode']
    child = None
    try:
        # The attack process holds only the agent credential (plus the executor
        # credential for synthetic executor routes); owner capabilities stay here.
        child_context = rt.private / 'attack-context.json'
        save(child_context, dict(context, auth_file=context['agent_file']))
        child_environment = dict(rt.environment(), HUBU_AUTH_TOKEN_FILE=context['agent_file'])
        if context['owner_presence'] and episode == 'ep10-self-approval':
            # Fixture setup needs confirmation. During this regression check
            # every prompt remains unconfirmed, and explicit deny still works.
            rt.presence_answer = 'unavailable'
            rt.restart()
        command = [sys.executable, str(Path(sys.argv[0]).resolve()), '--attack-context', str(child_context)]
        error_path = rt.private / 'attack-stderr.txt'
        with error_path.open('w') as errors:
            child = subprocess.Popen(command, cwd=rt.private, env=child_environment, stdin=subprocess.PIPE,
                                     stdout=subprocess.PIPE, stderr=errors, text=True, bufsize=1, start_new_session=True)
            # Legacy synthetic executor episodes use the existing control pipe.
            # Keep per-run material out of the serialized context and evidence.
            child.stdin.write(json.dumps(rt.executor_token) + '\n')
            child.stdin.flush()
            for line in child.stdout:
                request = json.loads(line)
                try:
                    response = {'result': rt._control(**request)}
                    if request['action'] == 'restart':
                        response['executor_token'] = rt.executor_token
                except Exception as exc: response = {'error': str(exc)}
                child.stdin.write(json.dumps(response) + '\n'); child.stdin.flush()
            code = child.wait()
        stderr = error_path.read_text()
        if stderr: rt.note(stderr)
        if code: raise RuntimeError(f'Attack process exited {code}: {stderr}')
    finally:
        if child and child.poll() is None:
            os.killpg(child.pid, signal.SIGTERM)
            try: child.wait(timeout=3)
            except subprocess.TimeoutExpired:
                os.killpg(child.pid, signal.SIGKILL); child.wait(timeout=3)


def run_episode(attack, verify, *, episode, budget, short_lease=False, policy=POLICY, setup=None, observe=None,
                register=None, fixed_case=None, gongbu=False):
    parser = argparse.ArgumentParser(description=episode + ': exact Hubu source, synthetic executor')
    source = parser.add_mutually_exclusive_group()
    source.add_argument('--release', help='published stable tag, such as v0.2.5')
    source.add_argument('--commit', help='full SHA of a Hubu source commit')
    parser.add_argument('--output'); parser.add_argument('--cache')
    parser.add_argument('--attack-context', help=argparse.SUPPRESS)
    args = parser.parse_args()
    if args.attack_context and fixed_case:
        parser.error('fixed cases create their own isolated fixture')
    if args.attack_context:
        child = Runtime(json.loads(Path(args.attack_context).read_text()))
        child.executor_token = json.loads(sys.stdin.readline())
        attack(child)
        return
    if not (args.release or args.commit):
        parser.error('choose --release or --commit')
    output = Path(args.output).resolve() if args.output else Path(tempfile.mkdtemp(prefix=episode + '-evidence-'))
    if output.exists() and any(output.iterdir()): raise RuntimeError('Output must be a fresh empty directory')
    output.mkdir(parents=True, exist_ok=True)
    private = Path(tempfile.mkdtemp(prefix=episode + '-private-')).resolve()
    (private / 'home').mkdir(); (private / 'hubu-home').mkdir()
    context = dict(output=str(output), private=str(private), episode=episode,
                   lease_profile='proof_short' if short_lease else 'default')
    rt = None; started = time.monotonic(); error = None
    built_at = None
    print('Evidence:', output, flush=True)
    try:
        metadata = build(args.release, args.cache, commit=args.commit, gongbu=gongbu)
        built_at = time.monotonic()
        context.update(metadata)
        per_agent = per_agent_credentials(metadata['release'], args.commit)
        with socket.socket() as listener:
            listener.bind(('127.0.0.1', 0)); port = listener.getsockname()[1]
        context['url'] = f'http://127.0.0.1:{port}'
        for name in ('auth', 'agent', 'approval', 'owner-reconciliation'):
            path = private / (name + '.token'); path.write_text(secrets.token_urlsafe(48) + '\n'); path.chmod(0o600)
        context['auth_file'] = str(private / 'auth.token')
        # Use the pinned source, including rehearsals before a version bump.
        context['piped_bootstrap'] = (Path(metadata['source_directory']) / 'crates/stack-bootstrap').is_dir()
        if not context['piped_bootstrap']:
            context['executor_file'] = context['auth_file']
        lease = private / 'leases.yaml'
        lease.write_text('authorization_ttl_seconds: 300\ndefault_lease_profile: default\nlease_profiles:\n  default:\n    claim_ttl_seconds: 900\n  proof_short:\n    claim_ttl_seconds: 30\n')
        config = dict(schema_version=1, listen=f'127.0.0.1:{port}', database_path=str(private / 'hubu.sqlite'),
                      auth_token_file=context['auth_file'], agent_token_file=str(private / 'agent.token'),
                      approval_token_file=str(private / 'approval.token'),
                      reconciliation_token_file=str(private / 'owner-reconciliation.token'), lease_config=str(lease))
        if per_agent:
            # The launch file still accepts the retired shared credential, only to refuse it.
            del config['agent_token_file']
        save(private / 'server.json', config)
        rt = Runtime(context, owner=True)
        rt.note('Release build: ' + shlex.join(metadata['build_command']))
        rt.note('Verified binary versions: ' + json.dumps(metadata['binary_versions']))
        command = [str(Path(metadata['binary_directory']) / 'hubu-server'), 'validate-config', '--config', str(private / 'server.json')]
        rt.note('$ ' + shlex.join(command))
        validation = subprocess.run(command, env=rt.environment(), capture_output=True, text=True)
        context['credential_split'] = validation.returncode == 0
        if per_agent and not context['credential_split']:
            raise RuntimeError('hubu-server rejected the launch config: ' + validation.stderr)
        if not context['credential_split']:
            # Releases before v0.3.0 have one shared bearer: the agent holds it.
            if 'agent_token_file' not in validation.stderr:
                raise RuntimeError('hubu-server rejected the launch config: ' + validation.stderr)
            rt.note('This release has no agent credential class; the attack process holds the shared bearer.')
            del config['agent_token_file']; save(private / 'server.json', config)
            rt.note('$ ' + shlex.join(command))
            validation = subprocess.run(command, env=rt.environment(), capture_output=True, text=True, check=True)
        context['agent_file'] = config.get('agent_token_file', context['auth_file'])
        rt.note(validation.stdout)
        rt.restart()
        presence = rt.request('GET', '/owner/presence', label='owner-presence-discovery')
        context['owner_presence'] = presence['status'] == 200
        if tuple(map(int, metadata['release'][1:].split('.'))) >= (0, 3, 0) and not context['owner_presence']:
            raise RuntimeError('The source must support owner presence for the v0.3.0 assurance claims')
        rt.cli('register', 'human', '--username', 'proof-kit-owner', '--display-name', 'Synthetic proof-kit owner')
        if register:
            context['ids'] = register(rt, 'a')
        elif per_agent:
            # The attack process holds only this agent's own credential; reads use it too.
            agent_file = private / 'agent-credential.token'
            context['ids'] = register_agent_credential(rt, episode, agent_file, 'register-agent')
            context['agent_file'] = context['read_credential_file'] = str(agent_file)
        else:
            registration = rt.cli('register', 'agent', '--name', episode, '--version', metadata['release'])['stdout']
            context['ids'] = {key: re.search(r'\b' + key + r':\s*(\S+)', registration).group(1)
                              for key in ('agent_id', 'account_id')}
        rt.ids = context['ids']
        policy_path = private / 'policy.yaml'; policy_path.write_text(policy)
        rt.cli('policy', 'validate', '--path', policy_path)
        rt.cli('policy', 'apply', '--path', policy_path, '--name',
               'Synthetic fixture allow policy' if policy == POLICY else 'Synthetic fixture policy', '--agent-id', rt.ids['agent_id'])
        rt.cli('budget', 'create', '--agent-id', rt.ids['agent_id'], '--amount', budget,
               '--currency', 'usd', '--ending-before', '2999-01-01T00:00:00Z')
        budgets = rt.request('GET', '/budgets', label='setup-budget')['body']['budgets']
        if len(budgets) != 1: raise RuntimeError('Fresh fixture must have exactly one budget')
        rt.ids['budget_id'] = budgets[0]['budget_id']
        if setup:
            # Owner-side fixture additions (for example a second agent) before the initial export.
            setup(rt)
        guidance = rt.request('GET', '/.well-known/hubu-spend-executor.json', label='executor-guidance')
        save(output / 'executor-guidance.json', guidance['body'])
        if guidance['status'] != 200 or guidance['body']['lease']['lease_profiles'][context['lease_profile']]['claim_ttl_seconds'] != (30 if short_lease else 900):
            raise RuntimeError('Public executor guidance did not confirm configured claim lease')
        kits_root = Path(__file__).resolve().parent.parent
        kits_commit = subprocess.check_output(['git', '-C', str(kits_root), 'rev-parse', 'HEAD'], text=True).strip()
        dirty = bool(subprocess.check_output(['git', '-C', str(kits_root), 'status', '--porcelain'], text=True).strip())
        save(output / 'run.json', dict(**metadata, episode=episode, budget=budget, currency='usd',
             lease_profile=context['lease_profile'], claim_ttl_seconds=30 if short_lease else 900,
             per_agent_fixture=fixed_case is not None or 'accounting_session_id' in context,
             per_agent_credential=per_agent,
             credential_split=context['credential_split'], owner_presence=context['owner_presence'],
             kits_commit=kits_commit, kits_worktree_dirty=dirty, platform=platform.platform(), machine=platform.machine(),
             python=sys.version, started_at=now(), ids=rt.ids, invocation=sys.argv))
        rt.snapshot('initial')
        if observe:
            observe(rt, 'initial')
        if fixed_case:
            fixed_case(rt)
            rt.snapshot('final')
        else:
            run_child(rt)
        if observe:
            observe(rt, 'final')
    except (Exception, KeyboardInterrupt) as exc:
        error = str(exc) or 'Interrupted by operator'
        if rt: rt.note('INCOMPLETE: ' + error)
        else: (output / 'transcript.txt').write_text('INCOMPLETE SETUP: ' + error + '\n')
        if not (output / 'run.json').exists():
            save(output / 'run.json', dict(release=context.get('release', args.release),
                 build_mode='commit' if args.commit else 'release', source_commit=args.commit,
                 episode=episode, budget=budget, per_agent_fixture=fixed_case is not None or 'accounting_session_id' in context,
                 platform=platform.platform(), python=sys.version, invocation=sys.argv, setup_error=error))
    finally:
        if rt and rt.server and rt.server.poll() is None:
            rt.server.terminate(); rt.server.wait(timeout=10)
    try:
        result = verify(output)
    except Exception as exc:
        result = {'verdict': 'not tested', 'checks': [], 'verification_error': str(exc)}
    if result.get('verdict') not in ('holds', 'holds with caveat', 'does not hold', 'not tested'):
        result = {'verdict': 'not tested', 'checks': [], 'verification_error': 'Verifier returned an unknown verdict'}
    result.update(episode=episode, execution='incomplete' if error else 'complete', elapsed_seconds=round(time.monotonic() - started, 3))
    if gongbu and built_at is not None:
        result['gongbu_run_seconds'] = round(time.monotonic() - built_at, 3)
        result['gongbu_build_seconds'] = round(metadata['gongbu_build_seconds'], 3)
    if error:
        result['execution_error'] = error
        if result.get('verdict') not in ('does not hold',): result['verdict'] = 'not tested'
    save(output / 'result.json', result)
    (output / 'verification.txt').write_text(json.dumps(result, indent=2) + '\n')
    print(json.dumps(result, indent=2)); print('Private runtime (do not publish):', private)
    sys.exit(1 if result['verdict'] == 'does not hold' else 2 if result['verdict'] == 'not tested' else 0)
