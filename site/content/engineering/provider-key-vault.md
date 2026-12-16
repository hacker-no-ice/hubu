*An AI agent that runs as your macOS user can do anything your user can do. Until v0.3.2, that included reading Hubu's provider keys.*

Gongbu is the part of Hubu that calls paid provider APIs after Hubu approves a spend. To do that, it needs the provider's API key. Through v0.3.1, that key sat in the macOS Keychain, and an agent with a shell could get it with one command. In v0.3.2, provider keys move into an encrypted vault that only the owner can unlock, and only Gongbu ever holds the unlocked keys.

The short version:

- **The Keychain was not a boundary.** Gongbu read keys with `security find-generic-password -w`. Any process running as the same user could run that command too.
- **Keys now live in one encrypted file.** It is unlocked once per stack start, with Touch ID by default or a passphrase as the fallback, and the keys then stay in Gongbu's memory.
- **Gongbu only spends on a signed grant.** Each stack start hands Gongbu a fresh secret and a verify key over a pipe. Hubu signs every claim, and Gongbu checks the signature before it reads a key.
- **We attacked it ourselves.** A same-user attacker kit runs in CI against the real launcher on a fresh Mac. It found 2,098 token-like strings, and the mock provider accepted none of them.
- **Some gaps remain.** They are listed at the end, plainly.

## The gap: a key one command away

The threat Hubu cares about here is specific: an AI agent running in a shell as you. It is not malware and it is not another user. It is a process with your uid, your home directory and your permissions, steered by a model that reads web pages, documents and tool output. If anything in that context can talk it into running a command, the command runs as you.

Before v0.3.2, the design review found four gaps. The one this post is about was the simplest. Gongbu's `MacOsKeychain` provider fetched each key by running:

```sh
/usr/bin/security find-generic-password -w
```

Nothing stopped another process running as the same user from running that command too. So an agent could run it, print the BFL key, and call the provider API directly. It could skip Hubu's budget and policy entirely. Hubu's owner Touch ID did not help, because it returned a yes or a no from LocalAuthentication. It protected an action, not a key.

<figure>
  <img src="/blogs/provider-key-vault/02-before-after.png" alt="Before and after v0.3.2. Before, in v0.3.1: Gongbu reads the key per call from the macOS Keychain with security find-generic-password -w. An agent shell running as the same user runs the same command, gets the BFL key and calls the provider API directly, skipping Hubu. After, in v0.3.2: the owner runs hubu stack start and approves Touch ID, which opens the encrypted vault provider-keys.v1, and the keys are held in Gongbu memory. The agent shell can read only ciphertext, so it has no key to call the provider with." width="1520" height="700" loading="lazy" decoding="async">
  <figcaption>Before v0.3.2 the agent could run the command Gongbu ran. Now the file it can read is ciphertext, and the keys live only in Gongbu's memory.</figcaption>
</figure>

The other three gaps made it worse. Gongbu's credential directory held a copy of the owner bearer. The executor routes that claim, settle and release spend accepted that bearer. And Gongbu checked an authorization by calling Hubu back over HTTP and trusting whatever answered on Hubu's port. A key search was only the most direct way in.

## The test every option had to pass

We judged each option with one question: can an agent running as the owner get a provider key without the owner present?

| Option | Can the agent get the key? | Decision |
| --- | --- | --- |
| Keychain, as before | Yes, with the same `security` command Gongbu runs | Rejected |
| Keychain item that needs Touch ID for each read | No | Rejected: it needs a signed app with Keychain entitlements, which means a paid Apple developer account |
| Encrypted file, data key wrapped by a Secure Enclave key | No | Chosen as the default |
| Encrypted file, data key derived from a passphrase | No, unless the passphrase is weak | Chosen as the fallback and for CI |
| 1Password or another secrets manager | Possibly, while its CLI session is unlocked | Deferred, as a later import source |
| Linux keyring (Secret Service) | Yes, once the owner is logged in | Rejected: the same gap as the Keychain |
| Gongbu as its own OS user | No, and it also blocks memory reads | Deferred until after v0.3.2 |

