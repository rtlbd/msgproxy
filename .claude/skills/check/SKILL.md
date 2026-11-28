---
name: check
description: Run msgproxy's full CI checks locally (rustfmt, clippy with warnings denied, unit and integration tests against PostgreSQL, cargo-deny) before committing or pushing. Use after any code, test, migration or dependency change, and whenever asked to "run the tests", "check", or "make CI green".
---

# Run the CI checks locally

CI (`.github/workflows/ci.yml`) fails on any of these, so run all of them before every push.

## 1. PostgreSQL for the integration tests

```bash
docker compose up -d --wait          # compose.yaml: PostgreSQL 17 on 127.0.0.1:55432
export DATABASE_URL=postgres://postgres:postgres@127.0.0.1:55432/postgres
```

`#[sqlx::test]` creates and drops a fresh database per test on that server and applies
`migrations/`, so the server must allow `CREATE DATABASE` (the dev container does).

If Docker is not available, any PostgreSQL 13+ works; point `DATABASE_URL` at it.

## 2. The checks, in CI order

```bash
cargo fmt --all --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --all-targets --locked
cargo deny check advisories bans licenses sources    # cargo install cargo-deny --locked
```

`--locked` matters: CI uses the committed `Cargo.lock`. If it complains the lock file needs an
update, a dependency change was not committed with its lock.

Fix formatting with `cargo fmt --all`, never by hand. Fix clippy findings; do not add `#[allow]`
unless the lint is wrong for that line, and then say why in a comment.

## 3. When something fails

- **Integration test fails** (`tests/flows.rs`): rerun one test with output:
  `cargo test --test flows <name> -- --nocapture`. The harness is `tests/common/mod.rs`
  (wiremock node, `dispatch()`, `fast_forward()`).
- **"error communicating with database"**: PostgreSQL is not running or `DATABASE_URL` is unset.
- **cargo-deny `licenses`**: a new dependency brought a license not in `deny.toml`'s `allow`
  list. Check it is permissive before adding it; never add copyleft licenses without asking.
- **cargo-deny `advisories`**: update the affected crate (see the `update-deps` skill). Only add
  an `ignore` entry with the advisory id and a reason, and only when no fixed version exists.

Never skip, `#[ignore]` or delete a test to get green. A test that fails found something: find the
root cause.

## 4. Workflow and Dockerfile changes

```bash
actionlint                     # github.com/rhysd/actionlint
hadolint Dockerfile            # github.com/hadolint/hadolint
docker build -t msgproxy:dev . && docker run --rm msgproxy:dev --version
```
