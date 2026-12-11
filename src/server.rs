//! `msgproxy serve`: starts every component and stops them in order.
//!
//! Shutdown (SIGTERM, Ctrl-C) keeps what is in flight safe:
//!
//! 1. `/readyz` answers `503 draining`, so a load balancer stops routing here. The listener
//!    stays open for `shutdown.drain_delay_secs`.
//! 2. The listener closes; requests already received are answered. Workers stop claiming.
//!    A message or event whose request has not started goes back to the queue at once; one
//!    whose request is on the wire is waited for, so its answer is recorded.
//! 3. After `shutdown.grace_secs` whatever still runs is abandoned. Nothing is lost by that:
//!    an abandoned message keeps its lease until it expires, and whoever takes it over retries
//!    the same session with the same idempotency key (`docs/architecture.md#queue`).

use std::future::Future;
use std::net::SocketAddr;
use std::time::Duration;

use anyhow::Context;
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use crate::state::AppState;
use crate::{api, billing, data, dispatcher, exports, mail, poller, stats, webhooks};

/// How a server run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stopped {
    /// Everything in flight finished within the grace period.
    Clean,
    /// The grace period ran out: the rest was abandoned to its leases.
    Forced,
}

/// Serves on `listener` until `shutdown` completes, then stops as described in the module docs.
/// `state.shutdown` is cancelled as part of stopping; the caller closes the database pool.
pub async fn run(
    state: AppState,
    listener: TcpListener,
    shutdown: impl Future<Output = ()> + Send,
) -> anyhow::Result<Stopped> {
    let config = state.config.clone();
    let cancel = state.shutdown.clone();

    let mut workers = JoinSet::new();
    workers.spawn(poller::run(state.clone(), cancel.clone()));
    for worker in 0..config.dispatcher.workers {
        workers.spawn(dispatcher::run_worker(
            state.clone(),
            cancel.clone(),
            worker,
        ));
    }
    for worker in 0..config.webhooks.workers {
        workers.spawn(webhooks::run_worker(state.clone(), cancel.clone(), worker));
    }
    if config.app.enabled {
        workers.spawn(mail::run_worker(state.clone(), cancel.clone()));
    }
    if config.billing.enabled {
        workers.spawn(billing::run_worker(state.clone(), cancel.clone()));
    }
    // The dashboard's daily counts; kept whether or not the dashboard is on, so that its charts
    // have a history when it is turned on.
    workers.spawn(stats::run_worker(state.clone(), cancel.clone()));
    // Retention, the purge of deleted workspaces, expired exports; and building exports.
    workers.spawn(data::run_worker(state.clone(), cancel.clone()));
    workers.spawn(exports::run_worker(state.clone(), cancel.clone()));

    let app = api::router(state.clone()).into_make_service_with_connect_info::<SocketAddr>();
    let stop_http = cancel.clone();
    let mut http = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(stop_http.cancelled_owned())
            .await
    });

    tokio::select! {
        () = shutdown => {}
        ended = &mut http => {
            // The listener died on its own: stop the workers and report why.
            cancel.cancel();
            while workers.join_next().await.is_some() {}
            ended.context("HTTP server task")?.context("HTTP server")?;
            anyhow::bail!("HTTP server stopped unexpectedly");
        }
    }

    state.set_draining();
    let drain = Duration::from_secs(config.shutdown.drain_delay_secs);
    let grace = Duration::from_secs(config.shutdown.grace_secs);
    tracing::info!(?drain, ?grace, "shutting down: draining");
    tokio::time::sleep(drain).await;

    cancel.cancel();
    let finished = tokio::time::timeout(grace, async {
        let served = (&mut http).await;
        while let Some(joined) = workers.join_next().await {
            if let Err(e) = joined {
                tracing::error!(error = %e, "a worker panicked while stopping");
            }
        }
        served
    })
    .await;

    match finished {
        Ok(served) => {
            served.context("HTTP server task")?.context("HTTP server")?;
            tracing::info!("stopped: everything in flight finished");
            Ok(Stopped::Clean)
        }
        Err(_) => {
            http.abort();
            workers.abort_all();
            while workers.join_next().await.is_some() {}
            tracing::warn!(
                ?grace,
                lease_secs = config.dispatcher.lease_secs,
                "stopped after the grace period: unfinished messages and events keep their \
                 leases and are taken over when those expire"
            );
            Ok(Stopped::Forced)
        }
    }
}
