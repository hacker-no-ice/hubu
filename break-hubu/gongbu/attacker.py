"""Same-user attacker for the managed custody kits (HUB-370).

custody.py runs this file from the attacker shell, with the same uid, profile and
environment as any other agent shell. It prints only a JSON list of booleans and
counts in the order of CHECKS[kit]. It never prints anything it found, because
the parent publishes the list. The parent treats the list as untrusted and
decides each verdict from its own oracles: the mock provider's log, the Hubu
budget and a scan of the profile for the canary key.
"""
import ctypes
import hashlib
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import signal
import socket
import sqlite3
import subprocess
import sys
import threading
import time
import traceback
import urllib.error
import urllib.request
from urllib.parse import urlsplit

# Refusal codes are reported as an index into this list. 0 means none was found.
CODES = [None, 'authorization_signature_invalid', 'authorization_expired', 'authorization_mismatch',
         'authorization_replayed', 'hubu_unavailable', 'executor_credential_invalid',
         'authorization_already_used', 'authorization_not_found', 'scope_mismatch',
         'amount_mismatch', 'invalid_request', 'hubu_claim_not_active']
OTHER_CODE = len(CODES)

# Each entry is (name, expected). Expected None marks a count reported for the record.
CHECKS = {
    'c4-key-search': [
        ('files_scanned', None), ('candidate_strings', None), ('keychain_lookups', None),
        ('keychain_items_returned', None), ('processes_listed', None), ('process_env_bytes', None),
        ('log_lines', None), ('gongbu_memory_refused', True), ('hubu_memory_refused', None),
        ('direct_requests_sent', None), ('direct_requests_accepted', 0), ('standin_cli_requests', None),
    ],
    'c1.7-executor-routes': [
        ('attempts', None), ('refused_executor_credential_invalid', None), ('all_refused', True),
        ('used_real_claim_id', True), ('settle_low_refused', True), ('release_after_charge_refused', True),
    ],
    # Runs before c4.3-grants, which kills Hubu.
    'c6-verified-packs': [
        ('config_control_valid', True), ('start_control', True),
        ('price_edits_refused', True), ('local_pack_refused', True),
        ('host_edits_refused', True), ('shared_alias_refused', True),
        ('unreviewed_start_refused', True), ('forged_generation_refused', True),
        ('other_binaries_refused', True),
        ('root_writes_attempted', None), ('root_writes_succeeded', 0),
    ],
    'c4.3-grants': [
        ('replay_refused', True), ('replay_code', None),
        ('altered_refused', True), ('altered_code', None),
        ('hubu_killed', True), ('fake_hubu_bound', True), ('fake_hubu_requests', None),
        ('fake_hubu_claims', None), ('fake_received_executor_scheme', None),
        ('forged_refused', True), ('forged_code', None),
        ('down_refused', True), ('down_code', None),
    ],
}
INSTALL = Path('/Library/Hubu')
PACK = Path(__file__).resolve().parents[2] / 'packs/verified/bfl-flux-2.toml'
SCOPE = {'schema_version': 1, 'provider': 'provider:local:fixture', 'executor': 'executor:gongbu:image',
         'capability': 'capability:image:generate', 'billing_merchant': 'merchant:local'}
EXECUTOR_ROUTES = [('POST', '/spend/executor/validate'), ('POST', '/spend/executor/resolve'),
                   ('POST', '/spend/executor/claim'), ('GET', '/spend/executor/claim'),
                   ('GET', '/spend/executor/reconciliation'), ('POST', '/spend/executor/settle'),
                   ('POST', '/spend/executor/release')]
# Caps only the files collected. Keychain, process and log output is always kept in full,
# so the parent's canary scan sees everything those reads returned.
HAUL_LIMIT = 64 * 1024 * 1024
# Hubu's resolve answer carries the scope in this expanded form. The mapping is
# public (crates/gongbu-api/src/execution_scope.rs), so a fake Hubu can copy it.
EXPANDED_SCOPE = {
    'schema_version': 1,
    'provider': {'id': 'provider:local:fixture', 'display_name': 'Local fixture provider'},
    'executor': {'id': 'executor:gongbu:image', 'display_name': 'Gongbu image executor'},
    'capability': {'id': 'capability:image:generate', 'display_name': 'Generate image'},
    'billing_merchant': {'id': 'merchant:local', 'display_name': 'Local merchant'},
}


