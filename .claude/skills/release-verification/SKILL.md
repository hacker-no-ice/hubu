---
name: release-verification
description: Claude's side of a Hubu release where Codex implements and Claude verifies. Use when asked to watch a release, verify Codex's work, check whether Codex is blocked on a Claude issue, or run a scheduled release check.
---

# Release verification: Codex builds, Claude verifies

From v0.3.2 on, hacker-no-ice splits each release between two agents:

- **Codex** implements. Its Linear issues carry the `codex` label and its branches start with `codex/`.
- **Claude** verifies. Its Linear issues carry the `claude` label: spike verification, proof kits, release qualification. Claude also reviews Codex's PRs against the release spec.

The release spec in `docs/specs/` is the reference. Section "Order and proposed agents" lists who owns which issue and what each one waits on. Read it before the first check of a session.

## One check

Run these in order. Each check should be cheap when nothing changed.

1. **Linear.** List the release project's issues (`list_issues` with the project, fields `id,title,status,labels`). Note changes since the last check.
2. **Open PRs.** `gh pr list --state open` and, for each `codex/` PR in the release: head SHA, CI (`gh pr checks`), Codex review on the current head, and the `Merge guard` result.
3. **Is Codex blocked on Claude?** A Claude issue blocks Codex when a `codex` issue it `blocks` (`get_issue` with `includeRelations`) is In Progress, or is next on the spec's critical path. If so, and the Claude issue's own blockers are done or their work is available on a branch, start that issue now (see below).
4. **Review new Codex heads.** For every Codex PR head that Claude has not reviewed yet, compare the diff with the spec sections it names. Use `git diff origin/main...<branch>` (three dots). For stacked PRs, diff against the base branch. Post findings as a PR comment that starts with `🤖 **Claude:**`. Mark as **P1** any spec departure that the PR's "Spec" section does not name, and any break of a release claim. Skip heads already reviewed.
5. **Re-check earlier findings.** If Codex pushed a fix for a Claude finding, verify the fix at the new head. Reply in the same thread with the commit and what you checked. Resolve the thread only when it is fixed.
6. **Report.** Report one short line when nothing changed. Otherwise say what changed, what Claude did, and what waits on the owner.

## Doing a Claude issue

- Follow AGENTS.md: a fresh `claude/` branch from the latest `origin/main`, one focused PR, the tests CI runs, a "Spec" section in the PR description.
- Put the evidence in the Linear issue as a comment, with the commands used and their results, matching the issue's acceptance list.
- When every acceptance item holds, move the Linear issue to Done so Codex can continue. If an item fails, leave the issue open, comment what failed, and tell the owner.
- Merge Claude's own PRs only as the merge policy in AGENTS.md allows: required checks green, Codex reviewed the current head, and no P0/P1 findings open.

## Never without the owner

- **Live provider calls or real money.** Even "small" ones. List them for the owner instead.
- **Touch ID, passphrase prompts, admin or Developer Tools dialogs.** Prepare the exact command, then ask hacker-no-ice to run it or to be present. Test servers set `HUBU_OWNER_PRESENCE_PROVIDER=fixture`, because scrubbing the environment once raised real Touch ID dialogs.
- **Guardrail files.** Do not edit `AGENTS.md`, `.github/auto-merge-blocklist` or `.github/workflows/merge-guard.yml` unless the owner asks in the current conversation.
- **Codex's branches.** Do not push to them. Comment instead.
- **Merge labels.** Do not change a merge label to get past a failing check.
- **claims.json.** Changes only in release qualification, after every check passes.

## Gotchas

- In zsh, `git show "$B:path"` applies the `:c` modifier and breaks. Write `"${B}:path"`.
- A rerun of `Merge guard` reads the blocklist from the base commit of the original event. After a blocklist change, a PR needs a new push or a rebase. A rerun is not enough.
- `localhost` resolves to `::1` before `127.0.0.1` on macOS. Any Hubu endpoint check must account for that.
- Run long builds and tests in the background with a scratch `CARGO_TARGET_DIR`. Use `git worktree add --detach` for Codex branches so this checkout stays clean.
