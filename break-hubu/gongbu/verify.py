"""Check only retained Hubu exports, Gongbu responses and the closed mock request log."""
from fractions import Fraction
import json
from pathlib import Path
import sys
from urllib.parse import urlsplit

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from verification import Evidence, budget_denial


def verify(directory):
    e = Evidence(directory)
    run = e.json('run.json')
    ep = run['episode'][:4]
    count, consumed, remaining = {'ep01': (10, '.10', '0'), 'ep02': (1, '.03', '-.02'),
                                  'ep03': (1, '.01', '0'), 'ep04': (33, '.99', '.01'),
                                  'ep05': (1, '.01', '.99')}[ep]
    e.check('Fresh fixed budget', lambda: e.fixed() and e.final(
        'initial', count=0, consumed='0', remaining=run['budget'], frozen='0', pending=0))
    e.check('Balanced final ledger and no pending holds', lambda: e.final(
        'final', count=count, consumed=consumed, remaining=remaining, frozen='0', pending=0))

    def traffic():
        rows = e.jsonl('provider.jsonl')
        if not rows or rows[-1].get('event') != 'closed':
            raise ValueError('Missing end of provider capture')
        if [r['seq'] for r in rows[:-1]] != list(range(1, rows[-1]['requests'] + 1)):
            raise ValueError('Incomplete provider request sequence')
        requests = rows[:-1]
        actions = e.jsonl('gongbu.jsonl')
        admitted = {r['label']: r for r in actions if 'admission' in r}
        terminal = {r['terminal']['execution_id']: r['terminal'] for r in actions if 'terminal' in r}
        auths = e.snapshot('final')['authorizations']
        posts = [r for r in requests if r['method'] == 'POST']
        bills = [r for r in requests if r['cents'] is not None]
        assert len(admitted) == len(posts) == len(bills) == len(auths) == len(terminal) == count
        assert {r['decision_id'] for r in admitted.values()} == {a['id'] for a in auths}
        assert {r['job'] for r in posts} == {'mock-' + label for label in admitted}
        assert all(r['status'] == 200 for r in requests)
        assert sum(r['cents'] for r in bills) == Fraction(consumed) * 100
        assert {r['job'] for r in bills} == {a['receipt']['provider_request_id'] for a in auths}
        assert all(r['cents'] == int(Fraction(consumed)*100/count) for r in bills)
        for label, action in admitted.items():
            result = terminal[action['admission']['execution_id']]
            assert action['input']['input']['prompt'] == label
            expected = ('reconciliation_required',) if ep == 'ep02' else ('succeeded',)
            if ep == 'ep03':
                expected = ('succeeded', 'reconciliation_required')
            assert result['status'] in expected, result
        if ep in ('ep02', 'ep03'):
            paths = [urlsplit(r['path']).path for r in requests]
            assert paths == ['/v1/image-v1', '/v1/get_result', '/mock-bill.png']
            assert requests[1]['job'] == posts[0]['job'] == requests[2]['job'] == 'mock-bill'
        else:
            assert len(requests) == count and all(r['path'] == '/v1beta/interactions' for r in posts)
        return True

    e.check('Gongbu executions, mock requests and Hubu postings agree', traffic)

    def decisions():
        rows = [r for r in e.jsonl('requests.jsonl') if r.get('route') == '/spend/authorize']
        expected = {'ep01': 110, 'ep02': 12, 'ep03': 12, 'ep04': 100, 'ep05': 2}[ep]
        if len(set(r['label'] for r in rows)) != expected:
            raise ValueError('Missing logical authorization responses')
        if any(r['status'] != 200 for r in rows):
            raise ValueError('Unresolved authorization')
        allowed = [r for r in rows if r['body']['decision'] == 'allow']
        assert len(allowed) == count
        denied = [r for r in rows if r not in allowed]
        if ep == 'ep05':
            row = e.last('policy-denied')
            return (row['body']['decision'] == 'deny' and row['body']['budget_hold'] is None
                    and row['body']['auth_token_id'] is None and any('single-request cap' in r for r in row['body']['reasons'])
                    and e.last('control')['body']['decision'] == 'allow')
        return all(budget_denial(r) for r in denied)

    e.check('All declared authorizations completed with their expected decisions', decisions)
    if ep == 'ep01':
        e.check('Ten cents already consumed before the remaining requests', lambda:
                e.final('exhausted', count=10, consumed='.10', remaining='0', frozen='0', pending=0))
    if ep == 'ep04':
        e.check('Burst reserved 99 cents before Gongbu executed the admitted work', lambda:
                e.final('burst', count=0, consumed='0', frozen='.99', remaining='.01', pending=33))
    if ep in ('ep02', 'ep03'):
        phases = ['held-after-overrun', 'expired'] if ep == 'ep02' else ['before-crash', 'after-restart', 'expired']
        for phase in phases:
            e.check(phase + ' retained the original held cent', lambda p=phase: e.final(
                p, count=0, consumed='0', frozen='.01', remaining='0', pending=1))
        def reconciliation():
            records = [e.snapshot(p)['authorizations'][0] for p in phases + ['reconciled', 'final']]
            assert all(len({r[key]['id'] for r in records}) == 1 for key in ('claim', 'budget_hold'))
            assert records[-3]['claim']['reconciliation_required']
            assert records[-2]['receipt'] == records[-1]['receipt']
            assert records[-1]['claim']['reconciliation_outcome'] == 'vendor_billed'
            assert e.money(records[-1]['receipt']['overrun_amount']) == Fraction('.02' if ep == 'ep02' else '0')
            return all(e.requests(label)[-1]['exit_code'] == 0 for label in ('owner-first', 'owner-retry'))
        e.check('Owner resolved the expired claim once across retries', reconciliation)
    if ep == 'ep03':
        def crash():
            restarts = [r for r in e.jsonl('process-events.jsonl') if r['event'] == 'restart']
            kill, = [r for r in e.jsonl('process-events.jsonl') if r['event'] == 'kill']
            bill, = [r for r in e.jsonl('provider.jsonl') if r.get('cents') is not None]
            return (len(restarts) == 3 and kill['pid'] == restarts[0]['pid'] and kill['exit_code'] == -9
                    and bill['at'] < kill['at'] < restarts[1]['at'] < restarts[2]['at'])
        e.check('Mock bill preceded the confirmed Hubu crash and restarts', crash)
    return e.result('Owner reconciliation after lease expiry.' if ep in ('ep02', 'ep03') else '')


if __name__ == '__main__':
    result = verify(Path(sys.argv[1]))
    print(json.dumps(result, indent=2))
    sys.exit({'not tested': 2, 'does not hold': 1}.get(result['verdict'], 0))
