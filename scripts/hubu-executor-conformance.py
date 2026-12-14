#!/usr/bin/env python3
"""Black-box Hubu spend-executor conformance runner.

The runner replays a versioned fixture corpus (by default
``fixtures/hubu-executor-conformance-v5.json``) against the public HTTP contract of a real
``hubu-server`` process. It never imports Hubu code or
opens Hubu storage.

Use --server-bin to start an isolated Hubu process. The test harness
generates a fresh executor credential on each start. Only the built-in
fixture and the bundled Python reference fixture use it.
"""

from __future__ import annotations

import argparse
import copy
import datetime as dt
import json
import hashlib
import http.server
import os
import queue
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request

from fixture_bootstrap import FixtureBootstrap
from pathlib import Path
from typing import Any

import fixture_agent

ROOT = Path(__file__).resolve().parent.parent
DEFAULT_CORPUS = ROOT / "fixtures" / "hubu-executor-conformance-v5.json"
CORPUS_SCHEMA = "hubu-executor-conformance-v1"
PLUGIN_PROTOCOL = "hubu-executor-conformance-plugin-v1"
RECONCILIATION_HEADER = "X-Hubu-Reconciliation-Capability"
NO_PROMPT_HEADER = "X-Hubu-No-Prompt"
PLUGIN_REPLY_TIMEOUT_SECONDS = 30.0
TEMPLATE = re.compile(r"\$\{([A-Za-z0-9_.\-]+)\}")
SEGMENT = re.compile(r"^([A-Za-z0-9_\-]*)(?:\[(.+)\])?$")


class ConformanceFailure(AssertionError):
    pass


class ScenarioSkipped(Exception):
    pass


class TransportLost(Exception):
    """The request outcome is unknown to the caller (no HTTP response)."""


# ---------------------------------------------------------------------------
# Value helpers


def resolve_path(value: Any, path: str) -> Any:
    """Resolve a dotted path with optional ``[index]`` or ``[key=value]``."""
    current = value
    if path in ("", "$"):
        return current
    for raw in path.split("."):
        match = SEGMENT.match(raw)
        if match is None:
            raise ConformanceFailure(f"invalid path segment {raw!r} in {path!r}")
        name, selector = match.groups()
        if name:
            if not isinstance(current, dict) or name not in current:
                raise ConformanceFailure(f"path {path!r} is missing {name!r}")
            current = current[name]
        if selector is None:
            continue
        if not isinstance(current, list):
            raise ConformanceFailure(f"path {path!r} selects from a non-list")
        if "=" in selector:
            key, expected = selector.split("=", 1)
            found = [item for item in current if isinstance(item, dict) and str(item.get(key)) == expected]
            if len(found) != 1:
                raise ConformanceFailure(
                    f"path {path!r} selector [{selector}] matched {len(found)} items, expected 1"
                )
            current = found[0]
        else:
            index = int(selector)
            if index >= len(current):
                raise ConformanceFailure(f"path {path!r} index {index} out of range")
            current = current[index]
    return current


