# HUB-364 macOS spike

These experiments support [HUB-417 verification](https://linear.app/hubu/issue/HUB-417)
and [the v0.3.2 spec](../../docs/specs/v0.3.2-key-custody-gongbu-proof.md).
They use synthetic data and never read a stack profile. Run from the workspace
root on the Mac with Xcode command line tools, Rust and protoc installed.

```sh
bash scripts/hub-364/build.sh
python3 scripts/hub-364/launcher.py
```

The build signs a copy of release Gongbu and a Swift probe ad hoc with hardened
runtime. Check for two `Signature=adhoc` and `runtime` results. The launcher
uses separate process groups and sends a random value and its hash to separate
test children through stdin. Each checks its inherited core limits, consumes
one frame and EOF, closes stdin and returns a digest. This isolates the pipe
mechanism from the production frame format in HUB-366.

To hold the hardened server for HUB-417, run the following in a terminal.
The launcher sets both core limits to zero. Gongbu waits for configuration
on a private FIFO before it can contact a dependency or listen on a port.
Press Return to stop it. This tests process hardening before any vault unlock.

```sh
python3 scripts/hub-364/launcher.py hold-server
```

## Secure Enclave

Run outside a restricted build sandbox in the logged-in Mac session.
Each command runs in a new process. Only the final, separate owner step
allows authentication UI. Keep the temporary directory private.

```sh
B="$PWD/target/hub-364/vault"
D=$(mktemp -d)
"$B" create-control "$D/control"
"$B" open-silent "$D/control"
"$B" create "$D/biometric"
cp "$D/biometric" "$D/copy"
"$B" open-silent "$D/copy"
```

Expect the control to print `verified synthetic payload`. The last command
must fail. On the test Mac it returned `com.apple.LocalAuthentication -1004`.
An unavailable Enclave or a broken control makes the result inconclusive.

The probe uses CryptoKit P-256 key agreement, HKDF-SHA256 and an opaque
Secure Enclave key blob. The control allows private key use without biometrics.
The protected key adds `biometryCurrentSet`. For this experiment only, ChaChaPoly
wraps a fresh 32-byte key and seals a fixed test string. HUB-365 owns the
production XChaCha20-Poly1305 vault format. Never supply real keys here.

### Owner only

Run this command yourself to request a single Touch ID unlock. Approve only
the dialog you just requested for the synthetic HUB-364 vault. A successful
unlock prints `verified synthetic payload`. Repeat and cancel to confirm
failure. Record the results in HUB-417 before choosing the default mode.

```sh
"$B" open-with-touch "$D/biometric"
```
