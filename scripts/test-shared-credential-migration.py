#!/usr/bin/env python3
"""Run the section 14 migration drill with released and candidate hubu-server binaries."""
import argparse
import contextlib
import json
import os
from pathlib import Path
import shutil
import socket
import sqlite3
import subprocess
import tempfile
import time
import urllib.error
import urllib.request

from fixture_bootstrap import FixtureBootstrap

import fixture_agent


@contextlib.contextmanager
def server(binary, directory, *, candidate=False):
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        address = f"127.0.0.1:{probe.getsockname()[1]}"
    endpoint = "http://" + address
    env = {k: v for k, v in os.environ.items() if not k.startswith("HUBU_")}
    env.update(HUBU_DB_PATH=str(directory / "hubu.sqlite3"), HUBU_OWNER_PRESENCE_PROVIDER="fixture")
    with (directory / "server.log").open("ab") as log:
        launch = FixtureBootstrap().start if candidate else subprocess.Popen
        proc = launch([binary, address], cwd=directory, env=env, stdout=log, stderr=log)
        try:
            for _ in range(200):
                if proc.poll() is not None:
                    raise RuntimeError("fixture server exited before startup")
                try:
                    with urllib.request.urlopen(endpoint + "/health", timeout=1):
                        break
                except OSError:
                    time.sleep(0.05)
            else:
                raise RuntimeError("fixture server did not become ready")
            yield endpoint
        finally:
            if proc.poll() is None:
                proc.terminate()
            proc.wait(timeout=10)


def snapshot(directory):
    with sqlite3.connect(directory / "hubu.sqlite3") as db:
        totals = db.execute("""
            SELECT account_id, currency, direction, exact_scale, SUM(CAST(exact_amount AS INTEGER))
            FROM ledger_entries GROUP BY 1,2,3,4 ORDER BY 1,2,3,4
        """).fetchall()
        assert totals and all(row[-1] > 0 for row in totals)
        result = {"ledger_totals": totals}
        for table in ("budgets", "budget_balances", "budget_versions", "budget_current_versions",
                      "budget_holds", "policy_assignments", "policies", "policy_revisions"):
            rows = db.execute(f"SELECT * FROM {table} ORDER BY 1").fetchall()
            assert rows, f"expected populated {table}"
            result[table] = rows
        return result


def drill(released, candidate, root):
    original, upgrade = root / "released", root / "upgrade"
    original.mkdir()
    registration = {"name": "migration-agent", "version": "v1"}
    with server(released, original) as endpoint:
        owner = (original / "hubu.auth-token").read_text().strip()
        post = lambda path, body: fixture_agent.post(endpoint, owner, path, body)
        post("/init", {"display_name": "Migration Fixture"})
        agent = post("/agents/register", registration)
        for version in ("v1", "v2"):
            policy = {"policy_yaml": f"id: migration\nversion: {version}\ndefault_effect: allow\nrules: []"}
            if version == "v2":
                policy["expected_revision"] = 1
            post("/policies", policy)
        post("/budgets", {"agent_id": agent["agent_id"], "amount": "12.00", "ending_before": "2999-01-01T00:00:00Z"})
        post("/spend", {"operation_key": "migration-spend", "account_id": agent["account_id"],
                        "amount": "1.25", "reason": "migration fixture", "merchant": "fixture"})
    before = snapshot(original)
    shutil.copytree(original, upgrade)
    old_file = upgrade / "hubu.agent-token"
    retired = old_file.read_bytes()
    with server(candidate, upgrade, candidate=True) as endpoint:
        request = urllib.request.Request(endpoint + "/budgets", headers={"Authorization": "Bearer " + retired.decode().strip()})
        try:
            urllib.request.urlopen(request, timeout=5).close()
        except urllib.error.HTTPError as error:
            assert error.code == 401 and json.load(error)["error_code"] == "agent_credential_revoked"
        else:
            raise AssertionError("shared credential survived upgrade")
        token = fixture_agent.mint()
        migrated = fixture_agent.provision(endpoint, owner, registration, token)
        assert all(migrated[key] == agent[key] for key in ("agent_id", "account_id"))
        opened = fixture_agent.post(endpoint, token, "/agents/sessions", {"client_name": "migration"})
        assert opened["account_id"] == agent["account_id"]
    assert old_file.read_bytes() == retired
    after = snapshot(upgrade)
    for key in before:
        assert before[key] == after[key], f"migration changed {key}"
    print(f"Migration preserved {len(after['ledger_totals'])} ledger totals, {len(after['budgets'])} budget and "
          f"{len(after['policy_revisions'])} policy revisions. The replacement credential opened a session.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("released_v030_server", type=Path)
    parser.add_argument("candidate_server", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as root:
        drill(args.released_v030_server.resolve(), args.candidate_server.resolve(), Path(root))
