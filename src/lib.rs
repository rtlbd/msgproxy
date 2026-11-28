//! msgproxy: routes WhatsApp messages to healthy wa-gateway (OpenWA) sessions.
//!
//! Design: `docs/architecture.md`. Every component runs inside `msgproxy serve`; the library
//! exposes them so tests (and other binaries) can drive each step deterministically.

#![forbid(unsafe_code)]

pub mod api;
pub mod auth;
pub mod config;
pub mod dispatcher;
pub mod error;
pub mod health;
pub mod hooks;
pub mod openwa;
pub mod phone;
pub mod poller;
pub mod router;
pub mod state;
pub mod store;

/// Embedded database migrations (`migrations/`).
pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");
