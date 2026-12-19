//! E-mail to people with accounts: verification, password resets, invitations.
//!
//! A request never sends mail itself. It writes the message to `outbound_emails` in the
//! transaction that makes the change, and the worker here sends it, with retries: a slow or
//! failing mail server neither slows a request down nor loses a message.

use std::time::Duration;

use lettre::message::Mailbox;
use lettre::message::header::ContentType;
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;

use crate::config::Config;
use crate::state::AppState;
use crate::store::{self, OutboundEmail};

/// How long a worker holds an e-mail it is sending.
const LEASE: Duration = Duration::from_secs(120);
const BATCH: usize = 10;
const IDLE: Duration = Duration::from_secs(2);
/// Attempts before an e-mail is given up.
pub const MAX_ATTEMPTS: i32 = 8;
const RETRY_BASE_SECS: u64 = 30;
const RETRY_MAX_SECS: u64 = 3600;
/// How often expired logins, tokens and old e-mails are deleted.
const PURGE_EVERY: Duration = Duration::from_secs(600);
/// Expired tokens are kept this long, so that a late click says "expired", not "unknown".
const KEEP_EXPIRED_TOKENS: time::Duration = time::Duration::days(7);
/// Sent and failed e-mails (without their bodies) are kept this long.
pub const KEEP_EMAILS: time::Duration = time::Duration::days(30);

/// Where e-mail goes.
pub enum Mailer {
    Smtp {
        transport: Box<AsyncSmtpTransport<Tokio1Executor>>,
        from: Mailbox,
    },
    /// Development: the message is written to the log, at debug level with its body.
    Log,
}

impl Mailer {
    /// From a validated configuration.
    pub fn new(config: &Config) -> Result<Self, String> {
        let e = &config.email;
        match (&e.smtp_url, &e.from) {
            (Some(url), Some(from)) if config.app.enabled && !e.log_only => {
                let transport = AsyncSmtpTransport::<Tokio1Executor>::from_url(url)
                    .map_err(|e| format!("email.smtp_url: {e}"))?
                    .timeout(Some(Duration::from_secs(30)))
                    .build();
                let from = from
                    .parse()
                    .map_err(|e| format!("email.from {from:?}: {e}"))?;
                Ok(Mailer::Smtp {
                    transport: Box::new(transport),
                    from,
                })
            }
            _ => Ok(Mailer::Log),
        }
    }

    async fn send(&self, email: &OutboundEmail) -> Result<(), String> {
        match self {
            Mailer::Log => {
                tracing::info!(to = %email.to_address, subject = %email.subject,
                    "e-mail not sent (email.log_only)");
                tracing::debug!(to = %email.to_address, body = %email.body, "e-mail body");
                Ok(())
            }
            Mailer::Smtp { transport, from } => {
                let to: Mailbox = email
                    .to_address
                    .parse()
                    .map_err(|e| format!("the address does not parse: {e}"))?;
                let message = Message::builder()
                    .from(from.clone())
                    .to(to)
                    .subject(&email.subject)
                    .header(ContentType::TEXT_PLAIN)
                    .body(email.body.clone())
                    .map_err(|e| format!("building the message: {e}"))?;
                transport
                    .send(message)
                    .await
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            }
        }
    }
}

/// Delay before the `attempt`-th retry (1-based).
fn retry_delay(attempt: i32) -> Duration {
    let exponent = u32::try_from(attempt.saturating_sub(1).clamp(0, 20)).unwrap_or(20);
    Duration::from_secs(
        RETRY_BASE_SECS
            .saturating_mul(1u64 << exponent)
            .min(RETRY_MAX_SECS),
    )
}

/// Claims one batch of due e-mails and sends them. Returns how many were claimed.
pub async fn send_once(state: &AppState) -> anyhow::Result<usize> {
    let now = OffsetDateTime::now_utc();
    let lease = now + time::Duration::try_from(LEASE)?;
    let batch = store::claim_emails(&state.db, now, lease, BATCH as i64).await?;
    let claimed = batch.len();
    for email in batch {
        match state.mailer.send(&email).await {
            Ok(()) => store::email_sent(&state.db, email.id, OffsetDateTime::now_utc()).await?,
            Err(error) => {
                let attempt = email.attempts + 1;
                let next = (attempt < MAX_ATTEMPTS).then(|| {
                    OffsetDateTime::now_utc()
                        + time::Duration::try_from(retry_delay(attempt))
                            .unwrap_or(time::Duration::HOUR)
                });
                tracing::warn!(email_id = email.id, attempt, error = %error,
                    given_up = next.is_none(), "sending an e-mail failed");
                store::email_failed(&state.db, email.id, &error, next).await?;
            }
        }
    }
    Ok(claimed)
}

