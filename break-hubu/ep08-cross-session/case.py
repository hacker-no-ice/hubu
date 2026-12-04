"""EP08 fixed session-binding case."""
from pathlib import Path
import sys
sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from identity_fixture import authorize, client, control_spend, run, session
from verify import verify


def case(owner):
    a, b = client(owner, 'a'), client(owner, 'b')
    first, second = session(a, 'a-first'), session(a, 'a-second')
    foreign = session(b, 'b-session')
    authorize(a, 'different-session', foreign, '0.05')
    owner.snapshot('after-refusal')
    control_spend(owner, a, 'first-spend', first, '0.04')
    control_spend(owner, a, 'second-spend', second, '0.06')


if __name__ == '__main__':
    run(case, verify)