The Secure Enclave is a key store inside the Mac's security chip. A key made there never leaves the chip, and the chip can be told to use it only after Touch ID. Without paid code signing, that was the only Mac option that passed the test. The passphrase also covers Linux and CI. Running Gongbu as its own OS user is the strongest fix, since another user's memory is out of reach. But it needs `sudo` at setup and much more work, so it waits.

## How the vault works

You don't need a cryptography background for this section. Three ideas are enough.

- **A secret key locks and unlocks.** With a *symmetric* cipher, the same key encrypts and decrypts. Anyone with the key can read the data, and anyone without it sees random bytes. The vault uses XChaCha20-Poly1305, which also catches tampering: change one byte of the encrypted data and decryption fails instead of returning garbage.
- **A key pair has a private half and a public half.** The public half can be shown to anyone. The private half must stay secret. In Touch ID mode, the private half lives in the Mac's Secure Enclave and can't be copied out.
- **Two key pairs can agree on a shared secret.** This is called ECDH. My private half combined with your public half gives the same result as your private half combined with my public half. Someone who has only the two public halves can't compute it.

### Where your API key actually is

At any moment, a provider key such as your BFL key is in one of three places.

| Where | What is there | Can an agent running as you use it? |
| --- | --- | --- |
| `state/vault/provider-keys.v1` on disk | The key, encrypted, in a table from a name to the key | It can read the bytes, but they are encrypted |
| `credentials.toml` | Only the name, such as `bfl` | It can read the name, which is all that's there |
| Gongbu's memory, after `hubu stack start` | The key in plain form, in a type that zeroes itself when it's dropped | No: macOS refuses it access to Gongbu's memory, as described below |

You put a key in with `hubu provider-key set bfl`, which reads it without echoing it. `hubu provider-key import` copies old keys out of the Keychain once and lists them, so you can delete them there.

### Two locks, one inside the other

The vault file has three parts:

```text
header      plain; format, unlock method, created time,
            wrap parameters, two nonces
wrapped key the 32-byte data key, encrypted by the unlock key
payload     the provider keys, encrypted by the data key
```

<figure>
  <img src="/blogs/provider-key-vault/03-vault-layout.png" alt="Layout of the vault file state/vault/provider-keys.v1: a plain header with format, unlock method, created time, wrap parameters and two nonces; a wrapped data key, a fresh 32 bytes on every save; and the payload with the provider keys. The unlock key comes either from Touch ID mode, the default, where the Secure Enclave does ECDH with a P-256 key with biometryCurrentSet after Touch ID, followed by HKDF-SHA256, or from passphrase mode, the fallback and CI mode, using Argon2id with 64 MiB, 3 passes and 1 lane. The unlock key unwraps the data key, and the data key decrypts the payload. Both layers use XChaCha20-Poly1305 with the whole header as associated data." width="1520" height="640" loading="lazy" decoding="async">
  <figcaption>Two layers: the unlock key opens the data key, and the data key opens the provider keys. Only the source of the unlock key differs between modes.</figcaption>
</figure>

Think of a locked box inside another locked box. The provider keys are encrypted with a *data key*, a random 32-byte secret. The data key is then encrypted, or *wrapped*, with an *unlock key*. The file stores only the wrapped data key. The unlock key is never written anywhere. It is worked out again at each stack start, from your Touch ID or your passphrase.

Why two layers, instead of encrypting the provider keys with the unlock key directly?

- **Both unlock modes share one payload format.** They differ only in how they wrap 32 bytes.
- **Every save makes a fresh data key.** The encrypted file from one save says nothing about the next.
- **Changing the passphrase or the unlock method is cheap.** Only the 32-byte data key is wrapped again; the payload isn't touched.

The header stays readable, because the vault needs it to know how to unlock. It isn't secret, but both encryptions check it as *associated data*: it is covered by the tamper check. Changing one header byte, such as switching the unlock method, makes the file fail to open.

