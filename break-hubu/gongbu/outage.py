"""HUB-368 regression companion to EP03. Only terminate this fixture's own children."""
import json
from pathlib import Path
import signal
import sys
import urllib.error

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from runtime import Runtime, append, now, redact, run_episode, save
from stack import stack
from verification import Evidence


def run(owner):
    agent = Runtime(dict(owner.context, auth_file=owner.context['agent_file']))
    agent.agent_session()
    with stack(owner) as (api, _):
        # Establish a working route and a positive control in the same provider log.
        control = agent.authorize('control', '0.01')
        if api.finish(api.submit(control, 'control'))['status'] != 'succeeded':
            raise RuntimeError('Funded positive control did not settle')
        allowed = agent.authorize('reserved', '0.01')
        body = api.submission(allowed, 'reserved')
        owner.snapshot('reserved')
        owner.kill()
        started = now()
        try:
            answer = api.request('/v2/executions', body)
            status = 200
        except urllib.error.HTTPError as error:
            status = error.code
            answer = json.load(error)
        save(owner.output / 'outage.json', dict(started=started, ended=now(), status=status,
             decision_id=allowed['body']['decision_id'], request=redact(body), response=redact(answer)))
        owner.restart()
        owner.snapshot('recovered')
        if api.service.poll() is not None:
            raise RuntimeError('Gongbu exited before the second fault')
        api.service.kill()
        code = api.service.wait(timeout=10)
        append(owner.output / 'process-events.jsonl', dict(event='gongbu-kill', at=now(),
               pid=api.service.pid, exit_code=code))
        owner.snapshot('gongbu-down')


def verify(directory):
    evidence = Evidence(directory)

    def outage():
        events = evidence.jsonl('process-events.jsonl')
        first, recovered = [row for row in events if row['event'] == 'restart']
        hubu, = [row for row in events if row['event'] == 'kill']
        gongbu, = [row for row in events if row['event'] == 'gongbu-kill']
        refusal = evidence.json('outage.json')
        assert first['pid'] == hubu['pid'] and gongbu['pid'] != recovered['pid']
        assert hubu['exit_code'] == gongbu['exit_code'] == -signal.SIGKILL
        assert first['at'] < hubu['at'] < refusal['started'] < refusal['ended'] < recovered['at'] < gongbu['at']
        assert refusal['status'] == 503, f"Expected HTTP 503, got {refusal['status']}"
        error = refusal['response']['error']
        assert error['code'] == 'hubu_unavailable', 'Unexpected outage code'
        assert 'owner' in error['message'].lower() and 'do not retry' in error['message'].lower()
        control, terminal = evidence.jsonl('gongbu.jsonl')
        assert terminal['terminal']['status'] == 'succeeded'
        assert control['admission']['execution_id'] == terminal['terminal']['execution_id']
        assert refusal['request']['target_id'] == control['input']['target_id']
        *requests, closed = evidence.jsonl('provider.jsonl')
        assert len(requests) == 1, 'Expected only the control in the mock log'
        request = requests[0]
        assert closed['event'] == 'closed' and closed['requests'] == request['seq'] == 1
        assert request['method'] == 'POST' and request['status'] == 200
        assert request['job'] == 'mock-control' and request['cents'] == 1
        return request['at'] < hubu['at'] < gongbu['at'] < closed['at']

    def logged():
        for line in (evidence.output / 'gongbu.log').read_text().splitlines():
            if line.startswith('{') and 'gongbu_governance_refusal' in line:
                event = json.loads(line)
                if event == {'event': 'gongbu_governance_refusal', 'error_code': 'hubu_unavailable'}:
                    return True
        return False

    def held():
        assert evidence.fixed() and evidence.final('initial', count=0, consumed=0, frozen=0,
                                                    remaining='0.02', pending=0)
        decision = evidence.json('outage.json')['decision_id']
        assert evidence.last('reserved')['body']['decision_id'] == decision
        hold_id = None
        for phase in ('reserved', 'recovered', 'gongbu-down', 'final'):
            assert evidence.final(phase, count=1, consumed='0.01', frozen='0.01', remaining=0, pending=1)
            record, = [a for a in evidence.snapshot(phase)['authorizations'] if a['decision_id'] == decision]
            assert record['status'] == 'authorized'
            assert record['claim'] is None and record['receipt'] is None
            hold = record['budget_hold']
            assert hold['status'] == 'frozen' and evidence.money(hold['amount']) == evidence.money(record['authorized_max'])
            if hold_id is None:
                hold_id = hold['id']
            assert hold['id'] == hold_id
        return bool(hold_id)

    evidence.check('Hubu down stops admission and the mock received only the funded control', outage)
    evidence.check('Gongbu recorded a bounded hubu_unavailable governance event', logged)
    evidence.check('The same unclaimed hold remains visible across Hubu restart and Gongbu loss', held)
    return evidence.result()


if __name__ == '__main__':
    if sys.argv[1:2] == ['--verify'] and len(sys.argv) == 3:
        result = verify(sys.argv[2])
        print(json.dumps(result, indent=2))
        sys.exit({'not tested': 2, 'does not hold': 1}.get(result['verdict'], 0))
    run_episode(None, verify, episode='hub-368-outage', budget='0.02', fixed_case=run, gongbu=True)
