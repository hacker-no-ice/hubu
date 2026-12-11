"""Private launch material for isolated test processes. Never serialize into evidence."""
import hashlib
import os
import subprocess
import sys


def claim_binding():
    """One deterministic synthetic image for conformance and integration claims."""
    return {"target": "image_generation/local-mock/fixture/image-v1",
            "cost_hash": hashlib.sha256(b"fixed synthetic unit").hexdigest()}


class FixtureBootstrap:
    def __init__(self):
        self.run = os.urandom(16)
        self.secret = os.urandom(32)
        self.seed = os.urandom(32)

    def hubu_frame(self):
        return b'hubu-bootstrap/v1\x01' + self.run + hashlib.sha256(self.secret).digest() + self.seed

    def public_key_der(self):
        # RFC 8410 Ed25519 PKCS#8 -> SubjectPublicKeyInfo, over pipes only.
        private = bytes.fromhex('302e020100300506032b657004220420') + self.seed
        public = subprocess.check_output(
            ['openssl', 'pkey', '-inform', 'DER', '-pubout', '-outform', 'DER'], input=private)
        prefix = bytes.fromhex('302a300506032b6570032100')
        if len(public) != len(prefix) + 32 or not public.startswith(prefix):
            raise RuntimeError('expected Ed25519 public key from OpenSSL')
        return public

    def gongbu_frame(self):
        return b'hubu-bootstrap/v1\x02' + self.run + self.secret + self.public_key_der()[-32:]

    def authorization(self, path, body, bearer):
        route = path.split('?')[0]
        if (route.startswith('/spend/executor/') and route != '/spend/executor/guidance'
                and 'provider_reference' not in (body or {}) and 'evidence' not in (body or {})):
            return 'Hubu-Executor ' + self.secret.hex()
        return 'Bearer ' + bearer

    def start(self, *args, gongbu=False, **kwargs):
        frame = self.gongbu_frame() if gongbu else self.hubu_frame()
        child = subprocess.Popen(*args, stdin=subprocess.PIPE, **kwargs)
        try:
            with child.stdin:
                child.stdin.write(frame)
        except BaseException:
            child.kill()
            child.wait()
            raise
        return child


if __name__ == '__main__':
    # Shell and browser smoke tests need the PID to remain stable across exec.
    read, write = os.pipe()
    with os.fdopen(write, 'wb') as stream:
        stream.write(FixtureBootstrap().hubu_frame())
    os.dup2(read, 0)
    if read != 0:
        os.close(read)
    os.execv(sys.argv[1], sys.argv[1:])