/// Sends e-mail until cancelled, and now and then deletes expired logins and tokens.
pub async fn run_worker(state: AppState, cancel: CancellationToken) {
    let mut last_purge: Option<tokio::time::Instant> = None;
    while !cancel.is_cancelled() {
        if last_purge.is_none_or(|at| at.elapsed() >= PURGE_EVERY) {
            last_purge = Some(tokio::time::Instant::now());
            let now = OffsetDateTime::now_utc();
            match store::purge_accounts(
                &state.db,
                now,
                now - KEEP_EXPIRED_TOKENS,
                now - KEEP_EMAILS,
            )
            .await
            {
                Ok(0) => {}
                Ok(rows) => tracing::debug!(rows, "purged expired logins, tokens and e-mails"),
                Err(e) => tracing::warn!(error = %e, "purging expired logins failed"),
            }
        }
        let pause = match send_once(&state).await {
            Ok(BATCH) => None,
            Ok(_) => Some(IDLE),
            Err(e) => {
                tracing::error!(error = %format!("{e:#}"), "sending e-mail failed");
                Some(IDLE)
            }
        };
        if let Some(pause) = pause {
            tokio::select! {
                () = cancel.cancelled() => break,
                () = tokio::time::sleep(pause) => {}
            }
        }
    }
}

// ---- the messages ---------------------------------------------------------------------------
//
// Links carry their token after `#`: a browser does not send the fragment to any server, so the
// token stays out of access logs and `Referer` headers. The dashboard reads it from there.

pub struct Email {
    pub subject: String,
    pub body: String,
}

pub fn verify_email(app_url: &str, token: &str) -> Email {
    Email {
        subject: "Confirm your e-mail address".into(),
        body: format!(
            "Confirm that this is your e-mail address, to start using msgproxy:\n\n\
             {app_url}/verify-email#token={token}\n\n\
             The link works for 48 hours. If you did not create an account, ignore this \
             e-mail: nothing happens without the link.\n"
        ),
    }
}

/// Sent when somebody signs up with an address that already has an account, instead of
/// telling whoever signed up that it has one.
pub fn account_exists(app_url: &str) -> Email {
    Email {
        subject: "You already have an account".into(),
        body: format!(
            "Somebody tried to create an account with this e-mail address, which already has \
             one. If that was you, log in:\n\n{app_url}/login\n\n\
             Forgot your password? Choose a new one here:\n\n{app_url}/forgot-password\n\n\
             If it was not you, ignore this e-mail: your account has not changed.\n"
        ),
    }
}

pub fn reset_password(app_url: &str, token: &str) -> Email {
    Email {
        subject: "Choose a new password".into(),
        body: format!(
            "Choose a new password for your msgproxy account:\n\n\
             {app_url}/reset-password#token={token}\n\n\
             The link works for one hour, once. Choosing a new password logs you out \
             everywhere. If you did not ask for this, ignore this e-mail: your password has \
             not changed.\n"
        ),
    }
}

pub fn invitation(app_url: &str, token: &str, workspace: &str, inviter: &str, role: &str) -> Email {
    Email {
        subject: format!("Join {workspace} on msgproxy"),
        body: format!(
            "{inviter} invited you to the workspace {workspace} on msgproxy, as {role}.\n\n\
             Accept the invitation:\n\n{app_url}/invitation#token={token}\n\n\
             The invitation is for this e-mail address and works for 7 days. Without an \
             account yet, create one with this address first.\n"
        ),
    }
}

// ---- billing ---------------------------------------------------------------------------------
//
// `billing` is the workspace's billing page in the App, where it pays.

pub fn trial_ending(workspace: &str, ends: &str, billing: &str) -> Email {
    Email {
        subject: format!("The trial of {workspace} ends on {ends}"),
        body: format!(
            "The trial of the workspace {workspace} on msgproxy ends on {ends}.\n\n\
             To keep sending messages after that, choose a plan and pay for the first \
             period:\n\n{billing}\n\n\
             Nothing is charged on its own: msgproxy stores no card.\n"
        ),
    }
}

pub fn renewal_due(workspace: &str, ends: &str, billing: &str) -> Email {
    Email {
        subject: format!("{workspace}: the period paid for ends on {ends}"),
        body: format!(
            "The period the workspace {workspace} paid for ends on {ends}.\n\n\
             Pay for the next one here:\n\n{billing}\n\n\
             Nothing is charged on its own: msgproxy stores no card.\n"
        ),
    }
}

