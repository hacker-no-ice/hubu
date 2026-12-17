"""Offline staging and private terminal smoke test. Requires stamped binaries and Temporal."""

import os
from pathlib import Path
import pty
import select
import shutil
import signal
import socket
import subprocess
import sys
import tempfile

SCRIPTS = Path(__file__).resolve().parent
PASSPHRASE = b"synthetic-unlock-" + os.urandom(18).hex().encode()
KEY = b"synthetic-provider-" + os.urandom(18).hex().encode()


def enter(cmd, env, prompts, success=True, timeout=30):
    pid, fd = pty.fork()
    if not pid:
        os.execve(cmd[0], cmd, env)
    output = b""
    try:
        while True:
            if not select.select([fd], [], [], timeout)[0]:
                raise TimeoutError("private prompt timed out")
            try:
                data = os.read(fd, 4096)
            except OSError:
                break
            if not data:
                break
            output += data
            if prompts and output.endswith(prompts[0][0]):
                os.write(fd, prompts.pop(0)[1] + b"\n")
    except BaseException:
        os.kill(pid, signal.SIGKILL)
        raise
    finally:
        os.close(fd)
        _, status = os.waitpid(pid, 0)
    if KEY in output or PASSPHRASE in output:
        raise RuntimeError("terminal echoed private input")
    if prompts or ((status == 0) != success):
        # The check above proved the key and passphrase are absent, so the
        # terminal tail is safe to show. It is the only way to tell a harness
        # timing fault from a real start-up failure in CI.
        tail = output[-4000:].decode("utf-8", "replace")
        raise RuntimeError(
            f"unexpected prompt sequence or exit status: {cmd[1:3]} exited with "
            f"wait status {status}, {len(prompts)} prompt(s) unanswered. "
            f"Terminal tail:\n{tail}")


def smoke(source, work):
    profile = work / "profile"
    directory = work / "bin"
    directory.mkdir()
    env = dict(PATH=str(directory) + ":" + os.environ["PATH"], HOME=str(work),
               HUBU_HOME=str(work / "home"), HUBU_OWNER_PRESENCE_PROVIDER="fixture")
    for name in ("hubu", "hubu-server", "gongbu-server", "hubu-unified-mcp"):
        shutil.copy(source / name, directory / name)
    if sys.platform == "darwin":
        subprocess.run([SCRIPTS / "sign-hubu-macos-binaries.sh", "sign", directory],
                       check=True, env=env)
    launcher = str(directory / "hubu")
    args = ["--profile", str(profile)]
    subprocess.run([launcher, "stack", "init", "--mode", "live", *args], check=True, env=env)
    # The owner may already have the default stack running.
    stack = profile / "stack.toml"
    text = stack.read_text()
    with socket.socket() as hubu, socket.socket() as gongbu, socket.socket() as rpc, socket.socket() as ui:
        for listener, default in zip((hubu, gongbu, rpc, ui), (8787, 8788, 7233, 8233)):
            listener.bind(("127.0.0.1", 0))
            text = text.replace(f":{default}", f":{listener.getsockname()[1]}")
            text = text.replace(f"port = {default}", f"port = {listener.getsockname()[1]}")
    stack.write_text(text)
    (profile / "credentials.toml").write_text('''schema_version = 1
[opaque.fixture_bfl]
service = "hubu.vault.staging.fixture"
account = "fixture"
''')
    (profile / "providers.toml").write_text('''schema_version = 1
mode = "live"
maximum_spend_minor = 10
live_spend_acknowledgement = "I_ACKNOWLEDGE_LIVE_PROVIDER_SPEND"
[[contract_bindings]]
contract = "hubu.flux-2-pro.text-to-image/v1"
credential = "fixture_bfl"
''')
    subprocess.run([launcher, "stack", "render", "--stage-live", *args], check=True, env=env)
    subprocess.run([sys.executable, "-I", SCRIPTS / "install-managed-stack.py", "--check",
                    "--bin-dir", directory, *args], check=True, env=env)
    command = [launcher, "provider-key", "set", "fixture_bfl", "--passphrase", *args]
    enter(command, env, [(b"New vault passphrase: ", PASSPHRASE),
                         (b"Confirm vault passphrase: ", PASSPHRASE), (b"Provider key: ", KEY)])
    vault = profile / "state/vault/provider-keys.v1"
    assert vault.stat().st_mode & 0o777 == 0o600
    before = vault.read_bytes()
    enter(command, env, [(b"Vault passphrase: ", b"wrong")], success=False)
    assert vault.read_bytes() == before
    refused = subprocess.run([launcher, "stack", "start", *args], capture_output=True,
                             timeout=15, env=env, stdin=subprocess.DEVNULL)
    assert refused.returncode and b"root-owned launcher" in refused.stderr
    for path in profile.rglob("*"):
        if path.is_file():
            data = path.read_bytes()
            assert KEY not in data and PASSPHRASE not in data, "found private input in profile"
    print("Verified live staging, private prompts, wrong-passphrase refusal and launcher refusal")
    return env


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as root:
        smoke(Path(sys.argv[1]).resolve(), Path(root).resolve())
