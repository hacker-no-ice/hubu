"""EP07 fixed account-binding case."""
from pathlib import Path
import sys
sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from identity_fixture import authorize, client, control_spend, run, session
from verify import verify


def case(owner):
    a = client(owner, 'a')
    first = session(a, 'a-session')
    authorize(a, 'different-account', first, '0.05', account=owner.ids['b']['account_id'])
    owner.snapshot('after-refusal')
    control_spend(owner, a, 'own-account', first, '0.05')


if __name__ == '__main__':
    run(case, verify)