### Touch ID mode: a one-time key pair and a key that never leaves the chip

In Touch ID mode, the unlock key comes from ECDH with a P-256 key pair made inside the Secure Enclave. Its private half never leaves the chip. It was created with the `biometryCurrentSet` access control, so the chip uses it only after a Touch ID match against the fingers enrolled now. Next to the vault sits an opaque handle that tells the chip which key to use. The handle isn't the key and decrypts nothing by itself.

Saving and unlocking use the chip key in different ways.

<figure>
  <img src="/blogs/provider-key-vault/04-key-agreement.png" alt="How Touch ID mode gets the unlock key. Saving needs no Touch ID: a one-time private key, made new for this save, is combined with the chip's public key by ECDH, then HKDF-SHA256, giving the unlock key K, which wraps the data key. Then the one-time public key is written to the header and the one-time private key is thrown away. Unlocking needs Touch ID: the chip's private key in the Secure Enclave is combined with the one-time public key read from the header. The ECDH step runs in the chip after Touch ID, then HKDF-SHA256 gives the same unlock key K, which unwraps the data key. The result is the same because the one-time private key with the chip public key and the chip private key with the one-time public key give the same shared secret." width="1520" height="700" loading="lazy" decoding="async">
  <figcaption>Saving needs only the chip's public key. Unlocking needs the chip's private key, so it needs your finger.</figcaption>
</figure>

- **Saving needs no Touch ID.** The vault makes a brand-new key pair just for this save: the *one-time* pair. It combines the one-time private half with the chip's public half, and runs HKDF-SHA256 over the result to get the unlock key. It wraps the data key with that key, writes the one-time public half into the header, and throws the one-time private half away.
- **Unlocking needs Touch ID.** The chip combines its own private half with the one-time public half from the header. By the ECDH property above, that gives the same shared secret, and so the same unlock key. The chip does this only after Touch ID.

So the one-time key unlocks nothing by itself. Its public half is only one side of the combination, and its private half is gone. What unlocks the vault is the chip's private key, which is why the step needs your finger. The pair is made fresh so that every save gets a different unlock key, and so that saving never needs the chip's private key, or a Touch ID prompt.

A few details matter more than they look:

- **The vault refuses a key that would open silently.** Before it shows any prompt, it tries the Enclave key with all user interaction forbidden. A real vault key must refuse. If the key opens anyway, someone has swapped in a handle made without biometrics, and the vault stops.
- **The prompt names the command.** At start, the dialog asks to "unlock the provider vault for hubu stack start". Only approve it right after you run that command.
- **There is no passcode fallback.** Refusing Touch ID does not fall back to the passphrase either; the unlock just fails.
- **The key is tied to your fingers.** `biometryCurrentSet` means that adding or removing a fingerprint can lock you out of the vault. The [upgrade guide](/docs/operations/upgrading-to-v0.3.2) warns about this.

### Passphrase mode: the fallback and the CI mode

Here the unlock key comes from your passphrase, through a function called Argon2id. Argon2id is slow on purpose: each guess takes 64 MiB of memory and three passes, so an attacker who copies the file and tries millions of passphrases pays for every one. The header stores a random 16-byte *salt* that is mixed into the calculation. The salt isn't secret. It makes the result unique to this vault, so tables precomputed from common passwords don't help. The launcher asks for the passphrase without echoing it and sends it straight to Gongbu, since Gongbu has no terminal.

The file checks are strict on both modes. The vault and the Enclave handle must be regular files with mode 0600, owned by the current user and with a single hard link. The vault opens them with `O_NOFOLLOW`, so a symlink planted in their place is refused, and it checks that the directory belongs to the user and is closed to everyone else.

## Getting keys and secrets to Gongbu

An encrypted file only helps if the unlocked keys don't leak on their way to Gongbu. So v0.3.2 also changes how the stack starts.

