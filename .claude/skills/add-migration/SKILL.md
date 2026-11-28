---
name: add-migration
description: Change msgproxy's PostgreSQL schema safely - add a migration, update store.rs queries and tests. Use whenever a table, column, index or constraint is added, changed or removed, or when a feature needs new stored state.
---

# Add a database migration

Migrations live in `migrations/` and are embedded in the binary (`sqlx::migrate!` in
`src/lib.rs`). `msgproxy serve` applies pending ones at start, on every instance; sqlx takes an
advisory lock so only one instance runs them.

## Rules

1. **Never edit a migration that has reached `main`.** sqlx checksums applied migrations and
   refuses to start when one changed. Add a new file instead.
2. **Name**: the next number, zero-padded, and a short description:
   `migrations/0002_tenant_webhooks.sql`. Look at `ls migrations/` for the next number.
3. **Forward-only and safe to run under traffic.** Several instances may be serving.
   - New columns: nullable, or `NOT NULL DEFAULT <constant>`.
   - Large tables: `CREATE INDEX CONCURRENTLY` cannot run in a transaction. Put it in its own
     migration file whose first line is `-- no-transaction`.
   - Dropping a column: first ship code that no longer reads it, then drop it in a later release.
   - **One existing table per migration.** `ALTER TABLE` takes the strongest lock. A
     migration that alters `nodes` and then `sessions` takes them in the opposite order to
     queries that join `sessions` to `nodes`, and PostgreSQL resolves that deadlock by ending
     one of the two: the migration (the start fails) or a request. Creating a new table next
     to an `ALTER` of one existing table is fine.
4. **Tenant ownership.** Every table that holds customer data gets
   `tenant_id uuid NOT NULL REFERENCES tenants (id) ON DELETE CASCADE` (or is reachable only
   through such a table), and its queries filter by tenant.
5. **Timestamps** are `timestamptz`. Queries take `now` as a bind parameter from Rust
   (`OffsetDateTime::now_utc()`); do not use the database `now()` in decisions, so one `now`
   governs a whole decision (`src/store.rs` header).
6. **The previous release must keep working on the new schema.** `MIGRATOR` accepts a database
   that a newer version has migrated further (`src/lib.rs`), so that an old instance can
   restart during a rolling upgrade and a release can be rolled back. That only holds while
   migrations add: never rename or drop what the previous release reads, and never make a new
   column required for its inserts.
7. **Indexes are part of the plan.** A query that must stay cheap as a table grows gets a test
   of its plan (`tests/limits.rs`, `the_queue_cap_and_the_claims_read_only_their_partial_indexes`
   and `a_status_from_a_provider_finds_its_message_through_an_index`). A condition that sits
   outside an `OR` (a join key, say) does not help either arm to an index: repeat it in each.
   A predicate has to *imply* a partial index's `WHERE` for the planner to use it:
   `status IN ('a', 'b')` does not imply `status = 'a'`. Drop an index that a new one replaces
   (`DROP INDEX CONCURRENTLY`, own `-- no-transaction` file): left in place, the planner may
   still choose it. `msgproxy::migrate` refuses to apply anything while an index is INVALID
   (an interrupted concurrent build), so such a drop can never remove the last usable index;
   keep it that way: run migrations through it, never through `MIGRATOR.run` directly.
8. **Constraints over code**: `CHECK` for enumerations (see `messages.status`), `UNIQUE` for what
   must be unique. The application still validates first, to return a clean `422`.

## Steps

1. Write the migration.
2. Update the SQL in `src/store.rs` and the `FromRow` structs it returns. Keep every statement in
   `store.rs`.
3. Document new tables or columns in `docs/architecture.md#data-model`.
4. Test: `#[sqlx::test]` applies all migrations to a fresh database per test, so
   `cargo test --test flows` proves the migration applies cleanly. Add a test that exercises the
   new state.
5. Check that an existing database upgrades too: create the old schema from `main` in a worktree
   (a plain `git stash` would leave the new, untracked migration in place), then migrate it from
   your branch:

   ```bash
   REPO=$PWD
   git worktree add /tmp/msgproxy-main main
   (cd /tmp/msgproxy-main && cargo run -- --config "$REPO/config.toml" migrate)  # old schema
   cargo run -- --config config.toml migrate                                     # + new migration
   git worktree remove /tmp/msgproxy-main
   ```

   Both commands must use the same `database_url` (or `MSGPROXY_DATABASE_URL`).

6. Run the `check` skill.