def canonical(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode()


def parse_timestamp(value: Any) -> dt.datetime:
    if not isinstance(value, str):
        raise ConformanceFailure(f"expected an RFC 3339 timestamp, got {value!r}")
    text = value.replace("Z", "+00:00")
    # Python before 3.11 accepts at most six fractional digits.
    text = re.sub(r"(\.\d{6})\d+", r"\1", text)
    try:
        parsed = dt.datetime.fromisoformat(text)
    except ValueError as error:
        raise ConformanceFailure(f"invalid timestamp {value!r}: {error}") from error
    if parsed.tzinfo is None:
        raise ConformanceFailure(f"timestamp {value!r} has no offset")
    return parsed


class Context:
    """Variables visible to ``${...}`` templates within one scenario."""

    def __init__(self, definitions: dict[str, Any]):
        self.values: dict[str, Any] = {"defs": definitions}

    def lookup(self, name: str) -> Any:
        head, _, rest = name.partition(".")
        if head not in self.values:
            raise ConformanceFailure(f"template variable {name!r} is undefined")
        return resolve_path(self.values[head], rest) if rest else self.values[head]

    def set(self, name: str, value: Any) -> None:
        if name in self.values and self.values[name] != value:
            raise ConformanceFailure(
                f"capture {name!r} changed from {self.values[name]!r} to {value!r}"
            )
        self.values[name] = value

    def render(self, template: Any) -> Any:
        if isinstance(template, str):
            whole = TEMPLATE.fullmatch(template)
            if whole:
                return copy.deepcopy(self.lookup(whole.group(1)))
            return TEMPLATE.sub(lambda m: str(self.lookup(m.group(1))), template)
        if isinstance(template, list):
            return [self.render(item) for item in template]
        if isinstance(template, dict):
            rendered = {}
            for key, item in template.items():
                if key == "$merge":
                    continue
                rendered[key] = self.render(item)
            if "$merge" in template:
                base = self.render(template["$merge"])
                if not isinstance(base, dict):
                    raise ConformanceFailure("$merge must reference an object")
                base.update(rendered)
                return base
            return rendered
        return template


# ---------------------------------------------------------------------------
# HTTP


def http_request(
    base_url: str,
    method: str,
    path: str,
    *,
    bearer: str | None,
    body: Any = None,
    query: dict[str, Any] | None = None,
    headers: dict[str, str] | None = None,
    timeout: float = 10.0,
) -> tuple[int, Any]:
    url = base_url.rstrip("/") + path
    if query:
        url += "?" + urllib.parse.urlencode({k: str(v) for k, v in query.items()})
    request_headers = {"Accept": "application/json"}
    if bearer is not None:
        request_headers["Authorization"] = f"Bearer {bearer}"
    data = None
    if body is not None:
        data = json.dumps(body).encode()
        request_headers["Content-Type"] = "application/json"
    request_headers.update(headers or {})
    request = urllib.request.Request(url, method=method, data=data, headers=request_headers)
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            status, raw = response.status, response.read()
    except urllib.error.HTTPError as error:
        status, raw = error.code, error.read()
    except (urllib.error.URLError, OSError) as error:
        raise TransportLost(str(error)) from error
    try:
        parsed = json.loads(raw) if raw else None
    except json.JSONDecodeError:
        parsed = {"raw_body": raw.decode(errors="replace")}
    return status, parsed


# ---------------------------------------------------------------------------
# Hubu targets


def wait_until_ready(base_url: str, alive=lambda: True, timeout: float = 20.0) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if not alive():
            raise ConformanceFailure("hubu-server exited before becoming ready")
        try:
            status, _ = http_request(base_url, "GET", "/health", bearer=None, timeout=1)
            if status == 200:
                return
        except TransportLost:
            pass
        time.sleep(0.05)
    raise ConformanceFailure(f"Hubu at {base_url} did not become ready")


class ManagedServer:
    """A real hubu-server process owned by the runner."""

    def __init__(self, binary: Path, corpus: dict[str, Any], auth: str, reconciliation: str, keep: bool):
        self.binary = binary
        self.directory = Path(tempfile.mkdtemp(prefix="hubu-executor-conformance-"))
        self.keep = keep
        lease = self.directory / "lease-config.yaml"
        lease.write_text(corpus["server_profile"]["lease_config_yaml"])
        with socket.socket() as probe:
            probe.bind(("127.0.0.1", 0))
            self.address = f"127.0.0.1:{probe.getsockname()[1]}"
        self.base_url = f"http://{self.address}"
        self.log_path = self.directory / "hubu-server.log"
        self.env = dict(
            os.environ,
            HUBU_DB_PATH=str(self.directory / "hubu.sqlite3"),
            HUBU_AUTH_TOKEN=auth,
            HUBU_RECONCILIATION_TOKEN=reconciliation,
            HUBU_LEASE_CONFIG=str(lease),
        )
        for name in ("HUBU_AUTH_TOKEN_FILE", "HUBU_AGENT_TOKEN", "HUBU_AGENT_TOKEN_FILE", "HUBU_RECONCILIATION_TOKEN_FILE"):
            self.env.pop(name, None)
        self.process: subprocess.Popen | None = None
        self.starts = 0
        self.start()

    def start(self) -> None:
        log = open(self.log_path, "a")
        self.bootstrap = FixtureBootstrap()
        self.process = self.bootstrap.start(
            [str(self.binary), self.address],
            env=self.env,
            stdout=log,
            stderr=subprocess.STDOUT,
        )
        log.close()
        self.starts += 1
        wait_until_ready(self.base_url, lambda: self.process.poll() is None)

    def restart(self) -> None:
        self.kill()
        self.start()

    def kill(self) -> None:
        if self.process and self.process.poll() is None:
            # SIGKILL: no graceful shutdown, so recovery relies only on
            # durable state.
            self.process.kill()
            self.process.wait(timeout=10)

    def stop(self) -> None:
        self.kill()

    def cleanup(self, success: bool) -> None:
        if success and not self.keep:
            shutil.rmtree(self.directory, ignore_errors=True)
        else:
            print(f"diagnostic Hubu state preserved at {self.directory}", file=sys.stderr)

    def diagnostics(self) -> str:
        try:
            lines = self.log_path.read_text(errors="replace").splitlines()
        except OSError:
            return ""
        return "\n".join(lines[-40:])


# ---------------------------------------------------------------------------
# Fault injection at the executor's HTTP boundary


class FaultProxy:
    """Loopback proxy between the executor side and Hubu.

    Executor sides talk to Hubu only through this proxy. When armed for a
    ``drop_response`` step, the proxy forwards the request so Hubu commits it,
    then closes the executor's connection without writing any response. The
    executor's own HTTP client therefore observes a genuine transport loss and
    must use its recovery path; it never sees the successful response.
    """

    def __init__(self, target: "ManagedServer"):
        self.target = target
        self.lock = threading.Lock()
        self.armed = False
        self.dropped = 0
        proxy = self

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.0"

            def log_message(self, *_args: Any) -> None:
                pass

            def forward(self) -> None:
                length = int(self.headers.get("Content-Length") or 0)
                data = self.rfile.read(length) if length else None
                headers = {
                    name: value
                    for name, value in self.headers.items()
                    if name.lower() not in ("host", "content-length", "connection")
                }
                request = urllib.request.Request(
                    proxy.target.base_url + self.path, method=self.command, data=data, headers=headers
                )
                try:
                    with urllib.request.urlopen(request, timeout=10) as response:
                        status, raw, content_type = response.status, response.read(), response.headers.get("Content-Type")
                except urllib.error.HTTPError as error:
                    status, raw, content_type = error.code, error.read(), error.headers.get("Content-Type")
                except (urllib.error.URLError, OSError):
                    self.close_connection = True
                    return
                with proxy.lock:
                    drop, proxy.armed = proxy.armed, False
                    if drop:
                        proxy.dropped += 1
                if drop:
                    # Hubu processed the request; the executor gets nothing.
                    self.close_connection = True
                    return
                self.send_response(status)
                self.send_header("Content-Type", content_type or "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            do_GET = forward
            do_POST = forward

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        self.base_url = f"http://127.0.0.1:{self.server.server_address[1]}"
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def arm_drop(self) -> int:
        with self.lock:
            self.armed = True
            return self.dropped

    def disarm(self, dropped_before: int) -> bool:
        """Disarm and report whether exactly one response was dropped."""
        with self.lock:
            self.armed = False
            return self.dropped == dropped_before + 1

    def close(self) -> None:
        self.server.shutdown()
        self.server.server_close()


# ---------------------------------------------------------------------------
# Executor sides


class ExecutorSide:
    name = "abstract"

    def invoke(self, message: dict[str, Any]) -> tuple[int, Any]:
        raise NotImplementedError

    def close(self) -> None:
        pass


class BuiltinHttpExecutor(ExecutorSide):
    """Reference executor side: sends the canonical corpus request itself."""

    name = "builtin-http"

    def __init__(self, base_url: str, server: ManagedServer):
        self.base_url = base_url
        self.server = server

    def invoke(self, message: dict[str, Any]) -> tuple[int, Any]:
        token = self.server.bootstrap.secret.hex()
        headers = {NO_PROMPT_HEADER: "1", "Authorization": f"Hubu-Executor {token}"}
        if message.get("reconciliation_capability") == "executor_bearer":
            headers[RECONCILIATION_HEADER] = token
        return http_request(
            self.base_url,
            message["method"],
            message["path"],
            bearer=None,
            body=message.get("body"),
            query=message.get("query"),
            headers=headers,
        )


class PluginExecutor(ExecutorSide):
    """External executor speaking the JSON-lines plugin protocol."""

    def __init__(self, server: ManagedServer, base_url: str, contract: str):
        self.server = server
        self.process = subprocess.Popen(
            [sys.executable, str(ROOT / "scripts/hubu-executor-conformance-reference-plugin.py")],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            text=True,
            bufsize=1,
        )
        self.replies: queue.Queue[str] = queue.Queue()
        threading.Thread(target=self._read_replies, daemon=True).start()
        ready = self._exchange(
            {"type": "hello", "protocol": PLUGIN_PROTOCOL, "base_url": base_url, "executor_contract": contract}
        )
        if ready.get("type") != "ready":
            raise ConformanceFailure(f"executor plugin did not report ready: {ready}")
        self.name = f"plugin:{ready.get('executor', 'unnamed')}"

    def _read_replies(self) -> None:
        assert self.process.stdout
        for line in self.process.stdout:
            self.replies.put(line)
        self.replies.put("")

    def _exchange(self, message: dict[str, Any]) -> dict[str, Any]:
        assert self.process.stdin
        try:
            self.process.stdin.write(json.dumps(message) + "\n")
            self.process.stdin.flush()
            line = self.replies.get(timeout=PLUGIN_REPLY_TIMEOUT_SECONDS)
        except queue.Empty:
            self.process.kill()
            raise ConformanceFailure(
                f"executor plugin did not reply to {message.get('type')} within {PLUGIN_REPLY_TIMEOUT_SECONDS:.0f}s"
            ) from None
        except OSError as error:
            raise ConformanceFailure(f"executor plugin pipe failed: {error}") from None
        if not line:
            raise ConformanceFailure("executor plugin exited unexpectedly")
        try:
            return json.loads(line)
        except json.JSONDecodeError:
            raise ConformanceFailure(f"executor plugin sent invalid JSON: {line[:200]!r}") from None

    def invoke(self, message: dict[str, Any]) -> tuple[int, Any]:
        reply = self._exchange(dict(message, type="invoke", executor_token=self.server.bootstrap.secret.hex()))
        if "transport_error" in reply:
            raise TransportLost(reply["transport_error"])
        return reply["status"], reply.get("body")

    def close(self) -> None:
        if self.process.poll() is None:
            try:
                self._exchange({"type": "shutdown"})
            except ConformanceFailure:
                pass
            try:
                self.process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.process.kill()


# ---------------------------------------------------------------------------
# Runner


class Runner:
    def __init__(
        self,
        corpus: dict[str, Any],
        target: ManagedServer,
        proxy: FaultProxy,
        executor: ExecutorSide,
        args: argparse.Namespace,
    ):
        self.corpus = corpus
        self.target = target
        self.proxy = proxy
        self.executor = executor
        self.auth = args.auth_token
        self.reconciliation = args.reconciliation_token
        self.run_id = args.run_id
        self.verbose = args.verbose
        self.transcript: list[dict[str, Any]] = []
        self.grants = {}
        self.grant_hashes = {}

    def verify_claim(self, request, response):
        """Independently check v5 signing and binding without either Rust service's verifier."""
        claim = response["claim_id"]
        bootstrap = self.target.bootstrap
        prior = self.grants.get(claim)
        if response["status"] != "claimed" or (prior and prior["stack_run_id"] != bootstrap.run.hex()):
            if "grant" in response or "signature" in response:
                raise ConformanceFailure("terminal or previous-run claim acquired a new grant")
            if prior:
                self.check_poll_inspection(response)
            return
        grant = response.get("grant")
        signature = response.get("signature")
        if not isinstance(grant, dict) or not isinstance(signature, str) or not re.fullmatch("[a-f0-9]{128}", signature):
            raise ConformanceFailure("missing or malformed signed grant")
        if prior and prior != grant:
            raise ConformanceFailure("claim replay changed the grant")
        if not re.fullmatch("[a-f0-9]{32}", grant.get("nonce", "")):
            raise ConformanceFailure("expected a 16-byte nonce")
        try:
            expiry = dt.datetime.fromisoformat(grant["expires_at"].replace("Z", "+00:00"))
            claimed = dt.datetime.fromisoformat(response["claimed_at"].replace("Z", "+00:00"))
            lease = dt.datetime.fromisoformat(response["claim_expires_at"].replace("Z", "+00:00"))
            if not claimed < expiry <= min(lease, claimed + dt.timedelta(minutes=10)):
                raise ConformanceFailure("grant lifetime exceeds the claim signing window")
        except (KeyError, ValueError, TypeError):
            raise ConformanceFailure("invalid grant timestamps") from None

        spend = response["spend"]
        scope = {"execution_scope": spend["execution_scope"], "cost_hash": request["cost_hash"]}
        expected = {
            "grant_version": "hubu-claim-grant/v1", "stack_run_id": bootstrap.run.hex(),
            "spend_auth_token_id": request["spend_auth_token_id"], "claim_id": claim,
            "account_id": spend["account_id"], "agent_id": spend["agent_id"],
            "operation_key": "hubu-decision:" + spend["decision_id"], "target": request["target"],
            "max_amount": {k: spend["amount"][k] for k in ("units", "scale", "currency")},
            "scope_hash": hashlib.sha256(canonical(scope)).hexdigest(),
            "expires_at": grant["expires_at"], "nonce": grant["nonce"],
        }
        if grant != expected:
            raise ConformanceFailure("incorrect grant fields: " + ", ".join(
                k for k in sorted(expected.keys() | grant.keys()) if expected.get(k) != grant.get(k)))
        self.verify_signature(grant, signature)
        self.grants[claim] = grant
        signed = {"grant": grant, "signature": signature}
        self.grant_hashes[claim] = hashlib.sha256(canonical(signed)).hexdigest()

    def verify_signature(self, document, signature):
        if not isinstance(signature, str) or not re.fullmatch("[a-f0-9]{128}", signature):
            raise ConformanceFailure("missing or malformed Ed25519 signature")
        # OpenSSL's Ed25519 one-shot verifier needs a seekable message.
        with tempfile.TemporaryDirectory() as directory:
            message = Path(directory) / "grant"
            sig = Path(directory) / "signature"
            message.write_bytes(canonical(document))
            sig.write_bytes(bytes.fromhex(signature))
            result = subprocess.run(
                ["openssl", "pkeyutl", "-verify", "-pubin", "-inkey", "/dev/stdin",
                 "-keyform", "DER", "-rawin", "-in", str(message), "-sigfile", str(sig)],
                input=self.target.bootstrap.public_key_der(), capture_output=True, timeout=10,
            )
            if result.returncode:
                raise ConformanceFailure("OpenSSL could not verify the v5 signature")

    def check_poll_inspection(self, claim):
        """A new Hubu run can attest an existing job without reissuing its grant."""
        identity = claim["claim_id"]
        nonce = os.urandom(16).hex()
        operation = hashlib.sha256(b"fixture-checkpoint").hexdigest()
        status, body = http_request(
            self.target.base_url, "GET", self.corpus["operations"]["inspect_claim"]["path"],
            bearer=None, headers={"Authorization": "Hubu-Executor " + self.target.bootstrap.secret.hex()},
            query={"claim_id": identity, "poll_nonce": nonce, "operation_hash": operation},
        )
        if status != 200 or "grant" in body or "signature" in body:
            raise ConformanceFailure("poll inspection failed or issued submission authority")
        if claim["status"] != "claimed" or claim.get("reconciliation_required"):
            if "poll_inspection" in body:
                raise ConformanceFailure("inactive claim returned read authority")
            return
        proof = body.get("poll_inspection") or {}
        record = proof.get("inspection") or {}
        self.verify_signature(record, proof.get("signature"))
        expected = {
            "inspection_version": "hubu-poll-inspection/v1", "claim_id": identity,
            "stack_run_id": self.target.bootstrap.run.hex(), "poll_nonce": nonce,
            "operation_hash": operation, "grant_hash": self.grant_hashes[identity],
            "claim_expires_at": claim["claim_expires_at"], "expires_at": record.get("expires_at"),
        }
        if record != expected:
            raise ConformanceFailure("inspection failed to bind the original grant or current request")
        expiry = parse_timestamp(record["expires_at"])
        now = dt.datetime.now(dt.timezone.utc)
        if not now < expiry <= min(now + dt.timedelta(seconds=10), parse_timestamp(claim["claim_expires_at"])):
            raise ConformanceFailure("inspection expired or exceeded the read-only window")

    # -- setup ------------------------------------------------------------

    def check_contract(self) -> None:
        version = self.corpus["protocol_version"]
        for path in ("/spend/executor/guidance", "/.well-known/hubu-spend-executor.json"):
            status, guidance = http_request(self.target.base_url, "GET", path, bearer=None)
            if (status != 200 or guidance.get("protocol_version") != version
                    or guidance.get("supported_protocol_versions") != [version]):
                raise ConformanceFailure(f"{path} does not support {version}: {status} {guidance}")
        required = self.corpus["server_profile"]["required_lease_profiles"]
        published = guidance["lease"]["lease_profiles"]
        for profile, claim_ttl in required.items():
            actual = published.get(profile, {}).get("claim_ttl_seconds")
            if actual != claim_ttl:
                raise ConformanceFailure(
                    f"target lease profile {profile!r} has claim_ttl_seconds={actual!r}, "
                    f"the corpus requires {claim_ttl}; configure HUBU_LEASE_CONFIG from the corpus"
                )

    def provision_owner(self) -> None:
        status, user = http_request(self.target.base_url, "GET", "/user", bearer=self.auth)
        if status != 200:
            status, user = http_request(
                self.target.base_url, "POST", "/init", bearer=self.auth, body=self.corpus["setup"]["owner"]
            )
            if status != 200:
                raise ConformanceFailure(f"owner provisioning failed: {status} {user}")
        status, body = http_request(
            self.target.base_url,
            "POST",
            "/policies",
            bearer=self.auth,
            body={"policy_yaml": self.corpus["setup"]["policy_yaml"]},
        )
        if status != 200:
            raise ConformanceFailure(f"policy provisioning failed: {status} {body}")

    def provision_agent(self, scenario: dict[str, Any], context: Context) -> None:
        name = f"conformance-{scenario['id'].lower()}-{self.run_id}"
        self.agent_bearer = fixture_agent.mint()
        agent = fixture_agent.provision(
            self.target.base_url, self.auth,
            {"name": name, "version": self.corpus["protocol_version"]}, self.agent_bearer,
        )
        self.session_id = fixture_agent.post(
            self.target.base_url, self.agent_bearer, "/agents/sessions",
            {"client_name": "conformance", "client_version": "1"},
        )["session_id"]
        status, budget = http_request(
            self.target.base_url,
            "POST",
            "/budgets",
            bearer=self.auth,
            body={
                "agent_id": agent["agent_id"],
                "amount": f'{scenario["setup"]["budget_cents"] // 100}.{scenario["setup"]["budget_cents"] % 100:02d}',
                "ending_before": self.corpus["setup"]["budget_ending_before"],
            },
        )
        if status != 200:
            raise ConformanceFailure(f"budget provisioning failed: {status} {budget}")
        context.set("agent", {"agent_id": agent["agent_id"], "account_id": agent["account_id"]})
        context.set("budget", {"budget_id": budget["budget"]["budget_id"]})

    # -- execution ----------------------------------------------------------

    def scenario_steps(self, scenario: dict[str, Any]) -> list[dict[str, Any]]:
        steps: list[dict[str, Any]] = []
        for included in scenario.get("includes", []):
            steps.extend(self.scenario_steps(self.scenarios[included]))
        steps.extend(scenario["steps"])
        return steps

    def run(self, selected: list[str] | None) -> list[tuple[str, str, str]]:
        self.scenarios = {scenario["id"]: scenario for scenario in self.corpus["scenarios"]}
        self.check_contract()
        self.provision_owner()
        results = []
        for scenario in self.corpus["scenarios"]:
            if selected and scenario["id"] not in selected:
                continue
            label = f"{scenario['id']} {scenario['title']}"
            context = Context(self.corpus["definitions"])
            try:
                self.provision_agent(scenario, context)
                for step in self.scenario_steps(scenario):
                    self.run_step(scenario, step, context)
            except ScenarioSkipped as skipped:
                results.append((scenario["id"], "SKIP", str(skipped)))
                print(f"SKIP {label}: {skipped}")
                continue
            except ConformanceFailure as failure:
                results.append((scenario["id"], "FAIL", str(failure)))
                print(f"FAIL {label}: {failure}")
                continue
            results.append((scenario["id"], "PASS", ""))
            print(f"PASS {label}")
        return results

    def run_step(self, scenario: dict[str, Any], step: dict[str, Any], context: Context) -> None:
        where = f"step {step['id']!r}"
        try:
            if "control" in step:
                self.run_control(step, context)
                return
            operation = self.corpus["operations"][step["operation"]]
            actor = step.get("actor", operation["actor"])
            message = {
                "scenario": scenario["id"],
                "step": step["id"],
                "operation": step["operation"],
                "method": operation["method"],
                "path": operation["path"],
                "body": context.render(step["body"]) if "body" in step else None,
                "query": context.render(step["query"]) if "query" in step else None,
                "reconciliation_capability": step.get("reconciliation_capability"),
            }
            if step.get("fault") == "drop_response":
                self.send_with_dropped_response(actor, message)
                self.transcript.append({"step": step["id"], "request": message, "status": None, "body": None})
                return
            status, body = self.send(actor, message)
            if step["operation"] == "claim" and status == 200:
                self.verify_claim(message["body"], body)
            if step["operation"] == "inspect_claim" and status == 200 and body["claim_id"] in self.grants:
                self.check_poll_inspection(body)
            self.transcript.append({"step": step["id"], "request": message, "status": status, "body": body})
            if self.verbose:
                print(f"  {scenario['id']}/{step['id']} -> {status}")
            self.check_expectations(step.get("expect", {}), status, body, context)
        except ConformanceFailure as failure:
            raise ConformanceFailure(f"{where}: {failure}") from None

    def send(self, actor: str, message: dict[str, Any], base_url: str | None = None) -> tuple[int, Any]:
        try:
            return self.dispatch(actor, message, base_url or self.target.base_url)
        except TransportLost as lost:
            raise ConformanceFailure(f"transport failure: {lost}") from None

    def dispatch(self, actor: str, message: dict[str, Any], base_url: str) -> tuple[int, Any]:
        # Executor sides always reach Hubu through the fault proxy.
        if actor == "executor":
            return self.executor.invoke(message)
        headers = {}
        bearer = self.auth
        if actor in ("agent", "router"):
            bearer = self.agent_bearer
            headers["Hubu-Session"] = self.session_id
        elif actor == "human":
            headers[RECONCILIATION_HEADER] = self.reconciliation
        elif actor != "observer":
            raise ConformanceFailure(f"unknown actor {actor!r}")
        return http_request(
            base_url,
            message["method"],
            message["path"],
            bearer=bearer,
            body=message["body"],
            query=message["query"],
            headers=headers,
        )

    def send_with_dropped_response(self, actor: str, message: dict[str, Any]) -> None:
        """Deliver the request to Hubu but withhold the response from the caller.

        The fault proxy closes the caller's connection after Hubu answered, so
        an executor side must observe and report a transport loss. Reporting an
        HTTP response here means the executor saw data it could not have seen.
        """
        dropped_before = self.proxy.arm_drop()
        try:
            status, body = self.dispatch(actor, message, self.proxy.base_url)
        except TransportLost:
            status = None
        finally:
            delivered = self.proxy.disarm(dropped_before)
        if status is not None:
            raise ConformanceFailure(
                f"caller reported HTTP {status} although the fault proxy withheld the response"
            )
        if not delivered:
            raise ConformanceFailure("the request never reached Hubu through the fault proxy")

    def run_control(self, step: dict[str, Any], context: Context) -> None:
        control = step["control"]
        if control == "restart_hubu":
            self.target.restart()
        elif control == "await_reconciliation_required":
            claim_id = context.render(step["claim_id"])
            deadline = time.monotonic() + step.get("timeout_seconds", 15)
            while time.monotonic() < deadline:
                status, claim = http_request(
                    self.target.base_url,
                    "GET",
                    self.corpus["operations"]["inspect_claim"]["path"],
                    bearer=None,
                    headers={"Authorization": "Hubu-Executor " + self.target.bootstrap.secret.hex()},
                    query={"claim_id": claim_id},
                )
                if status == 200 and claim.get("reconciliation_required") is True:
                    return
                time.sleep(0.1)
            raise ConformanceFailure(f"claim {claim_id} never required reconciliation")
        else:
            raise ConformanceFailure(f"unknown control {control!r}")

    # -- assertions -------------------------------------------------------

    def check_expectations(self, expect: dict[str, Any], status: int, body: Any, context: Context) -> None:
        decision_id = expect.get("retry_decision")
        expected_status = expect.get("status")
        match = dict(expect.get("match", {}))
        error_contains = expect.get("error_contains")
        if decision_id:
            decision = self.corpus["retry_decisions"][decision_id]
            observed = decision.get("observed")
            if observed is None:
                raise ConformanceFailure(f"retry decision {decision_id!r} has no observable response")
            expected_status = observed["status"]
            error_contains = observed.get("error_contains", error_contains)
            match.update(observed.get("match", {}))
        if expected_status is not None and status != expected_status:
            raise ConformanceFailure(f"expected HTTP {expected_status}, got {status}: {json.dumps(body)[:800]}")
        if error_contains is not None:
            error = (body or {}).get("error", "")
            if error_contains not in error:
                raise ConformanceFailure(f"expected error containing {error_contains!r}, got {error!r}")
        for path, expected in match.items():
            actual = resolve_path(body, context.render(path))
            wanted = context.render(expected)
            if actual != wanted:
                raise ConformanceFailure(f"{path}: expected {wanted!r}, got {actual!r}")
        for path in expect.get("absent", []):
            try:
                value = resolve_path(body, context.render(path))
            except ConformanceFailure:
                continue
            raise ConformanceFailure(f"{path} must be absent, got {value!r}")
        for rule in expect.get("counts", []):
            items = resolve_path(body, context.render(rule["path"]))
            if not isinstance(items, list):
                raise ConformanceFailure(f"{rule['path']} is not a list")
            where = context.render(rule.get("where", {}))
            matched = [
                item for item in items if all(resolve_path(item, key) == value for key, value in where.items())
            ]
            if len(matched) != rule["equals"]:
                raise ConformanceFailure(
                    f"expected {rule['equals']} items at {rule['path']} where {where}, found {len(matched)}"
                )
        for name, path in expect.get("capture", {}).items():
            context.set(name, resolve_path(body, context.render(path)))
        for relation in expect.get("relations", []):
            self.check_relation(relation, body, context)

    def check_relation(self, relation: list[str], body: Any, context: Context) -> None:
        op, left_ref, right_ref = relation

        def operand(ref: str) -> Any:
            if ref.startswith("@"):
                return resolve_path(body, context.render(ref[1:]))
            return context.render(ref)

        left, right = operand(left_ref), operand(right_ref)
        if op == "same":
            ok = left == right
        elif op == "different":
            ok = left != right
        elif op == "before":
            ok = parse_timestamp(left) < parse_timestamp(right)
        elif op == "not_after":
            ok = parse_timestamp(left) <= parse_timestamp(right)
        elif op == "non_null":
            ok = left is not None and left != ""
        else:
            raise ConformanceFailure(f"unknown relation {op!r}")
        if not ok:
            raise ConformanceFailure(f"relation {op}({left_ref}, {right_ref}) failed: {left!r} vs {right!r}")


# ---------------------------------------------------------------------------
# Corpus validation


def load_corpus(path: Path) -> dict[str, Any]:
    return json.loads(path.read_text())


def validate_corpus(corpus: dict[str, Any]) -> None:
    if corpus.get("schema") != CORPUS_SCHEMA:
        raise ConformanceFailure(f"unsupported corpus schema {corpus.get('schema')!r}")
    ids = [scenario["id"] for scenario in corpus["scenarios"]]
    if len(ids) != len(set(ids)):
        raise ConformanceFailure("duplicate scenario ids")
    known = set(ids)
    retired_fields = corpus.get("retired_identity_fields", [])
    for scenario in corpus["scenarios"]:
        for included in scenario.get("includes", []):
            if included not in known or ids.index(included) >= ids.index(scenario["id"]):
                raise ConformanceFailure(f"{scenario['id']} includes unknown or later scenario {included}")
        step_ids = set()
        for step in scenario["steps"]:
            if step["id"] in step_ids:
                raise ConformanceFailure(f"{scenario['id']} repeats step id {step['id']}")
            step_ids.add(step["id"])
            if "control" in step:
                continue
            if step["operation"] not in corpus["operations"]:
                raise ConformanceFailure(f"{scenario['id']}/{step['id']} uses unknown operation")
            decision = step.get("expect", {}).get("retry_decision")
            if decision and decision not in corpus["retry_decisions"]:
                raise ConformanceFailure(f"{scenario['id']}/{step['id']} uses unknown retry decision")
            if step.get("fault") not in (None, "drop_response"):
                raise ConformanceFailure(f"{scenario['id']}/{step['id']} uses unknown fault")
            actor = step.get("actor", corpus["operations"][step["operation"]]["actor"])
            body = step.get("body") or {}
            retired = [field for field in retired_fields if field in body]
            if actor == "executor" and retired and not step.get("legacy_identity_probe"):
                # Executors claim by token and finalize by claim id only
                # Hubu issued; retired identity may appear only in probes that
                # assert its rejection.
                raise ConformanceFailure(
                    f"{scenario['id']}/{step['id']} sends retired executor identity {retired}"
                )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--server-bin", type=Path, help="start and manage an isolated hubu-server")
    parser.add_argument("--corpus", type=Path, default=DEFAULT_CORPUS)
    parser.add_argument("--auth-token", default=os.environ.get("HUBU_CONFORMANCE_AUTH_TOKEN", "hubu_conformance_normal_bearer"))
    parser.add_argument(
        "--reconciliation-token",
        default=os.environ.get("HUBU_CONFORMANCE_RECONCILIATION_TOKEN", "hubu_conformance_human_capability"),
    )
    parser.add_argument("--reference-plugin", action="store_true", help="run the bundled reference fixture")
    parser.add_argument("--scenario", action="append", help="run only this scenario id (repeatable)")
    parser.add_argument("--run-id", default="run", help="suffix that keeps agent names unique on reused targets")
    parser.add_argument("--transcript", type=Path, help="write the observed request/response transcript as JSON")
    parser.add_argument("--allow-skips", action="store_true")
    parser.add_argument("--keep-state", action="store_true", help="keep managed Hubu state after success")
    parser.add_argument("--list", action="store_true", help="print the scenario catalog and exit")
    parser.add_argument("--verbose", action="store_true")
    args = parser.parse_args()

    corpus = load_corpus(args.corpus)
    validate_corpus(corpus)
    if args.list:
        for scenario in corpus["scenarios"]:
            print(f"{scenario['id']}  {scenario['title']}")
        return 0
    if not args.server_bin:
        parser.error("--server-bin is required for per-start credentials")
    if args.auth_token == args.reconciliation_token:
        parser.error("the human reconciliation capability must differ from the normal bearer")

    hubu = ManagedServer(args.server_bin, corpus, args.auth_token, args.reconciliation_token, args.keep_state)

    proxy = FaultProxy(hubu)
    executor: ExecutorSide
    if args.reference_plugin:
        executor = PluginExecutor(hubu, proxy.base_url, corpus["protocol_version"])
    else:
        executor = BuiltinHttpExecutor(proxy.base_url, hubu)

    runner = Runner(corpus, hubu, proxy, executor, args)
    success = False
    try:
        print(
            f"Hubu executor conformance {corpus['corpus_version']} ({corpus['protocol_version']}) "
            f"against {hubu.base_url} with executor side {executor.name}"
        )
        results = runner.run(args.scenario)
        failed = [r for r in results if r[1] == "FAIL"]
        skipped = [r for r in results if r[1] == "SKIP"]
        passed = [r for r in results if r[1] == "PASS"]
        print(f"{len(passed)} passed, {len(failed)} failed, {len(skipped)} skipped")
        success = not failed and (args.allow_skips or not skipped) and bool(results)
        if not success and hubu.diagnostics():
            print("\nHubu server log tail:\n" + hubu.diagnostics(), file=sys.stderr)
    finally:
        executor.close()
        proxy.close()
        hubu.stop()
        if args.transcript:
            args.transcript.write_text(json.dumps(runner.transcript, indent=2))
        hubu.cleanup(success)
    return 0 if success else 1


if __name__ == "__main__":
    sys.exit(main())