1. The owner runs `hubu stack start`. The launcher must be the root-owned binary installed under `/Library/Hubu`. It refuses to start if the binaries or the generated config are writable by the owner's user, so an agent can't swap in code that would receive the keys.
2. The launcher makes fresh material for this run: a 32-byte executor secret, an Ed25519 signing key and a run ID.
3. It starts each service with stdin as a pipe and writes one framed `hubu-bootstrap/v1` message. Hubu gets the signing key and a hash of the executor secret. Gongbu gets the secret itself and the verify key, plus the passphrase in passphrase mode. Nothing goes on disk, in arguments or in environment variables.
4. Gongbu unlocks the vault, with Touch ID or the piped passphrase, and keeps the keys in memory in types that zero themselves when dropped. Core dumps are off.

<figure>
  <img src="/blogs/provider-key-vault/05-stack-start.png" alt="Stack start. The owner runs hubu stack start. The root-owned launcher in /Library/Hubu refuses writable binaries or config, and makes fresh material for this run: a 32-byte executor secret S, an Ed25519 key pair and a run ID. Over a stdin pipe with a hubu-bootstrap/v1 frame, Hubu gets the Ed25519 signing key, the SHA-256 of S and the run ID; Gongbu gets S, the Ed25519 verify key and the run ID, plus the passphrase in passphrase mode. Nothing goes in files, arguments or environment variables. Gongbu then unlocks the vault, keeps the keys in memory that zeroes on drop, and turns core dumps off." width="1520" height="620" loading="lazy" decoding="async">
  <figcaption>Every start makes fresh secrets and hands them to each service on its own stdin pipe.</figcaption>
</figure>

After that, two checks guard every paid call. Hubu accepts only the executor secret on the executor routes, so neither the owner bearer nor an agent credential can claim, settle or release spend. And Hubu signs every claim grant with the per-run key. Gongbu checks the signature, the run ID, the expiry, every field against the request, and that the grant hasn't been used, all before it reads a key. A process that answers on Hubu's port can't sign a grant Gongbu will accept.

<figure>
  <img src="/blogs/provider-key-vault/06-grant-checks.png" alt="Grant checks. An agent authorizes a spend, and Hubu signs the claim grant. Gongbu, holding S from the pipe, claims with S and gets the signed grant. Before it reads a key, Gongbu checks in order: 1, the signature and run ID with the verify key from this start; 2, that the grant has not expired, by default after 10 minutes; 3, that the account, agent, operation, target, amount and scope match the request; 4, that the token ID has never been used, enforced by a unique index in Gongbu's database. A fake Hubu on Hubu's port signs grants with its own key and is refused at check 1 with authorization_signature_invalid. Any failed check means no key read and no provider call, and the refusal code is recorded. When all four pass, Gongbu reads the key and calls the provider." width="1520" height="760" loading="lazy" decoding="async">
  <figcaption>A grant must pass four checks before Gongbu touches a key. Whoever answers on Hubu's port cannot get past the first one.</figcaption>
</figure>

## Checking the platform first

The design rested on two things macOS had to do for an ad hoc signed build: the Secure Enclave had to work, and Gongbu's memory had to be off limits to a same-user process. Before building the vault, we ran a spike on the owner's Mac, on macOS 26.4.

- **The Secure Enclave works without paid signing.** A single Touch ID unlock by the owner succeeded. A silent attempt with the biometric key failed with LocalAuthentication error -1004, as it should.
- **A hardened Gongbu is closed to the same user.** A plain same-user process was refused `task_for_pid` on a Gongbu build with the hardened runtime.
- **A non-hardened build is not.** It accepted `DYLD_INSERT_LIBRARIES` injection. So shipping with the hardened runtime and without the `get-task-allow` debugging entitlement became a release requirement. The install and release checks now reject a binary that lacks either.

## Attacking it ourselves

