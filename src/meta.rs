//! Meta's WhatsApp Cloud API (Graph API): client and send-outcome classification.
//!
//! A node of provider `meta-cloud` is one WhatsApp Business Account. Its phone numbers are the
//! node's sessions: msgproxy lists them (`GET /{account}/phone_numbers`), sends through one
//! (`POST /{phone-number-id}/messages`) and hears about deliveries and inbound messages from
//! Meta's webhooks (`src/meta_hooks.rs`).
//!
//! Two facts shape everything here, and both differ from OpenWA:
//!
//! - **There is no idempotency key.** Sending the same request twice sends two messages. An
//!   attempt whose answer msgproxy did not get is therefore never repeated. Every send carries
//!   the message's id as `biz_opaque_callback_data`, which Meta returns in the message's status
//!   webhooks: that is how an uncertain attempt is settled (`docs/architecture.md`).
//! - **Meta answers a send with the message's id or with an error object.** The error's
//!   `code` says what happened; Meta's guidance is to go by it and not by the HTTP status. A
//!   code that names a check made before sending (the token, a limit, the recipient, the
//!   template) proves that nothing was sent. A code for Meta's own failures, an answer without
//!   an error object (a proxy's page, a timeout, a broken body) proves nothing.

use std::time::Duration;

use reqwest::{StatusCode, Url, header};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::config::NodeConfig;
use crate::openwa::{NodeError, RemoteRestriction, RemoteSession, SendOutcome, SendResult};

/// Longest error text kept from an answer.
const DETAIL_MAX: usize = 300;
/// Phone numbers asked for per page, and the most pages read in one listing.
const PAGE_SIZE: &str = "100";
const MAX_PAGES: usize = 100;
/// The fields read of every phone number.
const NUMBER_FIELDS: &str = "id,display_phone_number,verified_name,quality_rating,status,\
                             code_verification_status,platform_type,health_status";

/// What a message says: a text, or a message template with its parameters.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Content<'a> {
    Text(&'a str),
    /// `{"name": …, "language": …, "components": […]}` as `POST /v1/messages` takes it.
    Template(&'a Value),
}

#[derive(Debug, Clone)]
pub struct MetaClient {
    name: String,
    base: Url,
    version: String,
    account_id: String,
    token: String,
    http: reqwest::Client,
}

/// A business phone number as `GET /{account}/phone_numbers` lists it. Unknown fields are
/// ignored; every field but the id may be missing.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct PhoneNumber {
    pub id: String,
    #[serde(default)]
    pub display_phone_number: Option<String>,
    #[serde(default)]
    pub verified_name: Option<String>,
    /// `GREEN`, `YELLOW`, `RED`, or `UNKNOWN` / `NA` while Meta has no rating.
    #[serde(default)]
    pub quality_rating: Option<String>,
    /// `CONNECTED` for a number that can be used; otherwise why not (`PENDING`, `BANNED`, …).
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub code_verification_status: Option<String>,
    /// `CLOUD_API` for a number registered for this API.
    #[serde(default)]
    pub platform_type: Option<String>,
    #[serde(default)]
    pub health_status: Option<HealthStatus>,
}

/// Meta's own verdict on whether the number can send, across the number, its account, its
/// business and the app.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct HealthStatus {
    /// `AVAILABLE`, `LIMITED` or `BLOCKED`.
    #[serde(default)]
    pub can_send_message: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct NumberPage {
    #[serde(default)]
    data: Vec<PhoneNumber>,
    #[serde(default)]
    paging: Option<Paging>,
}

