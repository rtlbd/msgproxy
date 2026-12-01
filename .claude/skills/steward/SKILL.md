---
name: steward
description: Conventions for looking after a msgproxy pull request - reading CI failures, fixing them, answering review comments and pushing. Use when watching or babysitting a PR, when CI on a PR fails, or when a review comment arrives.
---

# Looking after a msgproxy pull request

## CI jobs (`.github/workflows/ci.yml`)

| Job | Fails when | Reproduce locally |
|---|---|---|
| Lint | `cargo fmt --check` or `clippy -D warnings` | `cargo fmt --all --check && cargo clippy --all-targets --locked -- -D warnings` |
| Dependencies (cargo-deny) | advisory, license, banned crate, unknown source | `cargo deny check advisories bans licenses sources` |
| Tests (PostgreSQL 17) | a unit or integration test | the `check` skill (needs `DATABASE_URL`) |
| Docker image | hadolint, build or smoke test; runs only after the three above pass | `hadolint Dockerfile && docker build -t msgproxy:dev .` |

Runners: the `RUNS_ON` variable moves the jobs to self-hosted runners; the test job uses
`INTEGRATION_RUNS_ON` when it is set and otherwise follows `RUNS_ON`. If the test job fails to connect to PostgreSQL on a self-hosted runner, the service
container's port is not reachable on `localhost` there: that is runner setup, not the code. Say so
on the PR and ask the user; do not change the tests.

## On a red check

1. Read the failing job's log and find the first real error.
2. Reproduce it locally with the command above, fix the root cause, and show the same command
   passing before you push.
3. One re-run at most for a failure that looks external (a registry or network error); if it
   fails again, treat it as real.
4. Never skip, `#[ignore]`, or weaken a test, never loosen `clippy`/`deny` settings to get green,
   never push an empty commit to re-trigger CI.

Changes to delivery behaviour (`src/openwa.rs`, `src/dispatcher.rs`, lease queries) follow the
`delivery-rules` skill; schema changes follow `add-migration`.

## On a review comment

- Small, clear asks: make the change, run `check`, push, and reply on the thread with what changed.
- Larger asks (API shape, schema, delivery semantics): reply with a proposal and wait for the user.
- Behaviour changes update the matching doc in the same commit: `docs/api.md` (API),
  `docs/architecture.md` (rules, data model), `docs/operations.md` (config, CLI).

## Commits

- Imperative subject line, ≤ 72 characters, a body that says why.
- One logical change per commit; `Cargo.lock` with its `Cargo.toml` change.
- Never rewrite history on a branch someone else pushed to; merge `main` into it instead of
  rebasing when it conflicts.

## Never

Approve or merge a PR, push to `main`, or commit secrets (`config.toml` is git-ignored: keep it so).
