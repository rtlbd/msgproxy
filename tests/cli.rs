//! The admin CLI, run as the real binary against a test database. Needs `DATABASE_URL`.

use std::path::PathBuf;
use std::process::Command;

use sqlx::PgPool;

struct Cli {
    config: PathBuf,
    database_url: String,
    /// `MSGPROXY_SECRET_KEY` for the commands, when set.
    secret_key: Option<String>,
}

struct Output {
    ok: bool,
    stdout: String,
    stderr: String,
}

impl Cli {
    /// A configuration file pointing at the test's own database.
    fn new(db: &PgPool) -> Self {
        let server = std::env::var("DATABASE_URL").expect("DATABASE_URL");
        let name = db
            .connect_options()
            .get_database()
            .expect("the test database has a name")
            .to_owned();
        // Replace the database at the end of the server URL (keeping any query string).
        let (base, query) = match server.split_once('?') {
            Some((base, query)) => (base, format!("?{query}")),
            None => (server.as_str(), String::new()),
        };
        let root = base.rsplit_once('/').expect("a postgres URL").0;
        let dir = std::env::temp_dir().join(format!("msgproxy-cli-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("config.toml");
        std::fs::write(
            &config,
            r#"
            database_url = "postgres://placeholder/overridden-by-the-environment"
            [[nodes]]
            name = "node-1"
            base_url = "http://127.0.0.1:9"
            api_key = "k"
            webhook_secret = "0123456789abcdef"
            "#,
        )
        .unwrap();
        Self {
            config,
            database_url: format!("{root}/{name}{query}"),
            secret_key: None,
        }
    }

    fn run(&self, args: &[&str]) -> Output {
        let out = Command::new(env!("CARGO_BIN_EXE_msgproxy"))
            .arg("--config")
            .arg(&self.config)
            .args(args)
            .env("MSGPROXY_DATABASE_URL", &self.database_url)
            .env("MSGPROXY_OPERATOR", "alice")
            .env("MSGPROXY_LOG", "warn")
            .env_remove("MSGPROXY_LOG_FORMAT")
            .env_remove("MSGPROXY_SECRET_KEY")
            .env_remove("MSGPROXY_NODE_API_KEY")
            .env_remove("MSGPROXY_NODE_WEBHOOK_SECRET")
            .envs(
                self.secret_key
                    .as_ref()
                    .map(|key| ("MSGPROXY_SECRET_KEY", key.as_str())),
            )
            .output()
            .expect("the msgproxy binary runs");
        Output {
            ok: out.status.success(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }
    }

    /// Runs a command that must succeed; returns its standard output.
    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(out.ok, "{args:?} failed: {}", out.stderr);
        out.stdout
    }

    /// Runs a command that must fail; returns its standard error.
    fn fails(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(!out.ok, "{args:?} should have failed: {}", out.stdout);
        out.stderr
    }
}

impl Drop for Cli {
    fn drop(&mut self) {
        if let Some(dir) = self.config.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

async fn actions(db: &PgPool) -> Vec<(String, String, Option<String>)> {
    sqlx::query_as("SELECT action, actor_type, actor_name FROM audit_log ORDER BY id")
        .fetch_all(db)
        .await
        .unwrap()
}

#[sqlx::test]
async fn the_cli_manages_plans_tenants_keys_and_webhooks_and_audits_itself(db: PgPool) {
    let cli = Cli::new(&db);
    assert!(cli.ok(&["migrate"]).contains("migrations applied"));

    // Tenants and plans.
    let created = cli.ok(&["tenant", "create", "acme"]);
    assert!(created.trim().ends_with("\tacme"), "{created}");
    assert!(
        cli.fails(&["tenant", "create", "Not A Slug"])
            .contains("must match")
    );
    assert!(cli.ok(&["tenant", "list"]).contains("acme\tdefault"));

    let plan = cli.ok(&[
        "plan",
        "set",
        "pro",
        "--requests-per-minute",
        "600",
        "--messages-per-month",
        "100000",
    ]);
    assert!(plan.contains("requests/min 600 (burst 60)"), "{plan}");
    assert!(plan.contains("messages/month 100000"), "{plan}");
    assert!(plan.contains("messages/day none"), "{plan}");
    // Changing one limit keeps the others.
    let plan = cli.ok(&[
        "plan",
        "set",
        "pro",
        "--messages-per-day",
        "5000",
        "--burst",
        "40",
    ]);
    assert!(plan.contains("requests/min 600 (burst 40)"), "{plan}");
    assert!(plan.contains("messages/day 5000"), "{plan}");
    assert!(plan.contains("messages/month 100000"), "{plan}");
    let plan = cli.ok(&["plan", "set", "pro", "--messages-per-day", "none"]);
    assert!(plan.contains("messages/day none"), "{plan}");
    assert!(
        cli.fails(&["plan", "set", "odd", "--burst", "5"])
            .contains("--burst needs")
    );
    assert!(
        cli.fails(&["plan", "set", "odd", "--max-queued=-3"])
            .contains("not negative")
    );

    assert!(
        cli.ok(&["tenant", "set-plan", "acme", "pro"])
            .contains("acme is on plan pro")
    );
    assert!(
        cli.fails(&["tenant", "set-plan", "acme", "gold"])
            .contains("no plan named")
    );
    assert!(
        cli.fails(&["tenant", "set-plan", "nobody", "pro"])
            .contains("no tenant named")
    );
    let plans = cli.ok(&["plan", "list"]);
    assert!(
        plans.contains("default\t3000\t300\tnone\tnone\t10000\t0\t0"),
        "{plans}"
    );
    assert!(
        plans.contains("pro\t600\t40\tnone\t100000\tnone\t0\t1"),
        "{plans}"
    );
    assert!(
        cli.fails(&["plan", "delete", "pro"])
            .contains("move them first")
    );
    assert!(
        cli.fails(&["plan", "delete", "default"])
            .contains("cannot be deleted")
    );
    assert!(
        cli.fails(&["plan", "delete", "gold"])
            .contains("no plan named")
    );
    let usage = cli.ok(&["tenant", "usage", "acme"]);
    assert!(usage.contains("plan\tpro"), "{usage}");
    assert!(
        usage.contains("messages this month (UTC)\t0 of 100000"),
        "{usage}"
    );

    // Keys: shown once, revoked by prefix.
    let key = cli.ok(&["key", "create", "--tenant", "acme", "--name", "billing"]);
    let key = key.trim();
    assert!(key.starts_with("mpk_") && key.len() == 68, "{key}");
    assert!(
        cli.ok(&["key", "revoke", &key[..12]])
            .contains("revoked 1 key(s)")
    );
    assert!(
        cli.fails(&["key", "revoke", &key[..12]])
            .contains("no active key")
    );

    // Sessions.
    let assigned = cli.ok(&[
        "session",
        "assign",
        "--node",
        "node-1",
        "--session",
        "wa-1",
        "--tenant",
        "acme",
    ]);
    assert!(
        assigned.contains("assigned to acme (pool default)"),
        "{assigned}"
    );
    assert!(
        cli.fails(&[
            "session",
            "assign",
            "--node",
            "nope",
            "--session",
            "x",
            "--tenant",
            "acme"
        ])
        .contains("not in the configuration")
    );
    let sessions = cli.ok(&["session", "list"]);
    assert!(sessions.contains("node-1\twa-1"), "{sessions}");
    assert!(
        cli.ok(&[
            "session",
            "unassign",
            "--node",
            "node-1",
            "--session",
            "wa-1"
        ])
        .contains("unassigned")
    );
    assert!(
        cli.fails(&[
            "session",
            "unassign",
            "--node",
            "node-1",
            "--session",
            "nope"
        ])
        .contains("no session")
    );

    // Nodes.
    let nodes = cli.ok(&["node", "list"]);
    assert!(
        nodes.contains("node-1\tconfig\tyes\t1/-\tclosed\t0"),
        "{nodes}"
    );
    assert!(
        cli.fails(&["node", "reset", "node-1"])
            .contains("nothing to reset")
    );
    sqlx::query(
        "INSERT INTO nodes (name, consecutive_failures, circuit_opened_at, circuit_open_until, \
                            circuit_trips, last_error) \
         VALUES ('node-1', 7, now(), now() + interval '10 minutes', 3, 'connection refused')",
    )
    .execute(&db)
    .await
    .unwrap();
    let nodes = cli.ok(&["node", "list"]);
    assert!(
        nodes.contains("node-1\tconfig\tyes\t1/-\topen\t7"),
        "{nodes}"
    );
    assert!(nodes.contains("connection refused"), "{nodes}");
    assert!(
        cli.ok(&["node", "reset", "node-1"])
            .contains("circuit of node-1 closed")
    );
    assert!(cli.ok(&["node", "list"]).contains("\tclosed\t0\t"));
    assert!(
        cli.fails(&["node", "reset", "other"])
            .contains("not in the configuration")
    );

    // Webhooks.
    let url = "https://hooks.example.com/msgproxy";
    let secret = cli.ok(&["webhook", "set", "--tenant", "acme", "--url", url]);
    assert!(secret.trim().starts_with("whsec_"), "{secret}");
    let updated = cli.ok(&[
        "webhook",
        "set",
        "--tenant",
        "acme",
        "--url",
        url,
        "--events",
        "message.failed,message.unknown",
    ]);
    assert!(updated.contains("the secret is unchanged"), "{updated}");
    let shown = cli.ok(&["webhook", "show", "--tenant", "acme"]);
    assert!(shown.contains(&format!("url\t{url}")), "{shown}");
    assert!(
        shown.contains("events\tmessage.failed,message.unknown"),
        "{shown}"
    );
    assert!(!shown.contains("whsec_"), "the secret is never shown again");
    for bad in [
        "http://hooks.example.com/x",
        "https://127.0.0.1/x",
        "https://localhost/x",
    ] {
        cli.fails(&["webhook", "set", "--tenant", "acme", "--url", bad]);
    }
    assert!(
        cli.fails(&[
            "webhook", "set", "--tenant", "acme", "--url", url, "--events", "nope"
        ])
        .contains("unknown event type")
    );
    let rotated = cli.ok(&["webhook", "rotate-secret", "--tenant", "acme"]);
    assert!(rotated.trim().starts_with("whsec_") && rotated.trim() != secret.trim());
    assert!(
        cli.ok(&["webhook", "replay", "--tenant", "acme"])
            .contains("0 event(s) scheduled")
    );
    assert!(
        cli.fails(&[
            "webhook",
            "replay",
            "--tenant",
            "acme",
            "--status",
            "delivering"
        ])
        .contains("statuses")
    );
    assert!(
        cli.fails(&[
            "webhook",
            "replay",
            "--tenant",
            "acme",
            "--since",
            "yesterday"
        ])
        .contains("RFC 3339")
    );
    assert!(
        cli.ok(&["webhook", "remove", "--tenant", "acme"])
            .contains("removed")
    );
    assert!(
        cli.fails(&["webhook", "show", "--tenant", "acme"])
            .contains("no webhook endpoint")
    );
    assert!(
        cli.fails(&["webhook", "replay", "--tenant", "acme"])
            .contains("no webhook endpoint")
    );

    // Everything that changed something is in the audit log, by the operator, in order;
    // nothing that failed or only read is.
    let log = actions(&db).await;
    assert!(
        log.iter()
            .all(|(_, kind, name)| kind == "operator" && name.as_deref() == Some("alice")),
        "{log:?}"
    );
    let done: Vec<&str> = log.iter().map(|(action, _, _)| action.as_str()).collect();
    assert_eq!(
        done,
        [
            "tenant.create",
            "plan.set",
            "plan.set",
            "plan.set",
            "tenant.set_plan",
            "key.create",
            "key.revoke",
            "session.assign",
            "session.unassign",
            "node.circuit_reset",
            "webhook.set",
            "webhook.set",
            "webhook.rotate_secret",
            "events.replay",
            "webhook.delete",
        ]
    );
    let listed = cli.ok(&["audit", "list"]);
    assert!(
        listed.contains("operator:alice\twebhook.delete"),
        "{listed}"
    );
    assert!(
        !listed.contains("whsec_") && !listed.contains(key),
        "no secrets in the audit log"
    );
    let filtered = cli.ok(&[
        "audit",
        "list",
        "--tenant",
        "acme",
        "--action",
        "key.revoke",
    ]);
    assert_eq!(
        filtered.lines().count(),
        2,
        "a header and one record: {filtered}"
    );
    assert!(filtered.contains("api_key:"), "{filtered}");
    let limited = cli.ok(&["audit", "list", "--limit", "3"]);
    assert_eq!(limited.lines().count(), 4);
    cli.fails(&["audit", "list", "--limit", "0"]);

    // A plan nobody is on can go.
    cli.ok(&["tenant", "set-plan", "acme", "default"]);
    assert!(
        cli.ok(&["plan", "delete", "pro"])
            .contains("deleted plan pro")
    );
}

#[sqlx::test]
async fn the_cli_refuses_a_configuration_with_unknown_or_invalid_settings(db: PgPool) {
    let cli = Cli::new(&db);
    let original = std::fs::read_to_string(&cli.config).unwrap();
    for (extra, complaint) in [
        (
            "[circuit_breaker]\nfailure_threshold = 0",
            "failure_threshold",
        ),
        (
            "[recovery]\nrestart_sessions = \"sometimes\"",
            "restart_sessions",
        ),
        ("[webhooks]\ntimeout_secs = 0", "timeout_secs"),
        ("[shutdown]\ngrace_secs = 0", "grace_secs"),
        (
            "[limits]\ndedupe_window_secs = 999999",
            "dedupe_window_secs",
        ),
        ("[audit]\nretention = 1", "retention"),
    ] {
        // Tables go after the node block; unknown keys and bad values both stop the start.
        std::fs::write(&cli.config, format!("{original}\n{extra}\n")).unwrap();
        let err = cli.fails(&["tenant", "list"]);
        assert!(err.contains(complaint), "{extra}: {err}");
    }
}

#[sqlx::test]
async fn the_cli_adds_changes_and_removes_nodes_while_msgproxy_runs(db: PgPool) {
    let mut cli = Cli::new(&db);
    cli.ok(&["migrate"]);
    const API_KEY: &str = "owa_a_very_distinct_node_key";
    let add = |url: &str| {
        vec![
            "node".to_owned(),
            "add".to_owned(),
            "node-2".to_owned(),
            "--base-url".to_owned(),
            url.to_owned(),
            "--api-key".to_owned(),
            API_KEY.to_owned(),
        ]
    };
    let run = |cli: &Cli, mut args: Vec<String>, extra: &[&str], ok: bool| {
        args.extend(extra.iter().map(|a| (*a).to_owned()));
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        if ok { cli.ok(&args) } else { cli.fails(&args) }
    };

    // Without the key that seals a node's secrets, nothing is stored.
    let refused = run(&cli, add("http://127.0.0.1:9"), &["--no-check"], false);
    assert!(
        refused.contains("MSGPROXY_SECRET_KEY is not set"),
        "{refused}"
    );
    cli.secret_key = Some("not a key".to_owned());
    assert!(
        cli.fails(&["node", "list"])
            .contains("64 hexadecimal characters")
    );
    cli.secret_key = Some("ab".repeat(32));

    // A node is called before it is added: a wrong address is noticed at once.
    let unreachable = run(&cli, add("http://127.0.0.1:9"), &[], false);
    assert!(unreachable.contains("did not answer"), "{unreachable}");
    let node = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::path("/api/sessions"))
        .and(wiremock::matchers::header("x-api-key", API_KEY))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&node)
        .await;
    let added = run(&cli, add(&node.uri()), &[], true);
    assert!(added.contains("node node-2 added"), "{added}");

    // What is stored opens only with the key: the API key is not in the database in the clear.
    let (managed, sealed, base_url): (bool, Vec<u8>, String) =
        sqlx::query_as("SELECT managed, api_key_sealed, base_url FROM nodes WHERE name = 'node-2'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(managed);
    assert_eq!(base_url, node.uri());
    assert!(
        !sealed
            .windows(API_KEY.len())
            .any(|w| w == API_KEY.as_bytes())
    );
    let everything: Vec<String> = sqlx::query_scalar("SELECT n::text FROM nodes n")
        .fetch_all(&db)
        .await
        .unwrap();
    assert!(
        everything.iter().all(|row| !row.contains(API_KEY)),
        "{everything:?}"
    );

    let listed = cli.ok(&["node", "list"]);
    assert!(listed.contains("node-1\tconfig\tyes\t0/-"), "{listed}");
    assert!(listed.contains("node-2\tdatabase\tyes\t0/-"), "{listed}");

    // Changing it needs saying so; names, sizes and timeouts are checked as in the file.
    assert!(run(&cli, add(&node.uri()), &[], false).contains("--replace"));
    let updated = run(
        &cli,
        add(&node.uri()),
        &[
            "--replace",
            "--max-sessions",
            "5",
            "--webhook-secret",
            "0123456789abcdef",
        ],
        true,
    );
    assert!(updated.contains("node node-2 updated"), "{updated}");
    assert!(
        cli.ok(&["node", "list"])
            .contains("node-2\tdatabase\tyes\t0/5")
    );
    for (bad, complaint) in [
        (vec!["--replace", "--max-sessions", "0"], "max_sessions"),
        (vec!["--replace", "--timeout-secs", "58"], "timeout_secs"),
        (
            vec!["--replace", "--webhook-secret", "short"],
            "webhook_secret",
        ),
    ] {
        let err = run(&cli, add(&node.uri()), &bad, false);
        assert!(err.contains(complaint), "{bad:?}: {err}");
    }
    let api_suffix = run(
        &cli,
        add("http://127.0.0.1:9/api"),
        &["--replace", "--no-check"],
        false,
    );
    assert!(api_suffix.contains("/api"), "{api_suffix}");
    // A node of the configuration file is changed in the file.
    let fixed = cli.fails(&[
        "node",
        "add",
        "node-1",
        "--base-url",
        "http://127.0.0.1:9",
        "--api-key",
        "k",
        "--no-check",
    ]);
    assert!(fixed.contains("configuration file"), "{fixed}");
    assert!(
        cli.fails(&["node", "remove", "node-1"])
            .contains("configuration file")
    );

    // Draining and back: for either kind of node.
    for name in ["node-1", "node-2"] {
        assert!(cli.ok(&["node", "disable", name]).contains("disabled"));
        assert!(cli.ok(&["node", "list"]).contains(&format!("{name}\t")));
    }
    let listed = cli.ok(&["node", "list"]);
    assert!(listed.contains("node-1\tconfig\tdisabled"), "{listed}");
    assert!(listed.contains("node-2\tdatabase\tdisabled"), "{listed}");
    assert!(cli.ok(&["node", "enable", "node-2"]).contains("enabled"));
    assert!(cli.ok(&["node", "list"]).contains("node-2\tdatabase\tyes"));
    assert!(
        cli.fails(&["node", "disable", "nowhere"])
            .contains("was not added")
    );

    // A node with assigned sessions is not removed by accident.
    cli.ok(&["tenant", "create", "acme"]);
    cli.ok(&[
        "session",
        "assign",
        "--node",
        "node-2",
        "--session",
        "wa-9",
        "--tenant",
        "acme",
    ]);
    assert!(
        cli.ok(&["node", "list"])
            .contains("node-2\tdatabase\tyes\t1/5")
    );
    assert!(cli.fails(&["node", "remove", "node-2"]).contains("--force"));
    cli.ok(&[
        "session",
        "unassign",
        "--node",
        "node-2",
        "--session",
        "wa-9",
    ]);
    assert!(cli.ok(&["node", "remove", "node-2"]).contains("removed"));
    assert!(cli.fails(&["node", "remove", "node-2"]).contains("no node"));
    assert!(!cli.ok(&["node", "list"]).contains("node-2"));

    // Each change is on record, without the key or the secret.
    let log: Vec<(String, String)> = sqlx::query_as(
        "SELECT action, detail::text FROM audit_log WHERE action LIKE 'node.%' ORDER BY id",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    let actions: Vec<&str> = log.iter().map(|(action, _)| action.as_str()).collect();
    assert_eq!(
        actions,
        [
            "node.add",
            "node.update",
            "node.disable",
            "node.disable",
            "node.enable",
            "node.remove",
        ]
    );
    assert!(
        log[0].1.contains(&node.uri()),
        "where the node is: {}",
        log[0].1
    );
    assert!(
        log.iter()
            .all(|(_, detail)| !detail.contains(API_KEY) && !detail.contains("0123456789abcdef")),
        "{log:?}"
    );

    // A plan says how many sessions its tenants may have: none unless it says so.
    let plan = cli.ok(&["plan", "set", "team", "--max-sessions", "3"]);
    assert!(plan.contains("max sessions 3"), "{plan}");
    assert!(cli.ok(&["plan", "set", "solo"]).contains("max sessions 0"));
    assert!(
        cli.ok(&["plan", "set", "team", "--max-sessions", "none"])
            .contains("max sessions none")
    );
    assert!(
        cli.ok(&["tenant", "usage", "acme"])
            .contains("sessions\t0 of 0")
    );
}

#[sqlx::test]
async fn the_cli_keeps_a_nodes_webhook_secret_and_guards_its_definition(db: PgPool) {
    use msgproxy::nodes::seal_context;
    use msgproxy::secrets::SecretKey;

    let mut cli = Cli::new(&db);
    cli.ok(&["migrate"]);
    let key_hex = "ab".repeat(32);
    cli.secret_key = Some(key_hex.clone());
    let key = SecretKey::from_hex(&key_hex).unwrap();
    // What the node's row holds, opened: (address, API key, webhook secret).
    let stored = || async {
        let (url, api_key, secret): (String, Vec<u8>, Vec<u8>) = sqlx::query_as(
            "SELECT base_url, api_key_sealed, webhook_secret_sealed FROM nodes \
              WHERE name = 'node-2'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        let open = |field: &str, sealed: &[u8]| {
            key.open(&seal_context("node-2", field, &url), sealed)
                .unwrap_or_else(|_| panic!("{field} does not open for {url}"))
        };
        (
            url.clone(),
            open("api_key", &api_key),
            open("webhook_secret", &secret),
        )
    };
    let add = |url: &'static str, api_key: &'static str| {
        vec![
            "node",
            "add",
            "node-2",
            "--base-url",
            url,
            "--api-key",
            api_key,
            "--no-check",
        ]
    };
    let with = |mut args: Vec<&'static str>, extra: &[&'static str]| {
        args.extend_from_slice(extra);
        args
    };

    cli.ok(&add("http://127.0.0.1:9", "key-one"));
    let (_, _, generated) = stored().await;
    assert!(generated.len() >= 32, "a generated secret");

    // Changing the node's address, key and size leaves its webhook secret alone: the node's
    // sessions sign with it, and a new one would make msgproxy refuse their webhooks.
    let changed = cli.run(&with(
        add("http://127.0.0.1:10/", "key-two"),
        &["--replace", "--max-sessions", "9"],
    ));
    assert!(changed.ok, "{}", changed.stderr);
    assert!(
        changed.stderr.contains("webhook secret is unchanged"),
        "{}",
        changed.stderr
    );
    assert_eq!(
        stored().await,
        (
            "http://127.0.0.1:10".to_owned(),
            "key-two".to_owned(),
            generated.clone()
        ),
        "kept, and sealed for the new address"
    );
    // A new secret is set by naming one.
    cli.ok(&with(
        add("http://127.0.0.1:10", "key-two"),
        &["--replace", "--webhook-secret", "a-new-secret-0123456789"],
    ));
    assert_eq!(stored().await.2, "a-new-secret-0123456789");

    // With another key the old secret cannot be read, so it cannot be kept: that is said,
    // not papered over with a new secret.
    cli.secret_key = Some("cd".repeat(32));
    let unreadable = cli.fails(&with(add("http://127.0.0.1:10", "key-two"), &["--replace"]));
    assert!(unreadable.contains("cannot be kept"), "{unreadable}");
    cli.secret_key = Some(key_hex.clone());
    assert_eq!(stored().await.2, "a-new-secret-0123456789", "untouched");

    // A shell without the key cannot use the node, but it can still drain it, bring it back,
    // reset it and assign its sessions.
    cli.secret_key = None;
    let enabled = || async {
        sqlx::query_scalar::<_, bool>("SELECT enabled FROM nodes WHERE name = 'node-2'")
            .fetch_one(&db)
            .await
            .unwrap()
    };
    assert!(cli.ok(&["node", "disable", "node-2"]).contains("disabled"));
    assert!(!enabled().await);
    assert!(cli.ok(&["node", "enable", "node-2"]).contains("enabled"));
    assert!(enabled().await);
    assert!(cli.ok(&["node", "reset", "node-2"]).contains("closed"));
    cli.ok(&["tenant", "create", "acme"]);
    cli.ok(&[
        "session",
        "assign",
        "--node",
        "node-2",
        "--session",
        "wa-1",
        "--tenant",
        "acme",
    ]);
    for command in ["disable", "enable", "reset"] {
        assert!(
            cli.fails(&["node", command, "nowhere"])
                .contains("was not added"),
            "{command}"
        );
    }
    assert!(
        cli.fails(&[
            "session",
            "assign",
            "--node",
            "nowhere",
            "--session",
            "wa-1",
            "--tenant",
            "acme",
        ])
        .contains("was not added")
    );

    // An address is checked before it is stored, also when the node is not called first.
    cli.secret_key = Some(key_hex);
    for (url, complaint) in [
        ("http://user:secret@127.0.0.1:9", "credentials"),
        ("http://127.0.0.1:9/?debug=1", "query"),
        ("ftp://127.0.0.1", "http(s)"),
        ("http://", "--base-url"),
        ("not a url", "--base-url"),
    ] {
        let err = cli.fails(&[
            "node",
            "add",
            "node-3",
            "--base-url",
            url,
            "--api-key",
            "k",
            "--no-check",
        ]);
        assert!(err.contains(complaint), "{url}: {err}");
        assert!(!err.contains("secret@"), "{err}");
    }
    let stored_nodes: i64 = sqlx::query_scalar("SELECT count(*) FROM nodes WHERE name = 'node-3'")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(stored_nodes, 0);

    // A name the database already knows from a configuration file (another instance's: this
    // one's file does not have it) is not taken over without saying so, and its record stays.
    sqlx::query("INSERT INTO nodes (name, enabled, updated_at) VALUES ('node-9', false, now())")
        .execute(&db)
        .await
        .unwrap();
    let node_9 = [
        "node",
        "add",
        "node-9",
        "--base-url",
        "http://127.0.0.1:9",
        "--api-key",
        "k",
        "--no-check",
    ];
    let taken = cli.fails(&node_9);
    assert!(taken.contains("configuration file"), "{taken}");
    cli.ok(&with(node_9.to_vec(), &["--replace"]));
    let (managed, enabled): (bool, bool) =
        sqlx::query_as("SELECT managed, enabled FROM nodes WHERE name = 'node-9'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(managed && !enabled, "defined now, and still drained");
}

/// A node's definition as it is stored.
#[derive(sqlx::FromRow)]
struct StoredNode {
    provider: String,
    base_url: String,
    account_id: Option<String>,
    api_version: Option<String>,
    api_key_sealed: Vec<u8>,
    webhook_secret_sealed: Vec<u8>,
    verify_token_sealed: Option<Vec<u8>>,
}

#[sqlx::test]
async fn the_cli_adds_a_business_account_of_the_cloud_api(db: PgPool) {
    use msgproxy::nodes::seal_context;
    use msgproxy::secrets::SecretKey;

    const TOKEN: &str = "EAAG-a-very-distinct-access-token";
    const APP_SECRET: &str = "0123456789abcdef0123456789abcdef";
    let mut cli = Cli::new(&db);
    cli.ok(&["migrate"]);
    let key_hex = "ab".repeat(32);
    cli.secret_key = Some(key_hex.clone());
    let key = SecretKey::from_hex(&key_hex).unwrap();

    // A stand-in for the Graph API: the account lists one phone number to the right token.
    let graph = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::path(
        "/v25.0/102290129340398/phone_numbers",
    ))
    .and(wiremock::matchers::header(
        "authorization",
        format!("Bearer {TOKEN}").as_str(),
    ))
    .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
        serde_json::json!({ "data": [{
            "id": "106540352242922", "display_phone_number": "+880 1700-000001",
            "status": "CONNECTED", "platform_type": "CLOUD_API"
        }]}),
    ))
    .mount(&graph)
    .await;
    let uri = graph.uri();
    let add = |extra: &[&'static str]| {
        let mut args = vec![
            "node",
            "add",
            "meta-1",
            "--provider",
            "meta-cloud",
            "--api-key",
            TOKEN,
        ];
        args.extend_from_slice(extra);
        args.into_iter().map(str::to_owned).collect::<Vec<String>>()
    };
    let run = |cli: &Cli, mut args: Vec<String>, base_url: bool| {
        if base_url {
            args.extend(["--base-url".to_owned(), uri.clone()]);
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        cli.run(&args)
    };
    let account = ["--account-id", "102290129340398"];
    let secret = ["--webhook-secret", APP_SECRET];

    // What a business account cannot do without is asked for by name.
    let no_secret = run(&cli, add(&account), true);
    assert!(
        !no_secret.ok && no_secret.stderr.contains("App Secret"),
        "{}",
        no_secret.stderr
    );
    let no_account = run(&cli, add(&secret), true);
    assert!(
        !no_account.ok && no_account.stderr.contains("account_id"),
        "{}",
        no_account.stderr
    );
    let sized = run(
        &cli,
        add(&[account, secret, ["--max-sessions", "5"]].concat()),
        true,
    );
    assert!(
        !sized.ok && sized.stderr.contains("max_sessions"),
        "{}",
        sized.stderr
    );
    let unknown = cli.fails(&[
        "node",
        "add",
        "x",
        "--provider",
        "telegram",
        "--api-key",
        "k",
    ]);
    assert!(unknown.contains("meta-cloud"), "{unknown}");
    // The account is read before it is added: a token that does not work is noticed at once.
    let mut wrong = add(&[account, secret].concat());
    wrong[6] = "another-token".to_owned();
    let wrong = run(&cli, wrong, true);
    assert!(
        !wrong.ok && wrong.stderr.contains("could not be read"),
        "{}",
        wrong.stderr
    );
    assert!(!wrong.stderr.contains("another-token"), "{}", wrong.stderr);

    let added = run(&cli, add(&[account, secret].concat()), true);
    assert!(added.ok, "{}", added.stderr);
    assert!(
        added.stderr.contains("answers: 1 phone number(s)"),
        "{}",
        added.stderr
    );
    assert!(
        added.stderr.contains("/v1/hooks/meta/meta-1"),
        "{}",
        added.stderr
    );
    // The verify token is msgproxy's to make up, and is told once: Meta has to be given it.
    let token = added
        .stdout
        .lines()
        .find_map(|line| line.strip_prefix("verify token: "))
        .expect("the verify token is printed")
        .to_owned();
    assert!(token.len() >= 32);

    let stored = || async {
        let row: StoredNode = sqlx::query_as(
            "SELECT provider, base_url, account_id, api_version, api_key_sealed, \
                    webhook_secret_sealed, verify_token_sealed FROM nodes WHERE name = 'meta-1'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        let StoredNode {
            provider,
            base_url: url,
            account_id,
            api_version: version,
            api_key_sealed: api_key,
            webhook_secret_sealed: secret,
            verify_token_sealed: verify,
        } = row;
        let open = |field: &str, sealed: &[u8]| {
            key.open(&seal_context("meta-1", field, &url), sealed)
                .unwrap_or_else(|_| panic!("{field} does not open"))
        };
        (
            provider,
            url.clone(),
            account_id,
            version,
            open("api_key", &api_key),
            open("webhook_secret", &secret),
            open("verify_token", &verify.expect("a verify token")),
        )
    };
    assert_eq!(
        stored().await,
        (
            "meta-cloud".to_owned(),
            uri.clone(),
            Some("102290129340398".to_owned()),
            None,
            TOKEN.to_owned(),
            APP_SECRET.to_owned(),
            token.clone(),
        )
    );
    let everything: Vec<String> = sqlx::query_scalar("SELECT n::text FROM nodes n")
        .fetch_all(&db)
        .await
        .unwrap();
    assert!(
        everything
            .iter()
            .all(|row| !row.contains(TOKEN) && !row.contains(APP_SECRET) && !row.contains(&token)),
        "nothing secret is in the database in the clear"
    );
    let listed = cli.ok(&["node", "list"]);
    let line = listed.lines().find(|l| l.starts_with("meta-1\t")).unwrap();
    assert!(line.starts_with("meta-1\tdatabase\tyes\t0/-"), "{line}");
    assert!(line.ends_with("\tmeta-cloud"), "{line}");
    assert!(
        listed
            .lines()
            .any(|l| l.starts_with("node-1\t") && l.ends_with("\topenwa")),
        "{listed}"
    );

    // A new access token (they expire) leaves the App Secret and the verify token alone.
    wiremock::Mock::given(wiremock::matchers::path(
        "/v27.0/102290129340398/phone_numbers",
    ))
    .respond_with(
        wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({ "data": [] })),
    )
    .mount(&graph)
    .await;
    let mut renewed = add(&[
        account,
        ["--api-version", "v27.0"],
        ["--replace", "--no-check"],
    ]
    .concat());
    renewed[6] = "EAAG-the-next-token".to_owned();
    let renewed = run(&cli, renewed, true);
    assert!(renewed.ok, "{}", renewed.stderr);
    assert!(
        !renewed.stdout.contains("verify token"),
        "{}",
        renewed.stdout
    );
    let after = stored().await;
    assert_eq!(
        (
            after.3.as_deref(),
            after.4.as_str(),
            after.5.as_str(),
            after.6.as_str()
        ),
        (
            Some("v27.0"),
            "EAAG-the-next-token",
            APP_SECRET,
            token.as_str()
        )
    );
    // A node does not change what it is: its sessions are numbers of that account.
    let became = cli.fails(&[
        "node",
        "add",
        "meta-1",
        "--base-url",
        "http://127.0.0.1:9",
        "--api-key",
        "k",
        "--replace",
        "--no-check",
    ]);
    assert!(became.contains("cannot become"), "{became}");

    // Without an address, it is Meta's.
    let default_address = cli.run(&[
        "node",
        "add",
        "meta-2",
        "--provider",
        "meta-cloud",
        "--account-id",
        "55",
        "--api-key",
        "t",
        "--webhook-secret",
        APP_SECRET,
        "--verify-token",
        "a-chosen-verify-token",
        "--no-check",
    ]);
    assert!(default_address.ok, "{}", default_address.stderr);
    assert!(
        !default_address.stdout.contains("verify token"),
        "a given token is not echoed"
    );
    let url: String = sqlx::query_scalar("SELECT base_url FROM nodes WHERE name = 'meta-2'")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(url, "https://graph.facebook.com");
    // A gateway still needs its address.
    assert!(
        cli.fails(&["node", "add", "gw", "--api-key", "k", "--no-check"])
            .contains("--base-url")
    );

    // Its numbers are assigned like any session, and listed with their provider.
    cli.ok(&["tenant", "create", "acme"]);
    cli.ok(&[
        "session",
        "assign",
        "--node",
        "meta-1",
        "--session",
        "106540352242922",
        "--tenant",
        "acme",
    ]);
    let sessions = cli.ok(&["session", "list"]);
    let line = sessions
        .lines()
        .find(|l| l.contains("106540352242922"))
        .unwrap();
    assert!(line.contains("\tmeta-cloud\t"), "{line}");
    let audited: String = sqlx::query_scalar(
        "SELECT detail::text FROM audit_log WHERE action = 'node.add' ORDER BY id LIMIT 1",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(
        audited.contains("meta-cloud") && audited.contains("102290129340398"),
        "{audited}"
    );
    assert!(!audited.contains(TOKEN) && !audited.contains(APP_SECRET) && !audited.contains(&token));
}

#[sqlx::test]
async fn the_cli_makes_operators_disables_users_and_suspends_and_deletes_tenants(db: PgPool) {
    let cli = Cli::new(&db);
    cli.ok(&["migrate"]);
    sqlx::query(
        "INSERT INTO users (id, email, password_hash, name, created_at, password_changed_at) \
         VALUES (gen_random_uuid(), 'ops@example.com', 'x', 'Ops', now(), now())",
    )
    .execute(&db)
    .await
    .unwrap();

    // Operators are made here only; the Console wants two-factor login, and says so.
    let out = cli.run(&["user", "operator", "grant", "OPS@example.com"]);
    assert!(out.ok, "{}", out.stderr);
    assert!(
        out.stdout.contains("ops@example.com is an operator"),
        "{}",
        out.stdout
    );
    assert!(
        out.stderr.contains("two-factor login off"),
        "{}",
        out.stderr
    );
    assert!(
        cli.ok(&["user", "operator", "grant", "ops@example.com"])
            .contains("already is an operator")
    );
    assert!(
        cli.fails(&["user", "operator", "grant", "nobody@example.com"])
            .contains("no user with the address")
    );
    let operators = cli.ok(&["user", "list", "--operators"]);
    assert_eq!(operators.lines().count(), 2, "{operators}");
    assert!(
        operators.contains("ops@example.com\tOps\tfalse\toff"),
        "{operators}"
    );
    assert!(
        cli.ok(&["user", "operator", "revoke", "ops@example.com"])
            .contains("no longer an operator")
    );
    assert_eq!(cli.ok(&["user", "list", "--operators"]).lines().count(), 1);
    assert_eq!(cli.ok(&["user", "list"]).lines().count(), 2);

    assert!(
        cli.ok(&["user", "disable", "ops@example.com"])
            .contains("disabled")
    );
    assert!(
        cli.ok(&["user", "disable", "ops@example.com"])
            .contains("already disabled")
    );
    assert!(
        cli.ok(&["user", "enable", "ops@example.com"])
            .contains("enabled")
    );

    // Tenants are suspended, reinstated, and deleted once suspended and named again.
    cli.ok(&["tenant", "create", "acme"]);
    assert!(
        cli.ok(&["tenant", "suspend", "acme", "--reason", "unpaid"])
            .contains("acme suspended")
    );
    assert!(
        cli.ok(&["tenant", "list"])
            .contains("acme\tdefault\tsuspended")
    );
    assert!(
        cli.ok(&["tenant", "suspend", "acme"])
            .contains("already suspended")
    );
    assert!(
        cli.ok(&["tenant", "reinstate", "acme"])
            .contains("acme reinstated")
    );
    assert!(
        cli.fails(&["tenant", "delete", "acme", "--confirm", "acme"])
            .contains("suspend")
    );
    cli.ok(&["tenant", "suspend", "acme"]);
    // The tenant's own records go with it; these are read before.
    let before: Vec<String> = actions(&db).await.into_iter().map(|(a, _, _)| a).collect();
    for action in ["tenant.suspend", "tenant.reinstate"] {
        assert!(before.iter().any(|a| a == action), "{action}: {before:?}");
    }
    assert!(
        cli.fails(&["tenant", "delete", "acme", "--confirm", "acme-ltd"])
            .contains("acme")
    );
    assert!(
        cli.ok(&["tenant", "delete", "acme", "--confirm", "acme"])
            .contains("deleted tenant acme")
    );
    assert!(!cli.ok(&["tenant", "list"]).contains("acme"));

    let audited: Vec<String> = actions(&db)
        .await
        .into_iter()
        .filter(|(_, actor, name)| actor == "operator" && name.as_deref() == Some("alice"))
        .map(|(action, _, _)| action)
        .collect();
    for action in [
        "user.operator_grant",
        "user.operator_revoke",
        "user.disable",
        "user.enable",
        "tenant.delete",
    ] {
        assert!(audited.iter().any(|a| a == action), "{action}: {audited:?}");
    }
}

#[sqlx::test]
async fn after_restore_says_what_it_would_do_and_does_it_only_when_told(db: PgPool) {
    let cli = Cli::new(&db);
    let tenant = cli.ok(&["tenant", "create", "acme"]);
    let tenant_id: uuid::Uuid = tenant
        .split_whitespace()
        .find_map(|word| word.parse().ok())
        .expect("the new tenant's id");
    sqlx::query(
        "INSERT INTO messages (id, tenant_id, request_hash, recipient, body, status, \
                               expires_at) \
         VALUES (gen_random_uuid(), $1, '\\x00', '8801712345678', 'hi', 'queued', \
                 now() + interval '1 hour')",
    )
    .bind(tenant_id)
    .execute(&db)
    .await
    .unwrap();
    let status = || async {
        sqlx::query_scalar::<_, String>("SELECT status FROM messages")
            .fetch_one(&db)
            .await
            .unwrap()
    };

    let preview = cli.ok(&["after-restore"]);
    assert!(
        preview.contains("to end as unknown: 1 (in 1 workspace(s))"),
        "{preview}"
    );
    assert!(preview.contains("nothing was changed"), "{preview}");
    assert_eq!(status().await, "queued");

    let done = cli.ok(&["after-restore", "--yes"]);
    assert!(
        done.contains("ended as unknown: 1 (in 1 workspace(s))"),
        "{done}"
    );
    assert_eq!(status().await, "unknown");
    assert!(
        actions(&db)
            .await
            .iter()
            .any(|(action, _, name)| action == "database.after_restore"
                && name.as_deref() == Some("alice"))
    );
}
