//! The admin CLI, run as the real binary against a test database. Needs `DATABASE_URL`.

use std::path::PathBuf;
use std::process::Command;

use sqlx::PgPool;

struct Cli {
    config: PathBuf,
    database_url: String,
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
        plans.contains("default\t3000\t300\tnone\tnone\t10000\t0"),
        "{plans}"
    );
    assert!(
        plans.contains("pro\t600\t40\tnone\t100000\tnone\t1"),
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
    assert!(nodes.contains("node-1\tclosed\t0"), "{nodes}");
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
    assert!(nodes.contains("node-1\topen\t7"), "{nodes}");
    assert!(nodes.contains("connection refused"), "{nodes}");
    assert!(
        cli.ok(&["node", "reset", "node-1"])
            .contains("circuit of node-1 closed")
    );
    assert!(cli.ok(&["node", "list"]).contains("node-1\tclosed\t0"));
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
