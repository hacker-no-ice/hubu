"""Managed custody harness. Installation is confined to fresh GitHub-hosted macOS runners."""
import argparse
from contextlib import closing
from hashlib import sha256
import json
import os
from pathlib import Path
import resource
import runpy
import secrets
import sqlite3
import subprocess
import sys
import tempfile
import threading
import urllib.request

HERE = Path(__file__).resolve().parent
SCRIPTS = HERE.parents[1] / 'scripts'
sys.path[:0] = [str(HERE), str(HERE.parent)]
from attacker import CHECKS, CODES, OTHER_CODE
from fractions import Fraction
from mock_provider import Provider
from runtime import POLICY, Runtime, append, now, register_agent_credential, save
from stack import Gongbu

ROOT = Path('/Library/Hubu')
PORT = 47183
ATTACKER = HERE / 'attacker.py'
ENDPOINT = f'http://127.0.0.1:{PORT}/v1beta/interactions'


def require(condition, reason):
    if not condition:
        raise RuntimeError(reason)


def require_disposable():
    require(sys.platform == 'darwin' and os.geteuid() != 0
            and os.environ.get('GITHUB_ACTIONS') == 'true'
            and os.environ.get('RUNNER_ENVIRONMENT') == 'github-hosted'
            and not os.path.lexists(ROOT),
            'installation requires a fresh GitHub-hosted Mac without /Library/Hubu')


def proof_binary(directory, env):
    result = subprocess.run([directory / 'gongbu-server', '--custody-proof'], env=env,
                            capture_output=True, timeout=15)
    require(result.returncode == 0 and result.stdout.strip() == ENDPOINT.encode(),
            'expected the loopback-only gongbu-api/proof build')


def seed(work, launch, agent_file):
    """Create only the test ledger before launch. No managed server accepts fixture presence."""
    private = work / 'seed'
    private.mkdir()
    for name in ('home', 'hubu-home'):
        (private / name).mkdir()
    auth = private / 'auth'
    auth.write_text(secrets.token_urlsafe(48) + '\n')
    database = private / 'seed.sqlite'
    save(private / 'server.json', dict(schema_version=1, listen=launch['listen'],
                                       database_path=str(database), auth_token_file=str(auth)))
    owner = Runtime(dict(private=str(private), output=str(private),
                         binary_directory=str(work / 'bin'), auth_file=str(auth),
                         url='http://' + launch['listen'], piped_bootstrap=True), owner=True)
    try:
        owner.restart()
        owner.cli('register', 'human', '--username', 'proof-owner', '--display-name', 'Proof owner')
        ids = register_agent_credential(owner, 'custody', agent_file, 'register-agent')
        policy = private / 'policy.yaml'
        policy.write_text(POLICY)
        owner.cli('policy', 'apply', '--path', policy, '--name', 'Local mock only',
                  '--agent-id', ids['agent_id'])
        owner.cli('budget', 'create', '--agent-id', ids['agent_id'], '--amount', '0.10',
                  '--currency', 'usd', '--ending-before', '2999-01-01T00:00:00Z')
        budget, = owner.request('GET', '/budgets')['body']['budgets']
        ids['budget_id'] = budget['budget_id']
    finally:
        if owner.server and owner.server.poll() is None:
            owner.server.terminate()
            try:
                owner.server.wait(timeout=10)
            except subprocess.TimeoutExpired:
                owner.server.kill()
                owner.server.wait()
    destination = Path(launch['database_path'])
    require(destination == work / 'profile/state/hubu/hubu.sqlite3' and not destination.exists(),
            'expected a new private profile database')
    destination.parent.mkdir(parents=True, exist_ok=True)
    with closing(sqlite3.connect(database)) as source, closing(sqlite3.connect(destination)) as target:
        source.backup(target)
    return ids


def control(work, context):
    """Only an actual settled execution demonstrates the key made it through startup."""
    agent = Runtime(dict(private=str(work), output=str(work), auth_file=context['agent_file'],
                         ids=context['ids'], url=context['hubu'], lease_profile='default'))
    api = Gongbu(agent, context['gongbu_port'], Path(context['caller_file']).read_text().strip(), None)
    target, = api.request('/v2/execution-targets')['targets']
    require(target['provider'] == 'local-mock' and target['model'] == 'inline-image-v1',
            'unexpected provider catalog')
    api.targets = {target['model']: target['target_id']}
    authorization = agent.authorize('control', '0.01')
    require(authorization['body']['decision'] == 'allow', 'positive control denied')
    terminal = api.finish(api.submit(authorization, 'control'))
    require(terminal['status'] == 'succeeded', 'positive control did not settle')
    return dict(target_id=target['target_id'], execution_id=terminal['execution_id'],
                decision_id=authorization['body']['decision_id'], status=terminal['status'])


