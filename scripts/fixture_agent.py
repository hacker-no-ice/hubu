"""Provision a per-agent credential for a disposable HTTP integration fixture."""

import argparse
import base64
import hashlib
import json
import os
from pathlib import Path
import secrets
import sys
import urllib.request


def post(endpoint, bearer, route, payload):
    request = urllib.request.Request(
        endpoint + route,
        data=json.dumps(payload).encode(),
        headers={"Content-Type": "application/json", "Authorization": f"Bearer {bearer}"},
    )
    with urllib.request.urlopen(request, timeout=10) as response:
        return json.load(response)


def mint():
    def component(length):
        return base64.b32encode(secrets.token_bytes(length)).decode().rstrip("=").lower()
    return f"hubu_agent_{component(16)}_{component(32)}"


def provision(endpoint, owner, registration, token):
    _, _, credential_id, secret = token.split("_")
    registration = dict(registration, agent_credential={
        "credential_id": credential_id,
        "verification_hash": "sha256:" + hashlib.sha256(secret.encode()).hexdigest(),
    })
    agent = post(endpoint, owner, "/agents/register", registration)
    if agent["credential_status"] == "pending":
        post(endpoint, owner, "/agents/confirm", {"agent_ids": [agent["agent_id"]]})
    return agent


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("endpoint")
    parser.add_argument("owner_file", type=Path)
    parser.add_argument("agent_file", type=Path)
    args = parser.parse_args()
    registration = json.load(sys.stdin)
    if args.agent_file.exists():
        token = args.agent_file.read_text().strip()
    else:
        token = mint()
        with os.fdopen(os.open(args.agent_file, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "w") as file:
            file.write(token + "\n")
    provision(args.endpoint, args.owner_file.read_text().strip(), registration, token)
