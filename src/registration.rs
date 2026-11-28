//! Registration of msgproxy's webhook on node sessions.
//!
//! Receipts, status changes and inbound messages reach msgproxy through a webhook that has to
//! exist on every session, on its node. With `public_url` configured msgproxy keeps it there
//! itself: after each good poll of a node it looks at a few assigned sessions and makes the
//! node's list match what it wants.
//!
//! OpenWA's API (verified in its source) shapes the rules:
//!
//! - It does **not** de-duplicate: every `POST …/webhooks` adds a webhook, even for a URL that
//!   is already registered, and each one delivers every event. So msgproxy lists first, keeps
//!   one webhook with its URL, and deletes any other with the same URL.
//! - It never returns the secret. msgproxy therefore sends the secret whenever it cannot know
//!   that the node has the right one (a webhook it finds but did not register itself, or a
//!   changed configuration), and remembers what it registered as a fingerprint.
//! - Sessions that are no longer assigned get the webhook removed: msgproxy has no business
//!   receiving their messages.
//!
//! A session is claimed in the database before the node is called, so two msgproxy instances
//! never register the same session at once. The claim lasts `registration.retry_secs`; the
//! poller gives a node's upkeep less time than that, so a claim never runs out under the
//! instance that is still working on it.

use sha2::{Digest, Sha256};
use time::OffsetDateTime;

use crate::config::Config;
use crate::health::secs;
use crate::metrics::Counter;
use crate::nodes::Node;
use crate::openwa::{NodeClient, NodeError, RemoteWebhook, WebhookSpec};
use crate::state::AppState;
use crate::store::{self, HookSession};
use crate::{audit, breaker};

/// The events msgproxy needs, sorted. `message.receipt` is deliberately not among them: it is
/// per-device detail on top of `message.ack`.
pub const EVENTS: [&str; 5] = [
    "message.ack",
    "message.failed",
    "message.received",
    "session.disconnected",
    "session.status",
];
/// Deliveries OpenWA tries per event (its maximum is 5).
const RETRY_COUNT: i64 = 3;
/// Longest error text kept on a session.
const ERROR_MAX: usize = 300;

/// What msgproxy wants registered on the sessions of a node, or `None` when registration is
/// off (`public_url` not set).
pub fn spec(config: &Config, node: &str, webhook_secret: &str) -> Option<WebhookSpec> {
    let public_url = config.public_url.as_deref()?;
    Some(WebhookSpec {
        url: format!("{public_url}/v1/hooks/openwa/{node}"),
        events: EVENTS.iter().map(|e| (*e).to_owned()).collect(),
        secret: webhook_secret.to_owned(),
        retry_count: RETRY_COUNT,
    })
}

/// A keyed hash of everything registered, so a change of URL, events or secret is noticed.
/// Only the hash is stored. It is keyed with [`Node::fingerprint_key`], which is not in the
/// database, so a copy of the database gives nothing to test guesses of the secret against.
pub fn fingerprint(spec: &WebhookSpec, key: &[u8; 32]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(key);
    for part in [
        "v2",
        spec.url.as_str(),
        &spec.events.join(","),
        spec.secret.as_str(),
        &spec.retry_count.to_string(),
    ] {
        hasher.update(part.len().to_le_bytes());
        hasher.update(part.as_bytes());
    }
    hex::encode(hasher.finalize())
}

/// What to do on the node for one session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// No webhook with msgproxy's URL: add one.
    Create,
    /// Keep this one, but set its events, secret and state; delete the others.
    Update { id: String, extra: Vec<String> },
    /// This one is as wanted; delete the others.
    Keep { id: String, extra: Vec<String> },
}

