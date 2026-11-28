//! msgproxy: routes WhatsApp messages to healthy wa-gateway (OpenWA) sessions.
//!
//! Design: `docs/architecture.md`. Every component runs inside `msgproxy serve`; the library
//! exposes them so tests (and other binaries) can drive each step deterministically.

#![forbid(unsafe_code)]

pub mod api;
pub mod audit;
pub mod auth;
pub mod breaker;
pub mod config;
pub mod dispatcher;
pub mod error;
pub mod events;
pub mod health;
pub mod hooks;
pub mod metrics;
pub mod nodes;
pub mod openwa;
pub mod phone;
pub mod placement;
pub mod poller;
pub mod provisioning;
pub mod quota;
pub mod ratelimit;
pub mod recovery;
pub mod registration;
pub mod router;
pub mod secrets;
pub mod server;
pub mod state;
pub mod store;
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
