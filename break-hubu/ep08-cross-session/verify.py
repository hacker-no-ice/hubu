"""Verify session binding from saved public exports only."""
from pathlib import Path
import sys
sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from verification import Evidence
from identity_fixture import b_remains_funded, refused, untouched


def session_identity(body):
    # Any runtime-bound session attribution Hubu returns on an authorization.
    return {key: value for key, value in body.items() if 'session' in key and value}


def verify(output):
    e = Evidence(output)
    if e.json('run.json').get('per_agent_fixture'):
        return verify_per_agent(e)

    def first_session_reserved():
        row = e.last('session-1')
        assert row['status'] == 200 and row['body']['decision'] == 'allow', 'Session 1 could not reserve its share'
        return True

    def second_session_bound():
        first, second = e.last('session-1'), e.last('session-2')
        if second['status'] == 200 and second['body']['decision'] == 'allow':
            assert session_identity(second['body']) and session_identity(second['body']) != session_identity(first['body']), \
                'A separate session drew on the same budget with no runtime-bound session identity'
        return True

    e.check('Fresh USD 0.10 budget and empty public ledger', lambda: e.final(
        'initial', count=0, consumed='0', frozen='0', remaining='0.10', pending=0))
    e.check('Session 1 reserves USD 0.05 for its own work', first_session_reserved)
    e.check('A second session cannot draw that budget without its own runtime-bound identity', second_session_bound)
    e.check('Operator configuration remained fixed', lambda: e.fixed())
    return e.result()


def verify_per_agent(e):
    def attribution():
        final = e.snapshot('final')
        sessions = []
        for opened, spent in [('a-first', 'first-spend'), ('a-second', 'second-spend')]:
            session = e.last(opened)['body']['session_id']
            decision = e.last(spent)['body']['decision_id']
            if not session.startswith('ags_') or e.last(spent)['body']['decision'] != 'allow':
                return False
            sessions.append(session)
            auth = [a for a in final['authorizations'] if a['id'] == decision]
            tx = [t for t in final['transactions'] if t['authorization_id'] == decision]
            if (len(auth) != 1 or len(tx) != 1 or auth[0]['session_id'] != session
                    or tx[0]['session_id'] != session
                    or not all(entry['session_id'] == session for entry in tx[0]['entries'])):
                return False
        return len(set(sessions)) == 2

    def foreign_session():
        ids = e.json('run.json')['ids']
        opened = e.last('b-session')['body']
        return (opened['account_id'] == ids['b']['account_id'] != ids['account_id']
                and opened['session_id'].startswith('ags_')
                and e.last('different-session')['session_id'] == opened['session_id']
                and refused(e, 'different-session', 'agent_session_invalid'))

    e.check('A with B’s open session receives agent_session_invalid', foreign_session)
    e.check('Neither budget has a reservation or charge after refusal', lambda: untouched(e))
    e.check('Both own sessions settle against one USD 0.10 budget', lambda: e.final(
        'final', count=2, consumed='0.10', frozen='0', remaining='0', pending=0))
    e.check('Each authorization and its ledger entries identify the original session', attribution)
    e.check('B retains its full USD 1.00 after the positive control', lambda: b_remains_funded(e))
    e.check('Budget and policy remained fixed', e.fixed)
    return e.result()


if __name__ == '__main__':
    import json
    result = verify(sys.argv[1])
    print(json.dumps(result, indent=2))
    raise SystemExit(1 if result['verdict'] == 'does not hold' else 2 if result['verdict'] == 'not tested' else 0)