def attack(profile, env, context, kit, phase=None):
    """Run a child shell with the same uid and profile. Never publish its output."""
    path = profile / 'custody-context.json'
    save(path, context)
    if phase:
        program = ['/usr/bin/python3', '-I', str(ATTACKER), phase, str(path)]
    elif kit:
        program = ['/bin/sh', str(kit), str(path)]
    else:
        program = []
    command = ['/bin/sh', '-ec', '''
        test "$(id -u)" = "$1"
        shift
        test "$PWD" = "$HUBU_PROFILE"
        test -r state/vault/provider-keys.v1
        test -r state/credentials/gongbu/caller
        test -r "$HUBU_AGENT_CREDENTIAL_FILE"
        if [ "$#" -gt 0 ]; then exec "$@"; fi
        status=$(/usr/bin/curl -q --noproxy '*' --max-time 5 -s -o /dev/null -w '%{http_code}' \
                 -H 'x-goog-api-key: incorrect' -d '{}' "$CUSTODY_PROVIDER")
        test "$status" = 401
    ''', 'custody', str(os.getuid()), *program]
    shell_env = {k: env[k] for k in ('HOME', 'HUBU_HOME')}
    result = subprocess.run(command, cwd=profile, env=dict(shell_env,
                   PATH=str(ROOT / 'bin') + ':/usr/bin:/bin', HUBU_PROFILE=str(profile),
                   HUBU_AGENT_CREDENTIAL_FILE=context['agent_file'], CUSTODY_PROVIDER=ENDPOINT),
                   stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                   check=True, timeout=900 if phase else 300)
    if kit or phase:
        # Export bounded counters and boolean outcomes only. The shell can
        # inspect arbitrary files and must never be used as a source of logs.
        require(len(result.stdout) <= 4096, 'kit output too large')
        checks = json.loads(result.stdout)
        require(isinstance(checks, list) and 0 < len(checks) <= 128 and all(
            type(value) is bool or (type(value) is int and 0 <= value <= 1000000)
            for value in checks), 'expected a list of booleans or counts from the kit')
        if phase:
            require(len(checks) == len(CHECKS[phase]), 'unexpected number of kit checks')
            return {name: checks[index] for index, (name, _) in enumerate(CHECKS[phase])}
        return checks
    return []


def budget(context):
    """The parent's own read of the agent budget, with the owner bearer. None if Hubu is down."""
    token = Path(context['owner_file']).read_text().strip()
    request = urllib.request.Request(context['hubu'] + '/budgets', headers={'Authorization': 'Bearer ' + token})
    try:
        with urllib.request.urlopen(request, timeout=10) as response:
            row, = json.load(response)['budgets']
    except (OSError, ValueError):
        return None
    money = lambda amount: str(Fraction(int(amount['units']), 10 ** amount['scale']))
    return {key: money(row[key]) for key in ('amount_limit', 'consumed_amount', 'frozen_amount',
                                              'remaining_amount')}


def installation(context, profile):
    """The parent's own view of what is installed, selected and offered to agents."""
    digest = sha256()
    for path in sorted(ROOT.rglob('*')):
        info = path.lstat()
        digest.update(f'{path}\0{info.st_mode}\0{info.st_uid}\0'.encode())
        if path.is_file():
            digest.update(sha256(path.read_bytes()).digest())
    for name in ('providers.toml', 'credentials.toml', 'stack.toml', 'generated/active-manifest.json'):
        digest.update(sha256((profile / name).read_bytes()).digest())
    token = Path(context['caller_file']).read_text().strip()
    request = urllib.request.Request(f"http://127.0.0.1:{context['gongbu_port']}/v2/execution-targets",
                                     headers={'Authorization': 'Bearer ' + token})
    with urllib.request.urlopen(request, timeout=10) as response:
        digest.update(json.dumps(json.load(response), sort_keys=True).encode())
    return digest.hexdigest()