/// Decides what to do from the node's list.
///
/// `registered` is the id of the webhook msgproxy registered for this session before, if any,
/// and `trusted` says it did so with exactly this configuration. Only then is the secret on
/// the node known to be right; in every other case it is sent again. The webhook msgproxy
/// registered is recognised by its id even when its URL no longer matches (`public_url` was
/// changed): it is moved, not left behind next to a new one.
pub fn decide(
    existing: &[RemoteWebhook],
    spec: &WebhookSpec,
    registered: Option<&str>,
    trusted: bool,
) -> Action {
    let mut ours: Vec<&RemoteWebhook> = existing
        .iter()
        .filter(|w| w.url == spec.url || Some(w.id.as_str()) == registered)
        .collect();
    // The one msgproxy registered first, then by id: the same choice every time.
    ours.sort_by(|a, b| {
        (Some(a.id.as_str()) != registered, &a.id).cmp(&(Some(b.id.as_str()) != registered, &b.id))
    });
    let Some((keep, rest)) = ours.split_first() else {
        return Action::Create;
    };
    let extra = rest.iter().map(|w| w.id.clone()).collect();
    let mut events = keep.events.clone();
    events.sort();
    let in_order = trusted
        && registered == Some(keep.id.as_str())
        && keep.url == spec.url
        && keep.active
        && events == spec.events;
    if in_order {
        Action::Keep {
            id: keep.id.clone(),
            extra,
        }
    } else {
        Action::Update {
            id: keep.id.clone(),
            extra,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RegistrationReport {
    pub created: usize,
    pub updated: usize,
    pub unchanged: usize,
    pub removed: usize,
    pub failed: usize,
}

fn truncate(s: &str) -> String {
    if s.len() <= ERROR_MAX {
        return s.to_owned();
    }
    let mut end = ERROR_MAX;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

/// Makes the node's webhooks for one session match `spec`. Returns the webhook's id and what
/// was done (`created`, `updated` or `unchanged`).
async fn sync_one(
    client: &NodeClient,
    session: &HookSession,
    spec: &WebhookSpec,
    wanted: &str,
) -> Result<(String, &'static str), NodeError> {
    let existing = client.list_webhooks(&session.remote_id).await?;
    // The secret on the node is known to be right only for a webhook registered with this
    // very configuration.
    let trusted = session.hook_fingerprint.as_deref() == Some(wanted);
    let (id, extra, done) = match decide(&existing, spec, session.hook_id.as_deref(), trusted) {
        Action::Create => {
            let created = client.create_webhook(&session.remote_id, spec).await?;
            (created.id, Vec::new(), "created")
        }
        Action::Update { id, extra } => {
            client.update_webhook(&session.remote_id, &id, spec).await?;
            (id, extra, "updated")
        }
        Action::Keep { id, extra } => (id, extra, "unchanged"),
    };
    // Only after the one to keep is in order: there is never a moment without a webhook.
    for duplicate in &extra {
        client.delete_webhook(&session.remote_id, duplicate).await?;
    }
    Ok((id, done))
}

/// Runs after a successful poll of `node`: registers, repairs and removes msgproxy's webhook
/// on a few of its sessions.
pub async fn after_poll(
    state: &AppState,
    node: &Node,
    now: OffsetDateTime,
) -> anyhow::Result<RegistrationReport> {
    let mut report = RegistrationReport::default();
    let Some(spec) = spec(&state.config, &node.name, &node.webhook_secret) else {
        return Ok(report);
    };
    let client = &node.client;
    let wanted = fingerprint(&spec, &node.fingerprint_key);
    let node = node.name.as_str();
    let config = &state.config.registration;
    let retry_at = now + secs(config.retry_secs);
    let count = |result: &str| {
        state.metrics.inc(
            Counter::HookRegistrations,
            &[("node", node), ("result", result)],
        );
    };

    // One session is claimed at a time, just before the node is asked about it: when the time
    // for this node's upkeep runs out (`poller`), no session is left claimed and untouched.
    for _ in 0..config.per_poll {
        let due = store::claim_hook_syncs(
            &state.db,
            node,
            now,
            &wanted,
            now - secs(config.recheck_secs),
            retry_at,
            1,
        )
        .await?;
        let Some(session) = due.first() else {
            break;
        };
        match sync_one(client, session, &spec, &wanted).await {
            Ok((hook_id, done)) => {
                store::hook_synced(&state.db, session.id, &hook_id, &wanted, now).await?;
                count(done);
                match done {
                    "created" => report.created += 1,
                    "updated" => report.updated += 1,
                    _ => report.unchanged += 1,
                }
                if done != "unchanged" {
                    tracing::info!(node, session = %session.remote_id, done, "node webhook registered");
                    audit::system(
                        state,
                        session.tenant_id,
                        "registration",
                        "session.webhook_registered",
                        Some(("session", &session.id.to_string())),
                        serde_json::json!({ "node": node, "result": done }),
                    )
                    .await;
                }
            }
            Err(e) => {
                report.failed += 1;
                count("failed");
                tracing::warn!(node, session = %session.remote_id, error = %e,
                    "registering the node webhook failed; if the node refuses the address, \
                     allow msgproxy's host in its SSRF_ALLOWED_HOSTS");
                store::hook_failed(&state.db, session.id, &truncate(&e.to_string())).await?;
                if e.is_connect() {
                    // The node is gone: count it once and leave the rest for when it is back.
                    breaker::record_failure(state, node, &e.to_string(), false, now).await?;
                    return Ok(report);
                }
            }
        }
    }

    for _ in 0..config.per_poll {
        let stale = store::claim_hook_removals(&state.db, node, now, retry_at, 1).await?;
        let Some(session) = stale.first() else {
            break;
        };
        let Some(hook_id) = session.hook_id.as_deref() else {
            continue;
        };
        match client.delete_webhook(&session.remote_id, hook_id).await {
            Ok(()) => {
                store::hook_removed(&state.db, session.id).await?;
                report.removed += 1;
                count("removed");
                tracing::info!(node, session = %session.remote_id, "node webhook removed");
            }
            Err(e) => {
                report.failed += 1;
                count("failed");
                tracing::warn!(node, session = %session.remote_id, error = %e,
                    "removing the node webhook failed");
                if e.is_connect() {
                    breaker::record_failure(state, node, &e.to_string(), false, now).await?;
                    return Ok(report);
                }
            }
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wanted() -> WebhookSpec {
        WebhookSpec {
            url: "https://mp.example.com/v1/hooks/openwa/node-1".into(),
            events: EVENTS.iter().map(|e| (*e).to_owned()).collect(),
            secret: "0123456789abcdef".into(),
            retry_count: RETRY_COUNT,
        }
    }

    fn hook(id: &str, url: &str, events: &[&str], active: bool) -> RemoteWebhook {
        RemoteWebhook {
            id: id.into(),
            url: url.into(),
            events: events.iter().map(|e| (*e).to_owned()).collect(),
            active,
            retry_count: Some(3),
        }
    }

    fn ours(id: &str) -> RemoteWebhook {
        hook(id, &wanted().url, &EVENTS, true)
    }

    #[test]
    fn the_wanted_events_are_sorted_and_known_to_openwa() {
        let mut sorted = EVENTS;
        sorted.sort_unstable();
        assert_eq!(
            sorted, EVENTS,
            "the comparison with a node's list relies on the order"
        );
    }

    #[test]
    fn the_spec_comes_from_the_public_url_and_the_nodes_secret() {
        let text = r#"
            public_url = "https://mp.example.com"
            database_url = "postgres://x"
            [[nodes]]
            name = "node-1"
            base_url = "https://wa.example.com"
            api_key = "k"
            webhook_secret = "0123456789abcdef"
        "#;
        let config = Config::parse(text).unwrap();
        assert_eq!(spec(&config, "node-1", "0123456789abcdef"), Some(wanted()));
        let off = Config::parse(&text.replace("public_url", "# public_url")).unwrap();
        assert_eq!(
            spec(&off, "node-1", "0123456789abcdef"),
            None,
            "no public_url: registration is off"
        );
    }

    #[test]
    fn nothing_registered_means_create() {
        assert_eq!(decide(&[], &wanted(), None, false), Action::Create);
        // Somebody else's webhooks on the session are not msgproxy's business.
        let other = hook(
            "x",
            "https://crm.example.com/hook",
            &["message.received"],
            true,
        );
        assert_eq!(decide(&[other], &wanted(), None, false), Action::Create);
        // Another msgproxy node name is another URL, and so not this session's webhook.
        let sibling = hook(
            "y",
            "https://mp.example.com/v1/hooks/openwa/node-2",
            &EVENTS,
            true,
        );
        assert_eq!(decide(&[sibling], &wanted(), None, false), Action::Create);
    }

    #[test]
    fn a_webhook_msgproxy_registered_itself_is_kept_as_it_is() {
        assert_eq!(
            decide(&[ours("a")], &wanted(), Some("a"), true),
            Action::Keep {
                id: "a".into(),
                extra: vec![]
            }
        );
        // The node may list events in any order.
        let shuffled = hook(
            "a",
            &wanted().url,
            &[
                "session.status",
                "message.ack",
                "message.received",
                "session.disconnected",
                "message.failed",
            ],
            true,
        );
        assert!(matches!(
            decide(&[shuffled], &wanted(), Some("a"), true),
            Action::Keep { .. }
        ));
    }

    #[test]
    fn a_webhook_that_may_differ_is_set_again() {
        let update = |id: &str| Action::Update {
            id: id.into(),
            extra: vec![],
        };
        // Found, but not registered by msgproxy (or with another configuration): the secret on
        // the node is unknown, so it is sent.
        assert_eq!(decide(&[ours("a")], &wanted(), None, false), update("a"));
        assert_eq!(
            decide(&[ours("a")], &wanted(), Some("gone"), true),
            update("a")
        );
        // Registered by msgproxy, but for another configuration (a changed secret).
        assert_eq!(
            decide(&[ours("a")], &wanted(), Some("a"), false),
            update("a")
        );
        // Registered by msgproxy under an earlier public_url: recognised by its id and moved,
        // rather than left behind next to a new one.
        let moved = hook(
            "a",
            "https://old.example.com/v1/hooks/openwa/node-1",
            &EVENTS,
            true,
        );
        assert_eq!(
            decide(std::slice::from_ref(&moved), &wanted(), Some("a"), false),
            update("a")
        );
        assert_eq!(
            decide(&[moved, ours("b")], &wanted(), Some("a"), false),
            Action::Update {
                id: "a".into(),
                extra: vec!["b".into()]
            }
        );
        // Switched off, or with other events.
        let off = hook("a", &wanted().url, &EVENTS, false);
        assert_eq!(decide(&[off], &wanted(), Some("a"), true), update("a"));
        let fewer = hook("a", &wanted().url, &["message.ack"], true);
        assert_eq!(decide(&[fewer], &wanted(), Some("a"), true), update("a"));
        let all = hook("a", &wanted().url, &["*"], true);
        assert_eq!(decide(&[all], &wanted(), Some("a"), true), update("a"));
    }

    #[test]
    fn duplicates_with_msgproxys_url_are_deleted_and_the_known_one_kept() {
        let list = [ours("c"), ours("a"), ours("b")];
        assert_eq!(
            decide(&list, &wanted(), Some("b"), true),
            Action::Keep {
                id: "b".into(),
                extra: vec!["a".into(), "c".into()]
            }
        );
        // None of them known: the same one is chosen every time, whatever the list's order.
        let chosen = decide(&list, &wanted(), None, false);
        let mut reversed = list.clone();
        reversed.reverse();
        assert_eq!(chosen, decide(&reversed, &wanted(), None, false));
        assert_eq!(
            chosen,
            Action::Update {
                id: "a".into(),
                extra: vec!["b".into(), "c".into()]
            }
        );
    }

    #[test]
    fn the_fingerprint_changes_with_anything_registered_and_hides_the_secret() {
        let key = [7u8; 32];
        let fingerprint = |spec: &WebhookSpec| super::fingerprint(spec, &key);
        let base = fingerprint(&wanted());
        assert_eq!(base, fingerprint(&wanted()));
        assert_ne!(
            base,
            super::fingerprint(&wanted(), &[8u8; 32]),
            "keyed: without the node's key the stored value cannot be reproduced"
        );
        assert_eq!(base.len(), 64);
        assert!(!base.contains("0123456789abcdef"));
        let changed = [
            WebhookSpec {
                url: "https://other.example.com/v1/hooks/openwa/node-1".into(),
                ..wanted()
            },
            WebhookSpec {
                secret: "another-secret-000".into(),
                ..wanted()
            },
            WebhookSpec {
                events: vec!["message.ack".into()],
                ..wanted()
            },
            WebhookSpec {
                retry_count: 5,
                ..wanted()
            },
        ];
        for other in changed {
            assert_ne!(fingerprint(&other), base, "{other:?}");
        }
        // Parts cannot be shifted from one field into the next.
        let a = WebhookSpec {
            url: "https://x/ab".into(),
            events: vec!["c".into()],
            ..wanted()
        };
        let b = WebhookSpec {
            url: "https://x/a".into(),
            events: vec!["bc".into()],
            ..wanted()
        };
        assert_ne!(fingerprint(&a), fingerprint(&b));
    }
}
