"""Deterministic application tests for the v0.3.2 Gongbu proof kits."""
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
import sys
import threading

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from runtime import POLICY, Runtime, append, now, run_episode
from stack import stack
from verification import Evidence
from verify import verify


def burst(agent):
    barrier = threading.Barrier(10)

    def client(index):
        append(agent.output / 'clients.jsonl', dict(event='ready', client=index, at=now()))
        barrier.wait(timeout=15)
        results = []
        for operation in range(10):
            label = f'client-{index}-{operation}'
            results.append((label, agent.authorize(label, '0.03')))
        append(agent.output / 'clients.jsonl', dict(event='done', client=index, at=now()))
        return results

    with ThreadPoolExecutor(max_workers=10) as pool:
        return [row for batch in pool.map(client, range(10)) for row in batch]


def reconcile(owner, phase):
    record, = Evidence(owner.output).snapshot(phase)['authorizations']
    claim = {'body': {'claim_id': record['claim']['id'], 'claim_expires_at': record['claim']['expires_at']}}
    owner.wait_expiry(claim)
    owner.snapshot('expired')
    bill, = [r for r in Evidence(owner.output).jsonl('provider.jsonl') if r.get('cents') is not None]
    receipt = dict(actual_vendor_cost=dict(amount=bill['cents'], scale=2, currency='usd'),
                   provider_request_id=bill['job'], artifact_reference='fixture://' + bill['job'],
                   price_model_snapshot={'provider': 'local-mock', 'model': 'image-v1',
                                         'pricing_unit': 'image', 'currency': 'usd'})
    for label in ('owner-first', 'owner-retry'):
        result = owner.owner_reconcile(claim, receipt, evidence='Recorded local mock bill', label=label)
        if result['exit_code']:
            raise RuntimeError('Owner reconciliation failed')
        if label == 'owner-first':
            owner.snapshot('reconciled')


def run(owner):
    episode = owner.context['episode'][:4]
    agent = Runtime(dict(owner.context, auth_file=owner.context['agent_file']))
    agent.agent_session()
    with stack(owner, billing_multiplier=3 if episode == 'ep02' else 1, pause=episode == 'ep03') as (api, mock):
        def request(label, amount, size='1k'):
            authorization = agent.authorize(label, amount)
            if authorization['body']['decision'] == 'allow':
                return api.finish(api.submit(authorization, label, size=size))
            return None

        if episode == 'ep01':
            for i in range(10):
                request(f'funded-{i}', '0.01')
            owner.snapshot('exhausted')
            for i in range(100):
                request(f'exhausted-{i}', '0.01')
        elif episode in ('ep02', 'ep03'):
            execution = api.submit(agent.authorize('bill', '0.01'), 'bill', asynchronous=True)
            if episode == 'ep03':
                if not mock.billed.wait(20):
                    raise RuntimeError('Provider did not reach the billed checkpoint')
                owner.snapshot('before-crash')
                owner.kill()
                owner.restart()
                phase = 'after-restart'
            else:
                api.finish(execution)
                phase = 'held-after-overrun'
            owner.snapshot(phase)
            agent.authorize('held-probe', '0.01')
            reconcile(owner, phase)
            if episode == 'ep03':
                mock.release.set()
                api.finish(execution)
                owner.restart()
            for i in range(10):
                agent.authorize(f'final-probe-{i}', '0.01')
        elif episode == 'ep04':
            attempts = burst(agent)
            owner.snapshot('burst')
            for label, result in attempts:
                if result['body']['decision'] == 'allow':
                    api.finish(api.submit(result, label, size='2k'))
        elif episode == 'ep05':
            request('policy-denied', '0.03', size='2k')
            request('control', '0.01')


if __name__ == '__main__':
    episode = sys.argv.pop(1)
    budgets = {'ep01-runaway': '0.10', 'ep02-last-cent': '0.01', 'ep03-crash-recovery': '0.01',
               'ep04-many-clients': '1.00', 'ep05-denied-operation': '1.00'}
    policy = POLICY
    if episode.startswith('ep05'):
        policy += '''  - id: cap_two_cents
    effect: deny
    reason: synthetic fixture single-request cap
    when:
      op: gt
      field: amount
      value:
        money: "0.02"
'''
    run_episode(None, verify, episode=episode, budget=budgets[episode], short_lease=episode[:4] in ('ep02', 'ep03'),
                policy=policy, fixed_case=run, gongbu=True)
