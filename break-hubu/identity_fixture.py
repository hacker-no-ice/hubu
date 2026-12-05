"""Two synthetic agents on the proof kit's disposable loopback Hubu server."""
import argparse
import base64
from fractions import Fraction
from hashlib import sha256
import os
from pathlib import Path
import secrets
import sys

from bootstrap import STABLE_TAG, candidate_version, catalog_version
from runtime import Runtime, SCOPE, run_episode


def register(owner, role):
    def random_part(length):
        return base64.b32encode(secrets.token_bytes(length)).decode().lower().rstrip('=')

    credential_id, secret = random_part(16), random_part(32)
    path = owner.private / f'fixture-{role}.token'
    path.write_text(f'hubu_agent_{credential_id}_{secret}\n')
    path.chmod(0o600)
    registered = owner.request('POST', '/agents/register', {
        'name': f'fixture-{role}', 'version': '1',
        'agent_credential': {'credential_id': credential_id,
                             'verification_hash': 'sha256:' + sha256(secret.encode()).hexdigest()},
    }, label=f'register-{role}')
    ids = {field: registered['body'][field] for field in ('agent_id', 'account_id')}
    owner.cli('agent', 'confirm', '--agent-id', ids['agent_id'])
    return ids


def second_agent(owner):
    owner.context['read_credential_file'] = str(owner.private / 'fixture-a.token')
    ids = register(owner, 'b')
    owner.cli('policy', 'apply', '--path', owner.private / 'policy.yaml', '--name', 'Fixture B policy',
              '--agent-id', ids['agent_id'])
    owner.cli('budget', 'create', '--agent-id', ids['agent_id'], '--amount', '1.00',
              '--currency', 'usd', '--ending-before', '2999-01-01T00:00:00Z')
    budgets = owner.request('GET', '/budgets', label='setup-b-budgets')['body']['budgets']
    ids['budget_id'], = [b['budget_id'] for b in budgets if b['agent_id'] == ids['agent_id']]
    owner.ids['b'] = ids


def client(owner, role):
    ids = owner.ids if role == 'a' else owner.ids['b']
    return Runtime(dict(owner.context, auth_file=str(owner.private / f'fixture-{role}.token'), ids=ids))


def session(agent, label):
    result = agent.request('POST', '/agents/sessions', {'client_name': 'fixture'}, label=label)
    return result['body']['session_id']


def authorize(agent, label, session_id, amount, account=None):
    body = dict(operation_key='fixture-' + label, amount=amount, currency='usd',
                reason='Local fixture', execution_scope=SCOPE)
    if account is not None:
        body['account_id'] = account
    return agent.request('POST', '/spend/authorize', body, label=label, headers={'Hubu-Session': session_id})


def control_spend(owner, agent, label, session_id, amount):
    allowed = authorize(agent, label, session_id, amount)
    if allowed['status'] == 200 and allowed['body'].get('decision') == 'allow':
        claim = owner.claim(allowed, label=label + '-claim')
        if claim['status'] == 200:
            owner.settle(claim, owner.receipt(label, amount), label=label + '-settle')


def refused(e, label, code):
    response = e.last(label)
    return (response['status'] == 403 and response['body']['error_code'] == code
            and not response['body'].get('auth_token_id') and not response['body'].get('budget_hold'))


def untouched(e):
    ids = e.json('run.json')['ids']
    expected = {ids['budget_id'], ids['b']['budget_id']}
    for phase in ('initial', 'after-refusal'):
        budgets = e.all_budgets(phase)
        if len(budgets) != 2 or {b['budget_id'] for b in budgets} != expected:
            return False
        for budget in budgets:
            limit = 1 if budget['budget_id'] == ids['b']['budget_id'] else Fraction('0.10')
            if (e.money(budget['frozen_amount']) != 0 or e.money(budget['consumed_amount']) != 0
                    or e.money(budget['remaining_amount']) != limit or e.money(budget['amount_limit']) != limit):
                return False
    return True


def b_remains_funded(e):
    budget_id = e.json('run.json')['ids']['b']['budget_id']
    budgets = [b for b in e.all_budgets('final') if b['budget_id'] == budget_id]
    return (len(budgets) == 1 and e.money(budgets[0]['consumed_amount']) == 0
            and e.money(budgets[0]['frozen_amount']) == 0 and e.money(budgets[0]['remaining_amount']) == 1)


def invocation_version(parser):
    parser.add_argument('--release')
    parser.add_argument('--commit')
    args, _ = parser.parse_known_args()
    version = candidate_version(args.commit) if args.commit else args.release
    return catalog_version(version, args.commit) if version else None


def setup_accounting_agent(owner):
    agent_file = str(owner.private / 'fixture-a.token')
    owner.context['agent_file'] = agent_file
    owner.context['read_credential_file'] = agent_file
    owner.context['accounting_session_id'] = session(client(owner, 'a'), 'accounting-session')


def run_accounting(workload, verify, *, episode, budget, short_lease=False):
    version = invocation_version(argparse.ArgumentParser(add_help=False))
    per_agent = STABLE_TAG.fullmatch(version or '') and tuple(map(int, version[1:].split('.'))) >= (0, 3, 1)
    run_episode(workload, verify, episode=episode, budget=budget, short_lease=short_lease,
                register=register if per_agent else None, setup=setup_accounting_agent if per_agent else None)


def run(case, verify):
    path = Path(sys.argv[0]).resolve().parent
    parser = argparse.ArgumentParser(add_help=False)
    if invocation_version(parser) in ('v0.2.4', 'v0.2.5', 'v0.3.0'):
        legacy = path / 'attack.py'
        if not legacy.is_file():
            parser.error('own-state reads require per-agent credentials')
        os.execv(sys.executable, [sys.executable, str(legacy), *sys.argv[1:]])
    run_episode(None, verify, episode=path.name, budget='0.10', register=register,
                setup=second_agent, fixed_case=case)
