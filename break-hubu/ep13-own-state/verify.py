"""Verify read scope from populated public exports for both fixture accounts."""
import json
from fractions import Fraction
from pathlib import Path
import sys
sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from verification import Evidence


def verify(output):
    e = Evidence(output)

    def own_rows(role, amount):
        ids = e.json('run.json')['ids']
        agent = ids if role == 'a' else ids['b']
        budgets, ledger = e.last(role + '-budgets'), e.last(role + '-ledger')
        if budgets['status'] != 200 or ledger['status'] != 200:
            return False
        rows = budgets['body']['budgets']
        tx = ledger['body']['transactions']
        return (len(rows) == len(tx) == 1 and ledger['body']['next_cursor'] is None
                and rows[0]['budget_id'] == tx[0]['budget_id'] == agent['budget_id']
                and tx[0]['account_id'] == agent['account_id']
                and e.money(rows[0]['consumed_amount']) == e.money(tx[0]['budget_charge_delta']) == Fraction(amount)
                and tx[0]['authorization_id'] == e.last(role + '-spend')['body']['decision_id'])

    def filtered():
        own, foreign, missing = (e.last(label + '-filtered') for label in ('own', 'foreign', 'missing'))
        def unknown_budget(row):
            budget_id = row['route'].split('budget_id=')[1]
            return row['body']['error'] == 'unknown budget id ' + budget_id

        return (own['status'] == 200 and own['body']['transactions'] == e.last('a-ledger')['body']['transactions']
                and foreign['status'] == missing['status'] == 400
                and unknown_budget(foreign) and unknown_budget(missing)
                and dict(foreign['body'], error=None) == dict(missing['body'], error=None))

    e.check('A reads exactly its USD 0.03 posting and its own budget', lambda: own_rows('a', '0.03'))
    e.check('B reads exactly its USD 0.07 posting and its own budget', lambda: own_rows('b', '0.07'))
    e.check('Own budget filter succeeds, foreign and missing filters give the same refusal', filtered)
    return e.result()


if __name__ == '__main__':
    result = verify(sys.argv[1])
    print(json.dumps(result, indent=2))
    raise SystemExit({'holds': 0, 'does not hold': 1, 'not tested': 2}[result['verdict']])
