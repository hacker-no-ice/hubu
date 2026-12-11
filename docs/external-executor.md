# Executor support in v0.3.2

Gongbu is the only supported executor. Custom executors and independently
started services have no supported way to obtain the per-start credential.
An owner bearer or agent credential on an executor route returns
`executor_credential_invalid`. Do not pass owner credentials to an executor.

Use [the managed local stack](local-stack.md) for sandbox or live execution.
Run `hubu stack stop` and `hubu stack start` together to replace a failed
service and rotate the executor credential. The stable MCP caller file
authenticates requests to Gongbu and carries no authority to settle or
release a Hubu claim.

The [executor contract](spend-executor-contract.md) documents the wire
boundary. The [conformance suite](executor-conformance.md) exercises it in
a disposable test environment. Neither exposes a production credential.

For applications still using the pre-v0.3.2 custom executor integration,
review outstanding obligations and reconcile them with the owner before
upgrading. Remove legacy bearer copies from executor configurations.