#[derive(Debug, Default, Deserialize)]
struct Paging {
    #[serde(default)]
    cursors: Option<Cursors>,
    #[serde(default)]
    next: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct Cursors {
    #[serde(default)]
    after: Option<String>,
}

/// Lower case, and only the characters Meta's enumerations are written in.
fn enum_text(value: &str) -> String {
    value
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .take(40)
        .collect::<String>()
        .to_ascii_lowercase()
}

/// The phone number as a session of its node.
///
/// - `status` is `ready` for a connected (or flagged) number that is registered for the Cloud
///   API, and the number's own status otherwise (`pending`, `banned`, `not_on_cloud_api`, …), which makes it
///   ineligible with the reason `status_<that>`.
/// - A number Meta has blocked from sending carries the restriction `blocked`.
/// - There is no engine to load: `engine_loaded` is always true.
pub fn session_of(number: &PhoneNumber) -> RemoteSession {
    let own = number.status.as_deref().map(enum_text).unwrap_or_default();
    let on_cloud_api = number
        .platform_type
        .as_deref()
        .is_none_or(|p| p.eq_ignore_ascii_case("CLOUD_API"));
    let status = if !on_cloud_api {
        "not_on_cloud_api".to_owned()
    } else if own == "connected" || own == "flagged" {
        // `FLAGGED` is Meta's warning that the number's quality is low. It still sends; its
        // rating (`quality`) is what moves it behind the tenant's other numbers.
        "ready".to_owned()
    } else if own.is_empty() {
        "unknown".to_owned()
    } else {
        own
    };
    let blocked = number
        .health_status
        .as_ref()
        .and_then(|h| h.can_send_message.as_deref())
        .is_some_and(|v| v.eq_ignore_ascii_case("BLOCKED"));
    let quality = number
        .quality_rating
        .as_deref()
        .map(enum_text)
        .filter(|q| matches!(q.as_str(), "green" | "yellow" | "red"));
    RemoteSession {
        id: number.id.clone(),
        name: number.verified_name.clone(),
        status,
        phone: number
            .display_phone_number
            .as_deref()
            .map(|shown| {
                shown
                    .chars()
                    .filter(char::is_ascii_digit)
                    .collect::<String>()
            })
            .filter(|digits| !digits.is_empty()),
        engine_loaded: true,
        last_active: None,
        restriction: blocked.then(|| RemoteRestriction {
            kind: "blocked".to_owned(),
            expires_at: None,
        }),
        quality,
    }
}

impl MetaClient {
    /// `default_version` is used when the node names no API version of its own.
    pub fn new(cfg: &NodeConfig, default_version: &str) -> Result<Self, String> {
        let base = Url::parse(cfg.base_url.trim_end_matches('/'))
            .map_err(|e| format!("node {}: base_url: {e}", cfg.name))?;
        if base.cannot_be_a_base() {
            return Err(format!("node {}: base_url cannot be a base URL", cfg.name));
        }
        let Some(account_id) = cfg.account_id.clone() else {
            return Err(format!("node {}: account_id is not set", cfg.name));
        };
        let timeout = Duration::from_secs(cfg.timeout_secs);
        let http = reqwest::Client::builder()
            .timeout(timeout)
            .connect_timeout(timeout.min(Duration::from_secs(10)))
            // A redirect would carry the access token to wherever it points.
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("msgproxy/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| format!("node {}: HTTP client: {e}", cfg.name))?;
        Ok(Self {
            name: cfg.name.clone(),
            base,
            version: cfg
                .api_version
                .clone()
                .unwrap_or_else(|| default_version.to_owned()),
            account_id,
            token: cfg.api_key.clone(),
            http,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// The id of the WhatsApp Business Account.
    pub fn account_id(&self) -> &str {
        &self.account_id
    }

    /// `base` + `/{version}/…segments`, each segment percent-encoded.
    fn url(&self, segments: &[&str]) -> Url {
        let mut url = self.base.clone();
        {
            // `cannot_be_a_base` was rejected in `new`, so this cannot fail.
            let mut path = url
                .path_segments_mut()
                .expect("base URL validated in MetaClient::new");
            path.pop_if_empty().push(&self.version);
            for segment in segments {
                path.push(segment);
            }
        }
        url
    }

    /// `GET /{account}/phone_numbers`: every phone number of the business account.
    ///
    /// Pages are followed by their cursor, on the configured address only: the `next` URL an
    /// answer carries is never requested, so the token cannot be sent anywhere else.
    pub async fn list_phone_numbers(&self) -> Result<Vec<PhoneNumber>, NodeError> {
        let mut numbers = Vec::new();
        let mut after: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let mut url = self.url(&[&self.account_id, "phone_numbers"]);
            {
                let mut query = url.query_pairs_mut();
                query.append_pair("fields", NUMBER_FIELDS);
                query.append_pair("limit", PAGE_SIZE);
                if let Some(after) = &after {
                    query.append_pair("after", after);
                }
            }
            let transport = |source| NodeError::Transport {
                node: self.name.clone(),
                source,
            };
            let response = self
                .http
                .get(url)
                .bearer_auth(&self.token)
                .send()
                .await
                .map_err(|e| transport(e.without_url()))?;
            let status = response.status();
            let body = response
                .bytes()
                .await
                .map_err(|e| transport(e.without_url()))?;
            if !status.is_success() {
                let detail = error_detail(status, &body);
                let code = serde_json::from_slice::<ErrorBody>(&body)
                    .ok()
                    .and_then(|b| b.error)
                    .and_then(|e| e.code);
                // The call limits of the app (4), of the account (80007) and of the management
                // API (80008): the account is there, it is only being asked too often.
                return Err(if matches!(code, Some(4 | 80007 | 80008)) {
                    NodeError::Throttled {
                        node: self.name.clone(),
                        detail,
                    }
                } else {
                    NodeError::Status {
                        node: self.name.clone(),
                        status: status.as_u16(),
                        detail,
                    }
                });
            }
            let page: NumberPage =
                serde_json::from_slice(&body).map_err(|e| NodeError::Invalid {
                    node: self.name.clone(),
                    detail: e.to_string(),
                })?;
            let got = page.data.len();
            numbers.extend(page.data);
            let paging = page.paging.unwrap_or_default();
            after = paging.cursors.and_then(|c| c.after);
            if paging.next.is_none() || after.is_none() || got == 0 {
                return Ok(numbers);
            }
        }
        // A listing that was cut short would make every number after the cut look removed.
        Err(NodeError::Invalid {
            node: self.name.clone(),
            detail: format!("the account lists more than {MAX_PAGES} pages of phone numbers"),
        })
    }

    /// The business account's phone numbers as sessions.
    pub async fn list_sessions(&self) -> Result<Vec<RemoteSession>, NodeError> {
        Ok(self
            .list_phone_numbers()
            .await?
            .iter()
            .filter(|n| !n.id.is_empty())
            .map(session_of)
            .collect())
    }

    /// `POST /{phone-number-id}/messages`. `to` is the recipient's number in digits;
    /// `callback` comes back in the message's status webhooks.
    pub async fn send(
        &self,
        phone_number_id: &str,
        to: &str,
        content: Content<'_>,
        callback: &str,
    ) -> SendResult {
        let url = self.url(&[phone_number_id, "messages"]);
        let response = self
            .http
            .post(url)
            .bearer_auth(&self.token)
            .json(&send_body(to, content, callback))
            .send()
            .await;
        let response = match response {
            Ok(r) => r,
            Err(e) => {
                let connect_failed = e.is_connect();
                // The outcome's text ends up in the message's `error`, which the tenant reads.
                let e = e.without_url();
                return SendResult {
                    outcome: classify_transport(&e),
                    http_status: None,
                    connect_failed,
                };
            }
        };
        let status = response.status();
        let retry_after = response
            .headers()
            .get(header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(Duration::from_secs);
        // A body that cannot be read leaves the status to decide, as an empty body would.
        let body = response.bytes().await.unwrap_or_default();
        SendResult {
            outcome: classify(status, &body, retry_after),
            http_status: Some(status.as_u16()),
            connect_failed: false,
        }
    }
}

/// The request body of a send.
pub fn send_body(to: &str, content: Content<'_>, callback: &str) -> Value {
    let mut body = json!({
        "messaging_product": "whatsapp",
        "recipient_type": "individual",
        // With the plus sign: without it Meta may put the business number's own country code
        // in front, and the message would go to somebody else.
        "to": format!("+{to}"),
        "biz_opaque_callback_data": callback,
    });
    match content {
        Content::Text(text) => {
            body["type"] = json!("text");
            body["text"] = json!({ "body": text });
        }
        Content::Template(template) => {
            let mut sent = json!({
                "name": template["name"],
                "language": { "code": template["language"] },
            });
            if let Some(components) = template.get("components").filter(|c| !c.is_null()) {
                sent["components"] = components.clone();
            }
            body["type"] = json!("template");
            body["template"] = sent;
        }
    }
    body
}

#[derive(Debug, Default, Deserialize)]
struct SentBody {
    #[serde(default)]
    messages: Vec<SentMessage>,
}

#[derive(Debug, Default, Deserialize)]
struct SentMessage {
    #[serde(default)]
    id: Option<String>,
}

/// Meta's error object: `{"error": {"message", "type", "code", "error_subcode",
/// "error_data": {"details"}, "fbtrace_id"}}`.
#[derive(Debug, Default, Deserialize)]
struct ErrorBody {
    #[serde(default)]
    error: Option<GraphError>,
}

#[derive(Debug, Default, Deserialize)]
struct GraphError {
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    code: Option<i64>,
    #[serde(default)]
    error_subcode: Option<i64>,
    #[serde(default)]
    error_data: Option<ErrorData>,
}

#[derive(Debug, Default, Deserialize)]
struct ErrorData {
    #[serde(default)]
    details: Option<String>,
}

/// What an error code says about a send that Meta answered with an error object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refusal {
    /// The message itself is at fault (its recipient, its text, its template): it would be
    /// refused through any number. Final.
    Message,
    /// This number, its account, its token or its rate limits stand in the way: nothing was
    /// sent, and another session may send it.
    Session,
    /// Meta failed while handling the request. Whether the message went out is not known.
    Uncertain,
}

/// The class of a Cloud API error code. Meta's guidance is to go by the code, not by the HTTP
/// status (which its documentation no longer lists), so the status plays no part here. The
/// table, with each code's meaning, is in `docs/architecture.md#delivery-semantics`.
fn refusal(code: i64, subcode: Option<i64>) -> Refusal {
    match code {
        // "Object with ID … does not exist, or missing permissions": the Graph API's answer
        // for a phone number that was removed, or that the token does not cover. That is
        // about the number, although the code (100) is otherwise about the request.
        100 if subcode == Some(33) => Refusal::Session,
        // The message: a parameter (100, 131008, 131009, 135000), the recipient (131021 is the
        // sender itself, 131026 cannot receive it, 131030 is not on a test number's list,
        // 130472 is in an experiment, 131050 stopped marketing messages), the
        // customer-service window (131047), the per-recipient marketing limit (131049), the
        // message's type or media (131051, 131052, 131053), and templates (132000 to 132999:
        // not found, parameters, paused, disabled).
        //
        // Also here: too many messages from this number to this one recipient (131056, the
        // pair rate limit). It is a limit, but one recipient's: treated as the number's, it
        // would cool the number down for everybody because of one busy chat.
        100 | 130472 | 131008 | 131009 | 131021 | 131026 | 131030 | 131047 | 131049 | 131050
        | 131051 | 131052 | 131053 | 131056 | 135000 => Refusal::Message,
        132000..=132999 => Refusal::Message,
        // Meta's own trouble: an unknown error (1, 131000), a service that is temporarily
        // unavailable (2, 131016, 133004). Nothing says the message was not handed on first.
        1 | 2 | 131000 | 131016 | 133004 => Refusal::Uncertain,
        // Who is sending, checked before anything is sent: the token (0, 190), permissions
        // (3, 10, 200 to 299), policy (368), rate limits of the app (4), the account (80007),
        // the number (130429) and spam protection (131048), the account or the number itself (131005, 131031, 131042, 131045, 131057,
        // 131064, 133000 to 133999: not registered, …).
        0
        | 3
        | 4
        | 10
        | 190
        | 200..=299
        | 368
        | 80007
        | 130429
        | 131005
        | 131031
        | 131042
        | 131045
        | 131048
        | 131057
        | 131064
        | 133000..=133999 => Refusal::Session,
        // A code this version does not know says nothing it can rely on: not that the
        // message was refused before it was sent, and not that it went out.
        _ => Refusal::Uncertain,
    }
}

/// The class of Meta's answer to a send.
///
/// - `2xx` with a message id: accepted.
/// - An answer with Meta's error object: the error's code decides ([`refusal`]).
/// - Anything else (a `2xx` without a message id, a proxy's error page, an empty body) is no
///   answer of the API to this send: it proves nothing.
///
/// `Ambiguous` means "never send this again" here: there is no idempotency key
/// ([`crate::config::Provider::retry_is_idempotent`]).
pub fn classify(status: StatusCode, body: &[u8], retry_after: Option<Duration>) -> SendOutcome {
    let uncertain = |detail: String| SendOutcome::Ambiguous {
        detail,
        retry_after: None,
        blame_session: true,
    };
    if status.is_success() {
        let sent: SentBody = serde_json::from_slice(body).unwrap_or_default();
        let id = sent
            .messages
            .into_iter()
            .find_map(|m| m.id)
            .filter(|id| !id.is_empty());
        return match id {
            Some(id) => SendOutcome::Sent {
                provider_message_id: Some(id),
            },
            // Accepted by something, but not confirmed as a message: the webhook will tell.
            None => uncertain(format!("HTTP {} without a message id", status.as_u16())),
        };
    }
    let detail = error_detail(status, body);
    let error = serde_json::from_slice::<ErrorBody>(body)
        .ok()
        .and_then(|b| b.error);
    let Some((code, subcode)) = error.and_then(|e| Some((e.code?, e.error_subcode))) else {
        return uncertain(detail);
    };
    match refusal(code, subcode) {
        Refusal::Message => SendOutcome::Rejected { detail },
        Refusal::Session => SendOutcome::NotSent {
            detail,
            retry_after,
        },
        Refusal::Uncertain => uncertain(detail),
    }
}

/// A transport failure: only a failed connection proves the request never left.
pub fn classify_transport(error: &reqwest::Error) -> SendOutcome {
    let detail = truncate(&format!("transport: {error}"));
    if error.is_connect() {
        SendOutcome::NotSent {
            detail,
            retry_after: None,
        }
    } else {
        SendOutcome::Ambiguous {
            detail,
            retry_after: None,
            blame_session: true,
        }
    }
}

/// `HTTP <status> <code>: <message> (<details>)`, or the start of a body that is no error
/// object.
pub fn error_detail(status: StatusCode, body: &[u8]) -> String {
    let parsed = serde_json::from_slice::<ErrorBody>(body)
        .ok()
        .and_then(|b| b.error);
    let text = match parsed {
        Some(error) => {
            let code = error.code.map(|c| format!(" {c}")).unwrap_or_default();
            let message = error.message.unwrap_or_default();
            let details = error
                .error_data
                .and_then(|d| d.details)
                .filter(|d| !d.is_empty() && *d != message)
                .map(|d| format!(" ({d})"))
                .unwrap_or_default();
            format!(
                "HTTP {}{code}: {}{details}",
                status.as_u16(),
                message.trim()
            )
        }
        None => format!(
            "HTTP {}: {}",
            status.as_u16(),
            String::from_utf8_lossy(body).trim()
        ),
    };
    truncate(&text.replace('\0', ""))
}

fn truncate(s: &str) -> String {
    if s.len() <= DETAIL_MAX {
        return s.to_owned();
    }
    let mut end = DETAIL_MAX;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn error(code: i64, message: &str) -> Vec<u8> {
        json!({ "error": {
            "message": message, "type": "OAuthException", "code": code,
            "error_data": { "messaging_product": "whatsapp", "details": "the details" },
            "fbtrace_id": "AXsgnV2Cm3ZMGF3dF_cfYIn"
        }})
        .to_string()
        .into_bytes()
    }

    fn outcome(status: u16, body: &[u8]) -> SendOutcome {
        classify(StatusCode::from_u16(status).unwrap(), body, None)
    }

    #[test]
    fn an_accepted_message_is_sent_with_metas_id() {
        let body = br#"{"messaging_product":"whatsapp",
            "contacts":[{"input":"+8801712345678","wa_id":"8801712345678"}],
            "messages":[{"id":"wamid.HBgLMTY1MDM4Nzk0MzkVAgARGBI","message_status":"accepted"}]}"#;
        assert_eq!(
            outcome(200, body),
            SendOutcome::Sent {
                provider_message_id: Some("wamid.HBgLMTY1MDM4Nzk0MzkVAgARGBI".into())
            }
        );
        // Held back by Meta's template pacing: accepted all the same, the webhook tells the rest.
        let held =
            br#"{"messages":[{"id":"wamid.X","message_status":"held_for_quality_assessment"}]}"#;
        assert!(matches!(outcome(200, held), SendOutcome::Sent { .. }));
    }

    #[test]
    fn a_success_without_a_message_id_proves_nothing() {
        for body in [
            &b""[..],
            b"OK",
            b"{}",
            br#"{"messages":[]}"#,
            br#"{"messages":[{"id":""}]}"#,
        ] {
            assert!(
                matches!(outcome(200, body), SendOutcome::Ambiguous { .. }),
                "{}",
                String::from_utf8_lossy(body)
            );
        }
    }

    #[test]
    fn what_is_wrong_with_the_message_is_final() {
        // The recipient, the customer-service window, the template: no other number of the
        // tenant could send this message either.
        for code in [
            100, 130472, 131008, 131009, 131021, 131026, 131030, 131047, 131049, 131050, 131051,
            131052, 131053, 131056, 132000, 132001, 132005, 132007, 132012, 132015, 132016, 135000,
        ] {
            for status in [400, 404, 500] {
                assert!(
                    matches!(
                        outcome(status, &error(code, "no")),
                        SendOutcome::Rejected { .. }
                    ),
                    "{code} with HTTP {status}"
                );
            }
        }
    }

    #[test]
    fn what_is_wrong_with_the_sender_lets_another_session_try() {
        // Checked before anything is sent: the token, permissions, limits, the number itself.
        for code in [
            0, 3, 4, 10, 190, 200, 299, 368, 80007, 130429, 131005, 131031, 131042, 131045, 131048,
            131057, 131064, 133000, 133010, 133016,
        ] {
            for status in [400, 401, 403, 429, 500] {
                assert!(
                    matches!(
                        outcome(status, &error(code, "no")),
                        SendOutcome::NotSent { .. }
                    ),
                    "{code} with HTTP {status}"
                );
            }
        }
        // The pause Meta asks for is passed on.
        let paused = classify(
            StatusCode::TOO_MANY_REQUESTS,
            &error(130429, "slow down"),
            Some(Duration::from_secs(7)),
        );
        assert_eq!(
            paused,
            SendOutcome::NotSent {
                detail: "HTTP 429 130429: slow down (the details)".into(),
                retry_after: Some(Duration::from_secs(7)),
            }
        );
    }

    #[test]
    fn metas_own_failures_prove_nothing() {
        // An unknown error, a service that is temporarily unavailable: the message may have
        // been handed on before it failed. Never "not sent", whatever the HTTP status says.
        for code in [1, 2, 131000, 131016, 133004] {
            for status in [400, 500, 503] {
                assert!(
                    matches!(
                        outcome(status, &error(code, "oops")),
                        SendOutcome::Ambiguous { .. }
                    ),
                    "{code} with HTTP {status}"
                );
            }
        }
        // Not an answer of the API at all: a proxy's page, an empty body, an error without a
        // code.
        for (status, body) in [
            (502, &b"<html>Bad Gateway</html>"[..]),
            (504, b""),
            (500, br#"{"error":{"message":"no code"}}"#),
            (400, b"Bad Request"),
            (404, b"{}"),
        ] {
            assert!(
                matches!(outcome(status, body), SendOutcome::Ambiguous { .. }),
                "HTTP {status} {}",
                String::from_utf8_lossy(body)
            );
        }
        // A code this version does not know proves nothing either, whatever the HTTP status:
        // Meta says to go by the code, and this one says nothing yet.
        for status in [400, 403, 429, 500] {
            assert!(
                matches!(
                    outcome(status, &error(987_654, "new")),
                    SendOutcome::Ambiguous { .. }
                ),
                "an unknown code with HTTP {status}"
            );
        }
    }

    #[test]
    fn a_number_that_is_gone_at_meta_is_the_senders_problem_not_the_messages() {
        // Code 100 is "invalid parameter", which is about the message. With subcode 33 it is
        // the Graph API saying that the phone number id does not exist or is not the token's
        // to use: another number can send the message.
        let gone = br#"{"error":{"message":"Unsupported post request. Object with ID '106540352242922' does not exist, cannot be loaded due to missing permissions, or does not support this operation.","type":"GraphMethodException","code":100,"error_subcode":33,"fbtrace_id":"A"}}"#;
        assert!(matches!(outcome(400, gone), SendOutcome::NotSent { .. }));
        let parameter = br#"{"error":{"message":"(#100) Invalid parameter","type":"OAuthException","code":100,"error_subcode":2494010}}"#;
        assert!(matches!(
            outcome(400, parameter),
            SendOutcome::Rejected { .. }
        ));
        assert!(matches!(
            outcome(400, &error(100, "invalid")),
            SendOutcome::Rejected { .. }
        ));
    }

    #[test]
    fn an_uncertain_answer_never_asks_for_a_retry() {
        // There is no idempotency key: nothing here may suggest sending again.
        let uncertain = classify(
            StatusCode::SERVICE_UNAVAILABLE,
            &error(131016, "unavailable"),
            Some(Duration::from_secs(1)),
        );
        assert_eq!(
            uncertain,
            SendOutcome::Ambiguous {
                detail: "HTTP 503 131016: unavailable (the details)".into(),
                retry_after: None,
                blame_session: true,
            }
        );
    }

    #[test]
    fn the_send_body_is_what_the_cloud_api_takes() {
        let id = "0f4d2a0e-6d0b-4d1c-9b7e-3c1f5a2b9e10";
        assert_eq!(
            send_body("8801712345678", Content::Text("Hello"), id),
            json!({
                "messaging_product": "whatsapp", "recipient_type": "individual",
                // With the plus sign, or Meta may guess the country code.
                "to": "+8801712345678",
                "type": "text", "text": { "body": "Hello" },
                "biz_opaque_callback_data": id,
            })
        );
        let template = json!({
            "name": "order_update", "language": "en_US",
            "components": [{ "type": "body", "parameters": [{ "type": "text", "text": "A-17" }] }]
        });
        assert_eq!(
            send_body("8801712345678", Content::Template(&template), id),
            json!({
                "messaging_product": "whatsapp", "recipient_type": "individual",
                "to": "+8801712345678",
                "type": "template",
                "template": {
                    "name": "order_update", "language": { "code": "en_US" },
                    "components": [
                        { "type": "body", "parameters": [{ "type": "text", "text": "A-17" }] }
                    ]
                },
                "biz_opaque_callback_data": id,
            })
        );
    }

    fn number(value: Value) -> RemoteSession {
        session_of(&serde_json::from_value::<PhoneNumber>(value).unwrap())
    }

    #[test]
    fn a_phone_number_is_a_session_and_its_standing_decides_whether_it_is_ready() {
        let ready = number(json!({
            "id": "106540352242922", "display_phone_number": "+880 1700-000001",
            "verified_name": "Acme Ltd", "quality_rating": "GREEN", "status": "CONNECTED",
            "code_verification_status": "VERIFIED", "platform_type": "CLOUD_API",
            "throughput": { "level": "STANDARD" },
            "health_status": { "can_send_message": "AVAILABLE", "entities": [] }
        }));
        assert_eq!(
            ready,
            RemoteSession {
                id: "106540352242922".into(),
                name: Some("Acme Ltd".into()),
                status: "ready".into(),
                phone: Some("8801700000001".into()),
                engine_loaded: true,
                last_active: None,
                restriction: None,
                quality: Some("green".into()),
            }
        );
        let status_of = |fields: Value| {
            let mut all = json!({ "id": "1", "status": "CONNECTED", "platform_type": "CLOUD_API" });
            all.as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            number(all)
        };
        // Flagged is a warning about quality; the number still sends.
        assert_eq!(status_of(json!({ "status": "FLAGGED" })).status, "ready");
        for (meta, ours) in [
            ("PENDING", "pending"),
            ("BANNED", "banned"),
            ("RESTRICTED", "restricted"),
            ("DISCONNECTED", "disconnected"),
            ("RATE_LIMITED", "rate_limited"),
            ("Something New", "somethingnew"),
        ] {
            assert_eq!(status_of(json!({ "status": meta })).status, ours);
        }
        assert_eq!(status_of(json!({ "status": null })).status, "unknown");
        // Not registered for the Cloud API, or still on the old on-premises one.
        for platform in ["NOT_APPLICABLE", "ON_PREMISE"] {
            assert_eq!(
                status_of(json!({ "platform_type": platform })).status,
                "not_on_cloud_api"
            );
        }
        // Meta's own verdict that it cannot send: blocked, whatever the status says. Limited
        // still sends.
        let blocked = status_of(json!({ "health_status": { "can_send_message": "BLOCKED" } }));
        assert_eq!(blocked.status, "ready");
        assert_eq!(blocked.restriction.unwrap().kind, "blocked");
        let limited = status_of(json!({ "health_status": { "can_send_message": "LIMITED" } }));
        assert_eq!(limited.restriction, None);
        // A rating Meta has not made yet is no rating.
        for (meta, ours) in [
            ("YELLOW", Some("yellow")),
            ("RED", Some("red")),
            ("UNKNOWN", None),
            ("NA", None),
        ] {
            assert_eq!(
                status_of(json!({ "quality_rating": meta }))
                    .quality
                    .as_deref(),
                ours
            );
        }
        // Only the id is needed.
        let bare = number(json!({ "id": "9" }));
        assert_eq!(
            (bare.status.as_str(), bare.phone, bare.name),
            ("unknown", None, None)
        );
    }

    #[test]
    fn an_error_is_told_without_what_does_not_help() {
        let status = StatusCode::BAD_REQUEST;
        assert_eq!(
            error_detail(
                status,
                &error(
                    131030,
                    "(#131030) Recipient phone number not in allowed list"
                )
            ),
            "HTTP 400 131030: (#131030) Recipient phone number not in allowed list (the details)"
        );
        // Details that only repeat the message are left out.
        let same = br#"{"error":{"message":"Same","code":1,"error_data":{"details":"Same"}}}"#;
        assert_eq!(error_detail(status, same), "HTTP 400 1: Same");
        assert_eq!(error_detail(status, b"plain text"), "HTTP 400: plain text");
        let long = error_detail(status, "é".repeat(400).as_bytes());
        assert!(long.len() <= DETAIL_MAX + 3 && long.ends_with('…'));
    }

    #[test]
    fn urls_carry_the_api_version_and_stay_on_the_configured_address() {
        let cfg = NodeConfig {
            name: "meta-1".into(),
            provider: crate::config::Provider::MetaCloud,
            base_url: "https://graph.facebook.com".into(),
            api_key: "token".into(),
            webhook_secret: "0123456789abcdef".into(),
            account_id: Some("1029384756".into()),
            verify_token: Some("0123456789abcdef".into()),
            api_version: None,
            timeout_secs: 5,
            max_sessions: None,
        };
        let client = MetaClient::new(&cfg, "v25.0").unwrap();
        assert_eq!(
            client.url(&["106540352242922", "messages"]).as_str(),
            "https://graph.facebook.com/v25.0/106540352242922/messages"
        );
        // An id is one path segment, whatever is in it.
        assert_eq!(
            client.url(&["../me", "messages"]).as_str(),
            "https://graph.facebook.com/v25.0/..%2Fme/messages"
        );
        let pinned = MetaClient::new(
            &NodeConfig {
                api_version: Some("v23.0".into()),
                ..cfg.clone()
            },
            "v25.0",
        )
        .unwrap();
        assert_eq!(
            pinned.url(&["1029384756", "phone_numbers"]).as_str(),
            "https://graph.facebook.com/v23.0/1029384756/phone_numbers"
        );
        assert!(
            MetaClient::new(
                &NodeConfig {
                    account_id: None,
                    ..cfg
                },
                "v25.0"
            )
            .is_err()
        );
    }
}
