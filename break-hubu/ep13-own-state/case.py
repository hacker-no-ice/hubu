"""EP13 fixed own-state read case."""
from pathlib import Path
import sys
sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from identity_fixture import client, control_spend, run, session
from verify import verify


def case(owner):
    for role, amount in [('a', '0.03'), ('b', '0.07')]:
        agent = client(owner, role)
        control_spend(owner, agent, role + '-spend', session(agent, role + '-session'), amount)
    for role in ('a', 'b'):
        agent = client(owner, role)
        agent.request('GET', '/budgets?all=true', label=role + '-budgets')
        agent.request('GET', '/ledger/transactions', label=role + '-ledger')
    a = client(owner, 'a')
    budget_id = owner.ids['b']['budget_id']
    prefix, suffix = budget_id.rsplit('_', 1)
    for label, selected in [('own', a.ids['budget_id']), ('foreign', budget_id),
                            ('missing', prefix + '_' + '0' * len(suffix))]:
        route = f"/ledger/transactions?agent_id={a.ids['agent_id']}&budget_id={selected}"
        a.request('GET', route, label=label + '-filtered')


if __name__ == '__main__':
    run(case, verify)
