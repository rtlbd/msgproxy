//! A gateway node's session API with a memory, for the tests of sessions tenants create.

use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use uuid::Uuid;
use wiremock::matchers::path_regex;
use wiremock::{Mock, MockServer, ResponseTemplate};

/// A node's session API with a memory, behaving as OpenWA's does.
#[derive(Clone, Default)]
pub struct FakeNode {
    pub inner: Arc<Mutex<FakeState>>,
}

#[derive(Default)]
pub struct FakeState {
    pub sessions: Vec<Value>,
    /// `METHOD path [body]` of every call but the polls, in order.
    pub calls: Vec<String>,
    /// Answer `POST /api/sessions` with this status.
    pub refuse_create: Option<u16>,
    /// Answer `DELETE` with this status.
    pub refuse_delete: Option<u16>,
    /// Create the session, then answer `POST /api/sessions` with this status: the node did the
    /// work and its answer was lost.
    pub lose_create_answer: Option<u16>,
    /// Create the session at once, and answer only after this long.
    pub create_delay: Option<std::time::Duration>,
    /// Answer `POST …/start` with this status.
    pub refuse_start: Option<u16>,
}

impl wiremock::Respond for FakeNode {
    fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
        let mut state = self.inner.lock().unwrap();
        let path = request.url.path().to_owned();
        let method = request.method.as_str().to_owned();
        let body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
        if !(method == "GET" && path == "/api/sessions") {
            state.calls.push(format!("{method} {path} {body}"));
        }
        if request
            .headers
            .get("x-api-key")
            .and_then(|v| v.to_str().ok())
            != Some(super::NODE_KEY)
        {
            return ResponseTemplate::new(401);
        }
        let parts: Vec<&str> = path
            .trim_start_matches("/api/sessions")
            .split('/')
            .filter(|p| !p.is_empty())
            .collect();
        let error = |status: u16, message: &str| {
            ResponseTemplate::new(status)
                .set_body_json(json!({ "statusCode": status, "message": message }))
        };
        match (method.as_str(), parts.as_slice()) {
            ("GET", []) => ResponseTemplate::new(200).set_body_json(state.sessions.clone()),
            ("POST", []) => {
                if let Some(status) = state.refuse_create {
                    return error(status, "the node says no at http://10.9.8.7:2785/internal");
                }
                let name = body["name"].as_str().unwrap_or_default().to_owned();
                let valid = (3..=50).contains(&name.len())
                    && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
                if !valid {
                    return error(400, "name must be 3-50 characters of [a-zA-Z0-9-]");
                }
                if state.sessions.iter().any(|s| s["name"] == name.as_str()) {
                    return error(409, "Session name already exists");
                }
                let session = json!({
                    "id": Uuid::new_v4().to_string(), "name": name, "status": "created",
                    "phone": null, "engineLoaded": false, "lastActive": null, "restriction": null
                });
                state.sessions.push(session.clone());
                if let Some(status) = state.lose_create_answer {
                    return error(status, "the node fell over after creating it");
                }
                let created = ResponseTemplate::new(201).set_body_json(session);
                match state.create_delay {
                    Some(delay) => created.set_delay(delay),
                    None => created,
                }
            }
            (_, [id, rest @ ..]) => {
                let Some(index) = state.sessions.iter().position(|s| s["id"] == *id) else {
                    return error(404, "Session not found");
                };
                match (method.as_str(), rest) {
                    ("GET", []) => {
                        ResponseTemplate::new(200).set_body_json(state.sessions[index].clone())
                    }
                    ("DELETE", []) => {
                        if let Some(status) = state.refuse_delete {
                            return error(status, "teardown in flight");
                        }
                        state.sessions.remove(index);
                        ResponseTemplate::new(204)
                    }
                    ("POST", ["start"]) => {
                        if let Some(status) = state.refuse_start {
                            return error(status, "no engine to spare");
                        }
                        if state.sessions[index]["engineLoaded"] == true {
                            return error(400, "Session already started or already starting");
                        }
                        state.sessions[index]["status"] = json!("qr_ready");
                        state.sessions[index]["engineLoaded"] = json!(true);
                        ResponseTemplate::new(200).set_body_json(state.sessions[index].clone())
                    }
                    ("GET", ["qr"]) => {
                        if state.sessions[index]["status"] != "qr_ready" {
                            return error(
                                400,
                                "QR code not ready or session already authenticated.",
                            );
                        }
                        ResponseTemplate::new(200).set_body_json(
                            json!({ "qrCode": "data:image/png;base64,QUJD", "status": "qr_ready" }),
                        )
                    }
                    ("POST", ["pairing-code"]) => {
                        let phone = body["phoneNumber"].as_str().unwrap_or_default();
                        if !(6..=15).contains(&phone.len())
                            || !phone.bytes().all(|b| b.is_ascii_digit())
                        {
                            return error(400, "phoneNumber must match /^[0-9]{6,15}$/");
                        }
                        if state.sessions[index]["status"] != "qr_ready" {
                            return error(400, "Session not started or already authenticated");
                        }
                        if phone == "8801999999999" {
                            return error(409, "This number belongs to another session");
                        }
                        ResponseTemplate::new(201).set_body_json(
                            json!({ "pairingCode": "ABCD1234", "status": "qr_ready" }),
                        )
                    }
                    _ => error(405, "no such route"),
                }
            }
            _ => error(405, "no such route"),
        }
    }
}

impl FakeNode {
    pub async fn mount(&self, server: &MockServer) {
        server.reset().await;
        Mock::given(path_regex(
            r"^/api/sessions(/[^/]+(/(start|qr|pairing-code))?)?$",
        ))
        .respond_with(self.clone())
        .mount(server)
        .await;
    }

    pub fn sessions(&self) -> Vec<Value> {
        self.inner.lock().unwrap().sessions.clone()
    }

    pub fn calls(&self) -> Vec<String> {
        std::mem::take(&mut self.inner.lock().unwrap().calls)
    }

    /// Puts sessions on the node that somebody else created.
    pub fn preload(&self, n: usize) {
        let mut state = self.inner.lock().unwrap();
        for i in 0..n {
            state.sessions.push(json!({
                "id": Uuid::new_v4().to_string(), "name": format!("existing-{i}"),
                "status": "ready", "phone": "8801700000000", "engineLoaded": true
            }));
        }
    }

    /// Puts a session of this name on the node, as a creation msgproxy never heard back from.
    pub fn preload_named(&self, name: &str) -> String {
        let id = Uuid::new_v4().to_string();
        self.inner.lock().unwrap().sessions.push(json!({
            "id": id, "name": name, "status": "created", "phone": null, "engineLoaded": false
        }));
        id
    }

    /// The phone was linked: the session is ready.
    pub fn link(&self, id: &str, phone: &str) {
        let mut state = self.inner.lock().unwrap();
        let session = state.sessions.iter_mut().find(|s| s["id"] == id).unwrap();
        session["status"] = json!("ready");
        session["phone"] = json!(phone);
    }
}