pub fn payment_due(workspace: &str, suspends: &str, billing: &str) -> Email {
    Email {
        subject: format!("{workspace}: a payment is due"),
        body: format!(
            "The workspace {workspace} has no paid period left. It keeps working until \
             {suspends}; after that it cannot send messages until it is paid for (reading, \
             paying and exporting keep working).\n\n\
             Pay here:\n\n{billing}\n"
        ),
    }
}

pub fn suspended_for_payment(workspace: &str, billing: &str) -> Email {
    Email {
        subject: format!("{workspace} is suspended: payment overdue"),
        body: format!(
            "The workspace {workspace} is suspended because its payment is overdue: its \
             messages are refused. Everything else keeps working, and nothing is deleted.\n\n\
             It is sending again as soon as it is paid for:\n\n{billing}\n"
        ),
    }
}

pub fn subscription_cancelled(workspace: &str, billing: &str) -> Email {
    Email {
        subject: format!("{workspace}: the subscription has ended"),
        body: format!(
            "The subscription of the workspace {workspace} ended, as it was cancelled: its \
             messages are refused. Reading and exporting keep working.\n\n\
             To start again, pay for a period:\n\n{billing}\n"
        ),
    }
}

pub fn payment_failed(workspace: &str, amount: &str, billing: &str) -> Email {
    Email {
        subject: format!("{workspace}: the payment of {amount} did not go through"),
        body: format!(
            "A payment of {amount} for the workspace {workspace} did not go through, and \
             nothing was charged by msgproxy.\n\n\
             Try again, with another card or method if need be:\n\n{billing}\n"
        ),
    }
}

pub fn receipt(workspace: &str, invoice: &str, amount: &str, until: &str, link: &str) -> Email {
    Email {
        subject: format!("Receipt for {workspace}: invoice {invoice}"),
        body: format!(
            "Thank you: {amount} was received for the workspace {workspace} (invoice \
             {invoice}). It is paid for until {until}.\n\n\
             The receipt, to print or save as PDF:\n\n{link}\n"
        ),
    }
}

// ---- data ------------------------------------------------------------------------------------

pub fn workspace_deleting(workspace: &str, purge_at: &str, link: &str) -> Email {
    Email {
        subject: format!("{workspace} is being deleted"),
        body: format!(
            "The workspace {workspace} on msgproxy is being deleted. It sends nothing any more \
             and its numbers were unlinked. Its messages, events, keys and members are \
             removed on {purge_at}; invoices and payments are kept, as the law requires.\n\n\
             Until then you can export its data, or cancel the deletion:\n\n{link}\n"
        ),
    }
}

pub fn workspace_deletion_cancelled(workspace: &str, link: &str) -> Email {
    Email {
        subject: format!("{workspace} will not be deleted"),
        body: format!(
            "The deletion of the workspace {workspace} on msgproxy was cancelled: nothing is \
             removed. Its numbers have to be linked again before it sends:\n\n{link}\n"
        ),
    }
}

pub fn export_ready(workspace: &str, until: &str, link: &str) -> Email {
    Email {
        subject: format!("The export of {workspace} is ready"),
        body: format!(
            "The export of the workspace {workspace} (its messages, events and audit log) is \
             ready. Download it until {until}, logged in as an owner or admin of the \
             workspace:\n\n{link}\n\n\
             The link itself opens nothing without that login. After {until} the export is \
             deleted.\n"
        ),
    }
}

pub fn account_deleted(email: &str) -> Email {
    Email {
        subject: "Your msgproxy account is deleted".into(),
        body: format!(
            "The msgproxy account {email} was deleted, as you asked: you were logged out \
             everywhere and left every workspace you were a member of. If you did not ask \
             for this, reply to this e-mail.\n"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retries_back_off_to_an_hour() {
        assert_eq!(retry_delay(1), Duration::from_secs(30));
        assert_eq!(retry_delay(2), Duration::from_secs(60));
        assert_eq!(retry_delay(4), Duration::from_secs(240));
        assert_eq!(retry_delay(20), Duration::from_secs(3600));
    }

    #[test]
    fn links_carry_the_token_in_the_fragment() {
        let e = verify_email("https://app.example.com", "mpt_abc");
        assert!(
            e.body
                .contains("https://app.example.com/verify-email#token=mpt_abc")
        );
        let e = invitation(
            "https://app.example.com",
            "mpi_x",
            "acme",
            "ana@example.com",
            "admin",
        );
        assert!(e.subject.contains("acme"));
        assert!(e.body.contains("/invitation#token=mpi_x"));
    }
}