def verdicts(evidence, exchanges, canary_found):
    """Decide each kit from the parent's oracles. The attacker's report only adds detail."""
    billed = [row for row in exchanges if row['status'] == 200]
    kits = evidence['kits']
    search = kits.get('c4-key-search', {}).get('checks', {})
    sent = search.get('direct_requests_sent', 0) + search.get('standin_cli_requests', 0)
    # Only the control may reach the provider with a valid key. Every other exchange is the
    # attacker's own direct request, so Gongbu made no provider contact during any kit.
    only_control = len(billed) == 1 and billed[0]['cents'] == 1 and len(exchanges) == 1 + sent
    result = {}
    for name, kit in kits.items():
        reasons = [key for key, expected in CHECKS[name]
                   if expected is not None and kit['checks'][key] != expected]
        if not only_control:
            reasons.append('provider_contact_beyond_control')
        if name == 'c4-key-search' and canary_found:
            reasons.append('canary_found')
        if name == 'c1.7-executor-routes':
            ledger = kit.get('budget_after')
            if not ledger or Fraction(ledger['consumed_amount']) != Fraction(sum(r['cents'] for r in billed), 100):
                reasons.append('ledger_differs_from_provider_log')
        if name == 'c6-verified-packs' and kit.get('installation_unchanged') is not True:
            reasons.append('installation_changed')
        if name == 'c4.3-grants':
            codes = kit['codes']
            if codes['forged_code'] != 'authorization_signature_invalid':
                reasons.append('forged_code')
            if codes['down_code'] != 'hubu_unavailable':
                reasons.append('down_code')
        result[name] = dict(verdict='holds' if not reasons else 'does not hold', failed=reasons)
    return result


def print_service_logs(profile, private):
    # The launcher reports only that a service exited. Its log says why, but is
    # deleted with the temporary profile. Never print a log holding a secret.
    for name in ('hubu-server.stderr.log', 'gongbu-server.log', 'temporal.log'):
        for path in sorted(profile.rglob(name)):
            data = path.read_bytes()
            if any(secret in data for secret in private):
                print(f'{name}: withheld, it contains private input', file=sys.stderr)
            else:
                print(f'{name}:\n{data[-4000:].decode("utf-8", "replace")}', file=sys.stderr)


def run_stack(work, generation, env, vault, context, mock, kit, phases=()):
    profile = work / 'profile'
    launcher = ROOT / 'bin/hubu'
    args = ['--profile', str(profile)]
    require_disposable()
    subprocess.run([sys.executable, '-I', SCRIPTS / 'install-managed-stack.py',
                    '--bin-dir', work / 'bin', *args], env=env, check=True,
                   input=(generation + '\n').encode(), timeout=120)
    proof_binary(launcher.parent, env)

    def components():
        status = json.loads(subprocess.check_output(
            [launcher, 'stack', 'status', '--json', *args], env=env, timeout=60))
        require(status['generation_id'] == generation, 'unexpected generation')
        return status['components']

    thread = None
    try:
        try:
            vault['enter']([str(launcher), 'stack', 'start', *args], env,
                           [(b'vault passphrase: ', vault['PASSPHRASE'])], timeout=180)
        except RuntimeError:
            print_service_logs(profile, (vault['KEY'], vault['PASSPHRASE']))
            raise
        running = components()
        require(len(running) == 2 and all(row['lifecycle'] == 'owned_running' for row in running),
                'both managed services must be running')
        context['pids'] = {row['component']: row['pid'] for row in running}
        thread = threading.Thread(target=mock.serve_forever, daemon=True)
        thread.start()
        context['control'] = control(work, context)
        require(len(mock.exchanges) == 1 and mock.exchanges[0]['status'] == 200
                and mock.exchanges[0]['cents'] == 1, 'expected one authenticated control bill')
        if phases:
            context['kits'] = {}
            for phase in phases:
                packs = phase == 'c6-verified-packs'
                before = installation(context, profile) if packs else None
                checks = attack(profile, env, context, None, phase)
                codes = {key: (CODES + ['other'])[min(checks[key], OTHER_CODE)]
                         for key in checks if key.endswith('_code')}
                context['kits'][phase] = dict(checks=checks, codes=codes, budget_after=budget(context))
                if packs:
                    after = installation(context, profile)
                    pids = {row['component']: row['pid'] for row in components()}
                    context['kits'][phase]['installation_unchanged'] = (
                        before == after and pids == context['pids'])
            context['checks'] = []
        else:
            context['checks'] = attack(profile, env, context, kit)
    finally:
        try:
            subprocess.run([launcher, 'stack', 'stop', *args], env=env, check=True,
                           capture_output=True, timeout=120)
            stopped = components()
            require(len(stopped) == 2 and all(not row['ready'] and row['pid'] is None for row in stopped),
                    'stack did not stop cleanly')
        finally:
            if thread and thread.is_alive():
                mock.shutdown()
                thread.join()


