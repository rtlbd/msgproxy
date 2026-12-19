//! msgproxy: routes WhatsApp messages to healthy wa-gateway (OpenWA) sessions.
//!
//! Design: `docs/architecture.md`. Every component runs inside `msgproxy serve`; the library
//! exposes them so tests (and other binaries) can drive each step deterministically.

#![forbid(unsafe_code)]

pub mod accounts;
pub mod api;
pub mod app_api;
pub mod app_billing;
pub mod app_core;
pub mod app_data;
pub mod app_legal;
pub mod audit;
pub mod auth;
pub mod backups;
pub mod billing;
pub mod breaker;
pub mod config;
pub mod console;
pub mod console_billing;
pub mod data;
pub mod deletion;
pub mod dispatcher;
pub mod error;
pub mod events;
pub mod exports;
pub mod health;
pub mod hooks;
pub mod mail;
pub mod meta;
pub mod meta_hooks;
pub mod metrics;
pub mod nodes;
pub mod openwa;
pub mod ops;
pub mod payments;
pub mod phone;
pub mod placement;
pub mod poller;
pub mod provisioning;
pub mod quota;
pub mod ratelimit;
pub mod recovery;
pub mod registration;
pub mod restore;
pub mod router;
pub mod secrets;
pub mod server;
pub mod state;
pub mod stats;
pub mod store;
pub mod totp;
pub mod webhooks;

/// Embedded database migrations (`migrations/`).
///
/// A database that a newer msgproxy has already migrated further is accepted: migrations only
/// ever add (`.claude/skills/add-migration`), so the previous version keeps working on the
/// newer schema. That is what lets an old instance restart during a rolling upgrade, and a
/// release be rolled back without restoring the database.
pub static MIGRATOR: std::sync::LazyLock<sqlx::migrate::Migrator> =
    std::sync::LazyLock::new(|| {
        let mut migrator = sqlx::migrate!("./migrations");
        migrator.set_ignore_missing(true);
        migrator
    });

/// Applies the pending migrations.
///
/// Refuses while an index is INVALID and migrations are pending. An interrupted `CREATE INDEX
/// CONCURRENTLY` leaves such an index: it exists, so its migration counts as applied, but the
/// planner does not use it. A later migration that drops the index it was meant to replace
/// would then leave a query with no index at all. Nothing is changed before the operator has
/// repaired it.
pub async fn migrate(db: &sqlx::PgPool) -> anyhow::Result<()> {
    use anyhow::Context as _;

    let invalid = store::invalid_indexes(db).await?;
    if !invalid.is_empty() {
        let applied = store::applied_migrations(db).await?;
        let pending = MIGRATOR
            .iter()
            .filter(|m| !m.migration_type.is_down_migration())
            .any(|m| !applied.contains(&m.version));
        // A database without any migration yet has none of msgproxy's indexes either.
        if pending && !applied.is_empty() {
            anyhow::bail!(
                "not migrating: the index {} is INVALID (an interrupted CREATE INDEX \
                 CONCURRENTLY), and a pending migration may rely on it. Repair it first with \
                 `REINDEX INDEX CONCURRENTLY <name>` (or `DROP INDEX CONCURRENTLY <name>` for a \
                 leftover whose name ends in _ccnew or _ccold), then start again. Nothing was \
                 changed",
                invalid.join(", ")
            );
        }
    }
    MIGRATOR.run(db).await.context("running migrations")
}
