"""HUB-364 macOS startup experiments. Uses synthetic bytes only."""

import hashlib
import os
from pathlib import Path
import resource
import secrets
import subprocess
import sys
import tempfile


def child():
    # Check the actual child state before acknowledging a single framed payload.
    if os.getpgrp() != os.getpid() or resource.getrlimit(resource.RLIMIT_CORE) != (0, 0):
        raise SystemExit("expected a separate process group with core dumps disabled")
    with sys.stdin.buffer as stream:
        frame = stream.read(37)
    if len(frame) != 36 or int.from_bytes(frame[:4], "big") != 32:
        raise SystemExit("invalid frame")
    sys.stdout.buffer.write(hashlib.sha256(frame[4:]).digest())


def check_pipe():
    secret = secrets.token_bytes(32)
    digest = hashlib.sha256(secret).digest()
    # Like stack start, pass only a verifier to one child and the value to the other.
    for material in (digest, secret):
        result = subprocess.run(
            [sys.executable, __file__, "child"],
            env={},
            input=len(material).to_bytes(4, "big") + material,
            stdout=subprocess.PIPE,
            start_new_session=True,
            timeout=10,
            check=True,
        )
        if result.stdout != hashlib.sha256(material).digest():
            raise SystemExit("wrong acknowledgement")
    print("both children accepted one frame and EOF with core dumps disabled")


def hold_server():
    # Block in ServerConfig::from_path before opening a database or a listener.
    binary = Path(__file__).resolve().parents[2] / "target/hub-364/gongbu-server"
    with tempfile.TemporaryDirectory() as directory:
        config = Path(directory).resolve() / "config.fifo"
        os.mkfifo(config, 0o600)
        with subprocess.Popen(
            [binary, "serve", "--config", config],
            stdin=subprocess.DEVNULL,
            start_new_session=True,
            env={},
        ) as server:
            try:
                print(f"Gongbu PID {server.pid} waiting for configuration", flush=True)
                input("Press return to stop the test process. ")
            finally:
                server.terminate()
                server.wait(timeout=5)


if __name__ == "__main__":
    if sys.argv[1:] == ["child"]:
        child()
        sys.exit(0)
    resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
    if sys.argv[1:] == ["hold-server"]:
        hold_server()
    elif not sys.argv[1:]:
        check_pipe()
    else:
        raise SystemExit("usage: launcher.py [hold-server]")