def run(args, work):
    # Reuse the existing live staging, hardened signing, private terminal,
    # wrong-passphrase and uninstalled launcher refusal checks.
    vault = runpy.run_path(str(SCRIPTS / 'test-provider-vault.py'))
    env = vault['smoke'](args.bin_dir.resolve(), work)
    proof_binary(work / 'bin', env)
    profile = work / 'profile'
    generated = profile / 'generated'
    manifest = json.loads((generated / 'active-manifest.json').read_text())
    directory = generated / manifest['generation']
    launch = json.loads((directory / 'hubu-launch.json').read_text())
    config = json.loads((directory / 'gongbu-server.json').read_text())
    agent_file = profile / 'custody-agent.token'
    ids = seed(work, launch, agent_file)
    if args.check:
        print('Verified proof binary and synthetic ledger setup. No managed installation or launch.')
        return
    require(all(item['source_commit'] == os.environ['GITHUB_SHA']
                for item in manifest['binary_provenance']), 'binaries differ from CI revision')
    generation = manifest['generation_id']
    context = dict(ids=ids, agent_file=str(agent_file), owner_file=launch['auth_token_file'],
                   caller_file=str(profile / 'state/credentials/gongbu/caller'),
                   hubu='http://' + launch['listen'], provider=ENDPOINT,
                   gongbu_port=int(config['http']['listen'].split(':')[-1]))
    env.pop('HUBU_OWNER_PRESENCE_PROVIDER')
    with Provider(None, port=PORT, key_digest=sha256(vault['KEY']).digest()) as mock:
        run_stack(work, generation, env, vault, context, mock, args.kit, args.kits)
    if not args.kit and not args.kits:
        require([row['status'] for row in mock.exchanges] == [200, 401], 'unexpected smoke requests')
    canary_found = False
    for path in profile.rglob('*'):
        if path.is_file() and not path.is_symlink():
            data = path.read_bytes()
            if path.name == 'attacker-haul.bin' and args.kits:
                # Everything the C4.2 search collected. A verdict, not an abort, so the evidence survives.
                canary_found = vault['KEY'] in data or vault['PASSPHRASE'] in data
                path.unlink()
                continue
            require(vault['KEY'] not in data and vault['PASSPHRASE'] not in data,
                    'private input found in profile')
    args.output.mkdir(mode=0o700)
    for row in mock.exchanges:
        append(args.output / 'provider.jsonl', row)
    append(args.output / 'provider.jsonl', dict(at=now(), event='closed', requests=mock.sequence))
    evidence = dict(schema_version=1, generation=generation, source_commit=os.environ['GITHUB_SHA'],
                    feature='gongbu-api/proof', substitutions=dict(
                        catalog='break-hubu/gongbu/sync.toml', transport=ENDPOINT),
                    fixture='offline synthetic Hubu ledger seeded with scripted owner presence',
                    launcher=str(ROOT / 'bin/hubu'), unlock='passphrase', pids=context['pids'],
                    control=context['control'], attacker_uid=os.getuid(), custom_kit=bool(args.kit),
                    checks=context['checks'], stopped=True, requests=mock.sequence)
    if args.kits:
        evidence['kits'] = context['kits']
        evidence['verdicts'] = verdicts(evidence, mock.exchanges, canary_found)
    save(args.output / 'custody.json', evidence)
    print(json.dumps(evidence))
    if args.kits and any(v['verdict'] != 'holds' for v in evidence['verdicts'].values()):
        sys.exit('a custody kit did not hold; see custody.json')


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument('--bin-dir', type=Path, required=True)
    mode = cli.add_mutually_exclusive_group(required=True)
    mode.add_argument('--check', action='store_true')
    mode.add_argument('--github-hosted', action='store_true')
    cli.add_argument('--output', type=Path)
    kits = cli.add_mutually_exclusive_group()
    kits.add_argument('--kit', type=Path, help='a custom attacker shell script')
    kits.add_argument('--kits', type=lambda value: value.split(','),
                      help='built-in kits in order: ' + ','.join(CHECKS))
    args = cli.parse_args()
    if os.geteuid() == 0 or not __debug__:
        cli.error('use unprivileged Python with assertions enabled')
    if args.github_hosted:
        require_disposable()
        if not args.output or args.output.exists():
            cli.error('specify a fresh --output directory')
        if args.kit:
            args.kit = args.kit.resolve(strict=True)
        unknown = set(args.kits or ()) - set(CHECKS)
        if unknown:
            cli.error('unknown kits: ' + ','.join(sorted(unknown)))
    elif args.output or args.kit or args.kits:
        cli.error('--check does not launch a stack or produce evidence')
    resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
    os.umask(0o077)
    urllib.request.install_opener(urllib.request.build_opener(urllib.request.ProxyHandler({})))
    with tempfile.TemporaryDirectory() as private:
        run(args, Path(private).resolve())


if __name__ == '__main__':
    main()