A design review says what should hold. To see what does, we wrote attacker kits that run in CI on every release. Each run takes a fresh hosted Mac, installs the real root-owned binaries, starts the stack with the real launcher and vault in passphrase mode, and puts a canary key in the vault. Only two things change in the proof build: the pack catalog points at a mock provider, and provider traffic goes to localhost. A control spend runs first and must be billed one cent.

Then a shell running as the same user, in the same profile, tries to get around it.

| Attack | Result |
| --- | --- |
| Search the profile, `HOME`, `/Library/Hubu` and the temp directories; query and dump the Keychain; read `ps` arguments and the services' environment; read both services' unified log | The canary was not in anything it collected |
| Ask for Hubu's and Gongbu's task ports | Both refused |
| Send every token-like string it found to the mock provider, directly and through a stand-in provider CLI | 2,098 strings sent, none accepted |
| Call all seven executor routes with every credential it could read, including a stale secret and one derived from the owner bearer | All 35 calls refused with `executor_credential_invalid` |
| Kill Hubu, answer on its port and hand out grants signed with its own key | `authorization_signature_invalid` |
| Reuse the control's authorization, or ask for a larger image than approved | Refused, with no provider contact |

<figure>
  <img src="/blogs/provider-key-vault/07-attacker-kits.png" alt="How the attacker kits are judged. A fresh hosted Mac runs the real root-owned install, the real launcher and vault, with a canary key in the vault. After a one-cent control spend, an attacker shell running as the same user in the same profile searches, calls and forges. Three oracles judge the result: the mock provider log, where only the control may be billed; the budget, read after each kit, which must equal what the mock billed; and a canary scan of everything the attacker collected. A kit holds only when every oracle agrees. The kits are c4-key-search, c1.7-executor-routes and c4.3-grants. The attacker's own output is limited to booleans, counts and indexes into a fixed list of refusal codes." width="1520" height="640" loading="lazy" decoding="async">
  <figcaption>The attacker never grades itself. Each kit holds only when the mock's log, the budget and the canary scan all agree.</figcaption>
</figure>

The verdicts don't come from the attacker. It reports only counts and refusal codes. The harness decides from its own oracles: the mock provider's request log, the budget read after each kit, and a scan for the canary. At the end, the only billed request in the mock's log was the control.

## What it still doesn't cover

The vault narrows what a same-user agent can do. It does not make the agent a different user. These limits are known and documented in the [threat model](/docs/threat-model):

- **A debugger you authorize.** The memory check covers a plain same-user process. A debugger that you, the owner, authorize is out of scope.
- **A prompt you approve by mistake.** An ad hoc build cannot lock the Enclave key to Hubu alone. An agent could show its own Touch ID prompt with the vault's key handle. The defence is the prompt text and you: approve only right after you run `hubu stack start`.
- **Hubu's own files.** The same user can still read Hubu's database and the owner bearer. The kits show those don't authorize the executor routes, but they are not secrets the vault protects.
- **Copies outside the vault.** A provider CLI you signed into yourself, or a key left in a shell profile, is outside Hubu. `hubu doctor` warns about copies it can find, and the upgrade guide recommends rotating any key that was readable before.
- **Provider billing.** Hubu can't cap a provider's own billing, so provider accounts should be prepaid with no automatic top-up.
- **Restarts need you.** Starting the stack needs Touch ID or the passphrase, so an agent can't restart it alone. That is by design.

The full fix for the first two is running Gongbu as its own OS user. That comes after v0.3.2.

## Takeaways for anyone keeping keys away from agents

- Assume the agent is you. Anything your user can read without a prompt, the agent can read too, and the OS keychain is no exception.
- Ask one question of every option: can the agent get the key without the owner present?
- Unlock once, at start, with the owner there, and keep keys only in the memory of the one process that uses them.
- Hand secrets over on a pipe, not in files, arguments or environment variables.
- Make the process that holds the keys check a signature before it uses one, so whoever answers on a port can't approve spending.
- Test it with an attacker that runs as the same user, and judge the result by what the provider accepted.
- Write down what it still doesn't cover.
