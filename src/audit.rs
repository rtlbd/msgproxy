//! Audit log: who did what. Records are written by the API (in the transaction that makes the
//! change), by the CLI and by msgproxy's own components.

use serde_json::Value;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::state::AppState;
use crate::store::{self, AuditEntry};

/// Who is acting.
#[derive(Debug, Clone)]
pub enum Actor {
    /// A client, by API key.
    ApiKey { id: Uuid, prefix: String },
    /// A person at the CLI, by operating-system user name.
    Operator { user: String },
    /// msgproxy itself, by component.
    System { component: &'static str },
    /// A person logged in to the dashboard, by user id and e-mail address.
    User { id: Uuid, email: String },
    /// An operator logged in to the Console, by user id and e-mail address. Recorded as
    /// `operator`, like the CLI, with the user's id.
    Console { id: Uuid, email: String },
}

/// One thing that was done. Borrowed pieces are assembled into a [`store::AuditEntry`].
#[derive(Debug, Clone)]
pub struct Record<'a> {
    pub actor: &'a Actor,
    pub tenant_id: Option<Uuid>,
    pub action: &'a str,
    /// `(type, id)` of what was acted on.
    pub target: Option<(&'a str, &'a str)>,
    pub detail: Value,
    pub ip: Option<&'a str>,
    pub request_id: Option<&'a str>,
    pub at: OffsetDateTime,
}

impl Actor {
    /// `(actor_type, actor_id, actor_name)` of an audit record.
    pub fn columns(&self) -> (&'static str, Option<String>, Option<&str>) {
        match self {
            Actor::ApiKey { id, prefix } => ("api_key", Some(id.to_string()), Some(prefix)),
            Actor::Operator { user } => ("operator", None, Some(user)),
            Actor::System { component } => ("system", None, Some(component)),
            Actor::User { id, email } => ("user", Some(id.to_string()), Some(email)),
            Actor::Console { id, email } => ("operator", Some(id.to_string()), Some(email)),
        }
    }
}

impl Record<'_> {
    pub async fn write(&self, db: impl sqlx::PgExecutor<'_>) -> sqlx::Result<()> {
        let (actor_type, actor_id, actor_name) = self.actor.columns();
        store::insert_audit(
            db,
            &AuditEntry {
                at: self.at,
                tenant_id: self.tenant_id,
                actor_type,
                actor_id: actor_id.as_deref(),
                actor_name,
                action: self.action,
                target_type: self.target.map(|(kind, _)| kind),
                target_id: self.target.map(|(_, id)| id),
                detail: &self.detail,
                ip: self.ip,
                request_id: self.request_id,
            },
        )
        .await
    }
}

/// Records something msgproxy did on its own. Never fails the caller: a missing audit record
/// must not stop a circuit from opening or a session from recovering, so it is only logged.
pub async fn system(
    state: &AppState,
    tenant_id: Option<Uuid>,
    component: &'static str,
    action: &str,
    target: Option<(&str, &str)>,
    detail: Value,
) {
    let actor = Actor::System { component };
    let record = Record {
        actor: &actor,
        tenant_id,
        action,
        target,
        detail,
        ip: None,
        request_id: None,
        at: OffsetDateTime::now_utc(),
    };
    if let Err(e) = record.write(&state.db).await {
        tracing::error!(action, error = %e, "writing the audit log failed");
    }
}
