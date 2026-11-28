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
pub mod openwa;
pub mod phone;
pub mod poller;
pub mod quota;
pub mod ratelimit;
pub mod recovery;
pub mod router;
pub mod server;
pub mod state;
pub mod store;
pub mod webhooks;

/// Embedded database migrations (`migrations/`).
pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");