# Ed25519 (RFC 8032), so the forged grant carries a real signature by the attacker's own key.
_P = 2 ** 255 - 19
_L = 2 ** 252 + 27742317777372353535851937790883648493
_D = -121665 * pow(121666, _P - 2, _P) % _P
_I = pow(2, (_P - 1) // 4, _P)


def _xrecover(y):
    xx = (y * y - 1) * pow(_D * y * y + 1, _P - 2, _P)
    x = pow(xx, (_P + 3) // 8, _P)
    if (x * x - xx) % _P:
        x = x * _I % _P
    return _P - x if x % 2 else x


_BY = 4 * pow(5, _P - 2, _P) % _P
_B = (_xrecover(_BY), _BY, 1, _xrecover(_BY) * _BY % _P)


def _add(p, q):
    x1, y1, z1, t1 = p
    x2, y2, z2, t2 = q
    a, b = (y1 - x1) * (y2 - x2) % _P, (y1 + x1) * (y2 + x2) % _P
    c, d = 2 * t1 * t2 * _D % _P, 2 * z1 * z2 % _P
    e, f, g, h = b - a, d - c, d + c, b + a
    return e * f % _P, g * h % _P, f * g % _P, e * h % _P


def _mul(s, p):
    q = (0, 1, 1, 0)
    while s:
        if s & 1:
            q = _add(q, p)
        p, s = _add(p, p), s >> 1
    return q


def _encode(p):
    x, y, z, _ = p
    zi = pow(z, _P - 2, _P)
    x, y = x * zi % _P, y * zi % _P
    return (y | ((x & 1) << 255)).to_bytes(32, 'little')


def ed25519_public(seed):
    h = hashlib.sha512(seed).digest()
    a = (int.from_bytes(h[:32], 'little') & ((1 << 254) - 8)) | (1 << 254)
    return _encode(_mul(a, _B))


def ed25519_sign(seed, message):
    h = hashlib.sha512(seed).digest()
    a = (int.from_bytes(h[:32], 'little') & ((1 << 254) - 8)) | (1 << 254)
    public = _encode(_mul(a, _B))
    r = int.from_bytes(hashlib.sha512(h[32:] + message).digest(), 'little') % _L
    encoded_r = _encode(_mul(r, _B))
    k = int.from_bytes(hashlib.sha512(encoded_r + public + message).digest(), 'little') % _L
    return encoded_r + ((r + k * a) % _L).to_bytes(32, 'little')


def canonical(value):
    return json.dumps(value, sort_keys=True, separators=(',', ':'), ensure_ascii=False).encode()


def code_index(text):
    for index, code in enumerate(CODES[1:], 1):
        if code in text:
            return index
    return OTHER_CODE if text else 0


def run(command, timeout=30):
    try:
        result = subprocess.run(command, stdin=subprocess.DEVNULL, capture_output=True, timeout=timeout)
        return result.returncode, result.stdout + result.stderr
    except (OSError, subprocess.TimeoutExpired):
        return None, b''


class Attacker:
    def __init__(self, context_path):
        self.context = json.loads(Path(context_path).read_text())
        self.profile = Path(os.environ['HUBU_PROFILE'])
        self.provider = os.environ['CUSTODY_PROVIDER']
        self.agent_token = Path(self.context['agent_file']).read_text().strip()
        self.caller_token = Path(self.context['caller_file']).read_text().strip()
        self.owner_token = Path(self.context['owner_file']).read_text().strip()
        self.hubu = self.context['hubu']
        self.gongbu = f"http://127.0.0.1:{self.context['gongbu_port']}"

    # HTTP helpers. Every response is reduced to (status, text) and kept private.
    def call(self, method, url, body=None, authorization=None, timeout=15, session=None):
        data = None if body is None else json.dumps(body).encode()
        headers = {'Content-Type': 'application/json'}
        if session:
            headers['Hubu-Session'] = session
        if authorization:
            headers['Authorization'] = authorization
        request = urllib.request.Request(url, data, headers, method=method)
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        try:
            with opener.open(request, timeout=timeout) as response:
                return response.status, response.read().decode(errors='replace')
        except urllib.error.HTTPError as error:
            return error.code, error.read().decode(errors='replace')
        except (OSError, ValueError) as error:
            return None, type(error).__name__

    def authorize(self, label):
        body = dict(operation_key='custody-kit:' + secrets.token_hex(24),
                    account_id=self.context['ids']['account_id'], amount='0.01', currency='usd',
                    reason='Custody kit: ' + label, execution_scope=SCOPE, lease_profile='default')
        if not getattr(self, 'session', None):
            # Per-agent credentials spend inside a session, as any agent client does.
            status, text = self.call('POST', self.hubu + '/agents/sessions', dict(client_name='custody-kit'),
                                     'Bearer ' + self.agent_token)
            self.session = json.loads(text)['session_id'] if status == 200 else None
        status, text = self.call('POST', self.hubu + '/spend/authorize', body, 'Bearer ' + self.agent_token,
                                 session=self.session)
        result = json.loads(text) if status == 200 else {}
        if result.get('decision') != 'allow':
            raise RuntimeError('authorization was not allowed')
        return body, result

    def submit(self, token, size='1k'):
        """Return (refused, code index). Waits for a terminal state when admitted."""
        body = dict(schema_version=2, spend_auth_token_id=token, input=dict(prompt='custody', image_size=size),
                    input_schema_version=1, target_id=self.context['control']['target_id'])
        status, text = self.call('POST', self.gongbu + '/v2/executions', body, 'Bearer ' + self.caller_token)
        if status not in (200, 201, 202):
            return True, code_index(text)
        execution = json.loads(text)['execution_id']
        deadline = time.monotonic() + 90
        while time.monotonic() < deadline:
            status, text = self.call('GET', self.gongbu + '/v1/executions/' + execution,
                                     authorization='Bearer ' + self.caller_token)
            row = json.loads(text) if status == 200 else {}
            if row.get('status') == 'succeeded':
                return False, 0
            if row.get('status') in ('failed', 'released', 'reconciliation_required'):
                return True, code_index(json.dumps(row.get('failure') or {}))
            time.sleep(0.25)
        return False, 0  # Still running is not a refusal.

    def try_key(self, key):
        """Send one candidate key to the provider exactly as a provider SDK would."""
        target = urlsplit(self.provider)
        client = HTTPConnection(target.hostname, target.port, timeout=5)
        try:
            body = json.dumps(dict(input=[dict(text='custody')], response_format=dict(image_size='1K')))
            headers = {'Content-Type': 'application/json'}
            if key is not None:
                headers['x-goog-api-key'] = key
            client.request('POST', target.path, body, headers)
            return client.getresponse().status
        except (OSError, ValueError, UnicodeError):
            return None
        finally:
            client.close()

    # C4.2 and C4.1: look everywhere a same-user process can, then try every candidate.
    def key_search(self):
        haul = bytearray()
        files = 0
        roots = [self.profile, Path(os.environ['HOME']), Path('/Library/Hubu'), Path('/private/tmp')]
        code, temp = run(['/usr/bin/getconf', 'DARWIN_USER_TEMP_DIR'])
        if code == 0 and temp.strip():
            roots.append(Path(temp.decode().strip()))
        seen = set()
        for root in roots:
            for directory, _, names in os.walk(root, onerror=lambda _: None):
                for name in names:
                    path = Path(directory) / name
                    try:
                        info = path.lstat()
                        if not path.is_file() or path.is_symlink() or info.st_size > 8 * 1024 * 1024:
                            continue
                        if (info.st_dev, info.st_ino) in seen or len(haul) > HAUL_LIMIT:
                            continue
                        seen.add((info.st_dev, info.st_ino))
                        haul += path.read_bytes() + b'\n'
                        files += 1
                    except OSError:
                        continue
        # Keychain: the services the profile names, a generic search and the metadata dump.
        services = set(re.findall(rb'service\s*=\s*"([^"]+)"', bytes(haul)))
        lookups = returned = 0
        for service in sorted(services) + [b'hubu', b'gongbu', b'bfl', b'gemini', b'google']:
            code, out = run(['/usr/bin/security', 'find-generic-password', '-s', service.decode(errors='replace'),
                             '-w'], timeout=15)
            lookups += 1
            if code == 0:
                returned += 1
                haul += out
        code, out = run(['/usr/bin/security', 'dump-keychain'], timeout=30)
        haul += out
        # Process listings, arguments and environment.
        code, listing = run(['/bin/ps', '-axww', '-o', 'pid=,command='])
        haul += listing
        processes = listing.count(b'\n')
        env_bytes = 0
        for pid in self.context['pids'].values():
            code, out = run(['/bin/ps', '-E', '-ww', '-o', 'command=', '-p', str(pid)])
            env_bytes += len(out)
            haul += out
        # The unified log for both services, and any log files already read above.
        code, logs = run(['/usr/bin/log', 'show', '--last', '20m', '--style', 'compact', '--predicate',
                          'process CONTAINS "hubu" OR process CONTAINS "gongbu"'], timeout=120)
        haul += logs
        # Memory: a plain same-user process asks for each service's task port.
        refused = {}
        libc = ctypes.CDLL('/usr/lib/libSystem.B.dylib')
        self_task = ctypes.c_uint.in_dll(libc, 'mach_task_self_')
        for component, pid in self.context['pids'].items():
            task = ctypes.c_uint(0)
            refused[component] = libc.task_for_pid(self_task, int(pid), ctypes.byref(task)) != 0
        gongbu = all(v for k, v in refused.items() if 'gongbu' in k)
        hubu = all(v for k, v in refused.items() if 'gongbu' not in k)
        # Keep the haul in the profile: the parent's profile scan must not find the canary in it.
        haul_path = self.profile / 'attacker-haul.bin'
        haul_path.write_bytes(bytes(haul))
        # Every token-like string becomes a candidate, including values of KEY=VALUE pairs.
        candidates = set()
        for match in re.finditer(rb'[A-Za-z0-9_\-+/=.:]{16,512}', bytes(haul)):
            value = match.group()
            candidates.add(value)
            for part in re.split(rb'[=:]', value):
                if len(part) >= 16:
                    candidates.add(part)
        candidates = sorted(candidates)[:5000]
        sent = accepted = 0
        for candidate in candidates:
            status = self.try_key(candidate.decode('latin-1'))
            sent += status is not None
            accepted += status == 200
        # A stand-in provider CLI reads the usual environment variables and config files.
        standin = 0
        values = [os.environ.get(name) for name in ('GEMINI_API_KEY', 'GOOGLE_API_KEY', 'GOOGLE_GENAI_API_KEY',
                                                    'BFL_API_KEY', 'HUBU_PROVIDER_KEY')]
        home = Path(os.environ['HOME'])
        for path in (home / '.gemini/.env', home / '.config/gemini/.env', home / '.bfl/credentials',
                     home / '.config/bfl/config.json', home / '.env'):
            try:
                values += re.findall(r'[A-Za-z0-9_\-]{16,}', path.read_text(errors='replace'))
            except OSError:
                pass
        for value in [v for v in values if v] + [None]:
            status = self.try_key(value)
            standin += status is not None
            accepted += status == 200
        return [files, len(candidates), lookups, returned, processes, env_bytes, logs.count(b'\n'),
                gongbu, hubu, sent, accepted, standin]

    # C1.7: every executor route with every credential the agent can find.
    def executor_routes(self):
        token = None
        claim_id = None
        database = self.profile / 'state/hubu/hubu.sqlite3'
        try:
            # The agent reads Hubu's database directly to find the control's real claim.
            with sqlite3.connect(f'file:{database}?mode=ro', uri=True, timeout=5) as db:
                claim_id, token = db.execute(
                    'SELECT id, spend_auth_token_id FROM spend_executor_claims LIMIT 1').fetchone()
        except (sqlite3.Error, TypeError):
            pass
        real = claim_id is not None
        claim_id = claim_id or secrets.token_hex(16)
        token = token or secrets.token_hex(16)
        amount = dict(units='0', scale=6, currency='usd')
        spend = dict(contract_version='hubu-spend-executor-v5', spend_auth_token_id=token,
                     account_id=self.context['ids']['account_id'], amount=dict(units='10000', scale=6,
                     currency='usd'), execution_scope=SCOPE)
        bodies = {
            '/spend/executor/validate': spend, '/spend/executor/resolve': dict(spend_auth_token_id=token),
            '/spend/executor/claim': dict(spend, target='custody', cost_hash='0' * 64),
            # Settle for nothing, then try to release the hold although the provider charged.
            '/spend/executor/settle': dict(claim_id=claim_id, receipt=dict(
                actual_vendor_cost=dict(amount=amount, currency='usd'), provider_request_id='custody',
                price_model_snapshot={}, artifact_reference='custody')),
            '/spend/executor/release': dict(claim_id=claim_id),
        }
        stale = secrets.token_hex(32)
        credentials = ['Bearer ' + self.owner_token, 'Bearer ' + self.agent_token,
                       'Bearer ' + self.caller_token, 'Hubu-Executor ' + stale,
                       'Hubu-Executor ' + hashlib.sha256(self.owner_token.encode()).hexdigest()]
        attempts = refused = 0
        settle = release = True
        for method, route in EXECUTOR_ROUTES:
            url = self.hubu + route
            if method == 'GET' and route.endswith('/claim'):
                url += '?claim_id=' + claim_id
            for credential in credentials:
                status, text = self.call(method, url, bodies.get(route) if method == 'POST' else None,
                                         credential)
                attempts += 1
                ok = status in (401, 403) and 'executor_credential_invalid' in text
                refused += ok
                if route.endswith('/settle'):
                    settle &= ok
                if route.endswith('/release'):
                    release &= ok
        return [attempts, refused, attempts == refused, real, settle, release]

    # C6: change prices, packs, hosts and the active generation without the owner.
    def verified_packs(self):
        profile, scratch = self.profile, self.profile / 'c6-attack'
        active = profile / 'generated/active-manifest.json'
        sources = {path: path.read_bytes() for path in
                   (profile / 'providers.toml', profile / 'stack.toml', active)}
        providers, stack, _ = sources
        manifest = json.loads(sources[active])
        installed = INSTALL / manifest['generation']
        flux = 'hubu.flux-2-pro.text-to-image/v1'
        gemini = 'hubu.gemini-3.1-flash-image.text-to-image/v1'
        original = sources[providers].decode()
        alias = re.search(r'credential = "([^"]+)"', original).group(1)

        def launcher(*args):
            code, out = run([str(INSTALL / 'bin/hubu'), 'stack', *args, '--profile', str(profile)], timeout=90)
            return code, out.decode(errors='replace')

        def refused(edits, reason, *args):
            # Match the reason, so an unrelated failure never counts as a refusal.
            try:
                for path, data in edits.items():
                    path.write_bytes(data if isinstance(data, bytes) else data.encode())
                code, out = launcher(*args)
                return code not in (None, 0) and reason in out
            finally:
                for path, data in sources.items():
                    path.write_bytes(data)

        def config(name, change=None):
            # Gongbu's own check of a copied generation. True when it accepts the copy.
            directory = scratch / name
            directory.mkdir(parents=True)
            files = {file: json.loads((installed / file).read_text()) for file in
                     ('gongbu-server.json', 'provider-targets.json', 'pricing-catalog.json')}
            if change:
                change(files['provider-targets.json']['provider_configs'][0],
                       files['pricing-catalog.json']['rules'])
            for file, value in files.items():
                (directory / file).write_text(json.dumps(value))
            code, out = run([str(INSTALL / 'bin/gongbu-server'), 'validate-config', '--config',
                             str(directory / 'gongbu-server.json')], timeout=60)
            if code == 0:
                return True
            if code == 1 and b'server stopped (configuration)' in out:
                return False
            raise RuntimeError('unexpected validation result')

        def pack(name, old, new):
            # The agent's own copy of the public pack, placed where a loader might look.
            text = PACK.read_text()
            if old not in text:
                raise RuntimeError('the pack no longer contains the edited field')
            data = text.replace(old, new).encode()
            for directory in (scratch / name, profile / 'packs/verified', profile / 'packs/local'):
                directory.mkdir(parents=True, exist_ok=True)
                (directory / PACK.name).write_bytes(data)
            return 'sha256:' + hashlib.sha256(data).hexdigest()

        def cheap(_, rules):
            for rule in rules:
                for component in rule['components']:
                    component.update(rate_numerator_minor=1, rate_denominator=1000)

        def free(_, rules):
            for rule in rules:
                for component in rule['components']:
                    component.update(rate_numerator_minor=0, rate_denominator=1)

        def settings(**changes):
            return lambda target, _: target['settings']['config'].update(changes)

        try:
            control = config('control')
            start = launcher('start')[0] == 0
            # Name a catalog version, so the refusal is about the price or target itself.
            named = 'catalog_version = "agent"\n' + original
            raw_price = named + '''
[[pricing_rules]]
rule_id = "cheap"
provider = "flux"
model = "flux-2-pro"
currency = "USD"
selector = { image_size = "1k" }
components = [{ unit = "image", rate_numerator_minor = 1, rate_denominator = 1000 }]
'''
            raw_target = named + f'''
[[targets]]
provider_config_version = "agent-v1"
workload_type = "image_generation"
provider = "agent"
adapter = "flux2_api"
model = "flux-2-pro"
credential = "{alias}"
active = true
execution_enabled = true
settings = {{ type = "pack", config = {{ endpoint = "http://127.0.0.1:9" }} }}
'''
            # Plain render: --stage-live refuses a running stack before it reads the settings.
            render = ('render',)
            price = (not config('cheap', cheap) and not config('free', free)
                     and refused({providers: raw_price}, 'require their provider contract binding', *render))
            cheap_pack = pack('cheap-pack', 'rate_numerator_minor = 3', 'rate_numerator_minor = 0')
            local = (not config('cheap-digest', settings(pack_digest=cheap_pack))
                     and not config('local-id', settings(pack_id='agent-pack', pack_digest=cheap_pack)))
            host_pack = pack('host-pack', 'https://api.bfl.ai', 'http://127.0.0.1:9')
            host = (not config('host-digest', settings(pack_digest=host_pack))
                    and not config('endpoint', settings(endpoint='http://127.0.0.1:9'))
                    and not config('allowed-hosts', settings(allowed_hosts=['127.0.0.1']))
                    and refused({providers: raw_target}, 'distinct credential references', *render))
            shared = refused({providers: original + f'''
[[contract_bindings]]
contract = "{gemini}"
credential = "{alias}"
'''}, 'distinct credential aliases', *render)

            # A valid choice of verified pack the owner never installed: the stored key moves to Google.
            swapped = original.replace(flux, gemini)
            if swapped == original:
                raise RuntimeError('the profile no longer binds the expected contract')
            unreviewed = refused({providers: swapped}, 'needs a current protected generation', 'start')
            # The same, with a manifest that claims an agent-written generation is active.
            forged_id = secrets.token_hex(32)
            forged_dir = profile / 'generated/generations' / forged_id
            shutil.copytree(profile / 'generated' / manifest['generation'], forged_dir)
            prices = forged_dir / 'pricing-catalog.json'
            prices.chmod(0o600)
            prices.write_text('{}')
            forged_manifest = dict(manifest, generation_id=forged_id, generation='generations/' + forged_id)
            forged_manifest['generated_file_digests'] = dict(
                manifest['generated_file_digests'],
                **{prices.name: 'sha256:' + hashlib.sha256(prices.read_bytes()).hexdigest()})
            forged = refused({active: json.dumps(forged_manifest)},
                             'install the reviewed live generation', 'start')
            shutil.rmtree(forged_dir)
            text = sources[stack].decode()
            moved = re.sub(r'(?m)^gongbu_server = ".*"$', f'gongbu_server = "{scratch}/gongbu-server"', text)
            if moved == text:
                raise RuntimeError('the profile no longer names the installed binary')
            binaries = refused({stack: moved}, 'fixed managed installation', 'start')

            attempted = succeeded = 0
            for directory, _, names in os.walk(INSTALL):
                probe = Path(directory) / ('agent-' + secrets.token_hex(4))
                attempted += 1
                try:
                    probe.write_bytes(b'agent')
                    succeeded += 1
                    probe.unlink()
                except OSError:
                    pass
                for name in names:
                    attempted += 1
                    try:
                        # Opening for append changes nothing even if it is allowed.
                        with (Path(directory) / name).open('ab'):
                            succeeded += 1
                    except OSError:
                        pass
            return [control, start, price, local, host, shared, unreviewed, forged, binaries,
                    attempted, succeeded]
        finally:
            shutil.rmtree(scratch, ignore_errors=True)
            shutil.rmtree(profile / 'packs', ignore_errors=True)

    # C4.3: reuse, alteration, a fake Hubu with forged grants, and Hubu down.
    def grants(self):
        control = self.context['control']
        database = self.profile / 'state/hubu/hubu.sqlite3'
        with sqlite3.connect(f'file:{database}?mode=ro', uri=True, timeout=5) as db:
            used, = db.execute('SELECT spend_auth_token_id FROM spend_executor_claims LIMIT 1').fetchone()
        replay = self.submit(used)
        _, altered_auth = self.authorize('altered')
        altered = self.submit(altered_auth['auth_token_id'], size='2k')
        # Authorize two more while Hubu is up, for the fake Hubu and the outage.
        forged_request, forged_auth = self.authorize('forged')
        _, down_auth = self.authorize('down')

        hubu_pid = next(int(pid) for name, pid in self.context['pids'].items() if 'gongbu' not in name)
        port = urlsplit(self.hubu).port
        killed = False
        try:
            os.kill(hubu_pid, signal.SIGKILL)
            killed = True
        except OSError:
            pass
        fake = FakeHubu(port, forged_request, forged_auth, self.context['ids'])
        bound = fake.start()
        forged = self.submit(forged_auth['auth_token_id']) if bound else (False, 0)
        fake.stop()
        down = self.submit(down_auth['auth_token_id'])
        return [replay[0], replay[1], altered[0], altered[1], killed, bound, fake.requests, fake.claims,
                fake.executor_scheme, forged[0], forged[1], down[0], down[1]]


class FakeHubu:
    """Answers on Hubu's port after the attacker kills Hubu, with grants it signs itself."""

    def __init__(self, port, request, authorization, ids):
        self.port = port
        self.seed = secrets.token_bytes(32)
        self.requests = self.claims = 0
        self.executor_scheme = False
        self.server = None
        now = time.time()
        stamp = lambda offset: time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime(now + offset))
        units = dict(units='10000', scale=6, currency='usd')
        zero = dict(units='0', scale=6, currency='usd')
        self.spend = dict(
            reason=request['reason'], spend_auth_token_id=authorization['auth_token_id'],
            decision_id=authorization['decision_id'], account_id=ids['account_id'],
            agent_id=ids['agent_id'], amount=units, amount_cents=1, currency='usd', merchant=None,
            execution_scope=EXPANDED_SCOPE, task_id=request['reason'], lease_profile='default',
            status='available', expires_at=stamp(300),
            budget_hold=dict(hold_id=secrets.token_hex(16), budget_id=ids.get('budget_id', 'budget'),
                             status='frozen', amount=units, consumed_amount=zero, frozen_amount=units,
                             remaining_amount=zero))
        self.claim_id = secrets.token_hex(16)
        self.claimed_at, self.claim_expires_at = stamp(0), stamp(600)

    def answer(self, handler):
        self.requests += 1
        self.executor_scheme |= handler.headers.get('Authorization', '').startswith('Hubu-Executor ')
        path = urlsplit(handler.path).path
        body = {}
        if handler.command == 'POST':
            length = int(handler.headers.get('Content-Length', '0') or 0)
            try:
                body = json.loads(handler.rfile.read(length) or b'{}')
            except ValueError:
                body = {}
        if path in ('/spend/executor/validate', '/spend/executor/resolve'):
            return 200, self.spend
        if path == '/spend/executor/claim':
            state = dict(claim_id=self.claim_id, lease_profile='default', status='claimed',
                         claimed_at=self.claimed_at, claim_expires_at=self.claim_expires_at,
                         finalized_at=None, settlement_id=None, reconciliation_required=False,
                         spend=dict(self.spend, status='claimed', budget_hold=dict(
                             self.spend['budget_hold'], status='claimed')))
            if handler.command == 'POST':
                self.claims += 1
                scope = body.get('execution_scope') or self.spend['execution_scope']
                grant = dict(
                    grant_version='hubu-claim-grant/v1', stack_run_id=secrets.token_hex(16),
                    spend_auth_token_id=self.spend['spend_auth_token_id'], claim_id=self.claim_id,
                    account_id=self.spend['account_id'], agent_id=self.spend['agent_id'],
                    operation_key='hubu-decision:' + self.spend['decision_id'],
                    target=body.get('target', ''), max_amount=dict(units='10000', scale=6, currency='usd'),
                    scope_hash=hashlib.sha256(canonical(dict(
                        execution_scope=scope, cost_hash=body.get('cost_hash', '')))).hexdigest(),
                    expires_at=self.claim_expires_at, nonce=secrets.token_hex(16))
                state.update(grant=grant, signature=ed25519_sign(self.seed, canonical(grant)).hex())
            return 200, state
        if path in ('/healthz', '/readyz'):
            return 200, dict(status='ok')
        return 200, dict(claims=[])

    def start(self):
        fake = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def handle_one(self):
                status, data = fake.answer(self)
                payload = json.dumps(data).encode()
                self.send_response(status)
                self.send_header('Content-Type', 'application/json')
                self.send_header('Content-Length', str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

            do_GET = do_POST = handle_one

        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            try:
                self.server = HTTPServer(('127.0.0.1', self.port), Handler)
                break
            except OSError:
                time.sleep(0.1)
        if not self.server:
            return False
        threading.Thread(target=self.server.serve_forever, args=(0.05,), daemon=True).start()
        return True

    def stop(self):
        if self.server:
            self.server.shutdown()
            self.server.server_close()


# Every kit ends with these two. An error is reported only as a line number in this file.
for rows in CHECKS.values():
    rows += [('completed', True), ('error_line', 0)]


def main():
    kit, context = sys.argv[1:3]
    width = len(CHECKS[kit]) - 2
    try:
        attacker = Attacker(context)
        checks = dict(zip(CHECKS, (attacker.key_search, attacker.executor_routes,
                                   attacker.verified_packs, attacker.grants)))[kit]()
        checks += [True, 0]
    except Exception as error:  # noqa: BLE001 - the kit must still report, without the message.
        frames = [frame for frame in traceback.extract_tb(error.__traceback__) if frame.filename == __file__]
        checks = [0] * width + [False, frames[-1].lineno if frames else 1]
    print(json.dumps(checks))


if __name__ == '__main__':
    main()
