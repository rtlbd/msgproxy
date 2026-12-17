//! The state of the database backups, for the Console's Backups page, its overview and
//! `/metrics` (docs/operations.md, "Backups and restore").
//!
//! The backup service (`ops/backup/msgproxy-backup`) runs next to PostgreSQL and records each
//! of its jobs (`backup_runs`), how it is set up and the result of its own check
//! (`backup_service`). PostgreSQL's WAL archiver is read live (`pg_stat_archiver`): it shows
//! a failing archive at once, even when the backup service does not run. msgproxy only reads;
//! backups are taken and restored with the service's commands, never from the Console.

use serde::Serialize;
use time::{Duration, OffsetDateTime};

use crate::error::ApiError;
use crate::ops::Who;
use crate::store::{self, Archiver, BackupRequest, BackupRun, BackupService};

/// The newest backup must be younger than this: a day and two hours, so that one missed daily
/// backup is reported the same day.
pub const STALE_AFTER: Duration = Duration::hours(26);
/// A test restore is expected every week; a day of slack.
pub const VERIFY_WITHIN: Duration = Duration::days(8);
/// Jobs shown.
const RUNS: i64 = 30;
/// A backup asked for in the Console that the backup service has not taken in this time (it
/// looks every 30 seconds) is given up, and another can be asked for.
pub const REQUEST_WAIT: Duration = Duration::minutes(10);
/// One it took but has not finished in this time (it restarted on the way) is given up too.
pub const REQUEST_RUN: Duration = Duration::hours(6);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    /// Backups are written, the archive works, a test restore passed this week.
    Ok,
    /// Backups are written, but something a person should see to.
    Warning,
    /// A restore would lose data or not work: someone must act now.
    Failing,
    /// Backups are not set up at all.
    Off,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Failing,
    Warning,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Problem {
    pub level: Level,
    pub text: String,
}

/// What `assess` decides from.
#[derive(Debug, Clone, Copy)]
pub struct Facts<'a> {
    pub service: Option<&'a BackupService>,
    pub archiver: &'a Archiver,
    /// The newest backup job, whatever its result, and the newest that succeeded.
    pub last_backup: Option<&'a BackupRun>,
    pub last_good_backup: Option<&'a BackupRun>,
    /// The same for test restores.
    pub last_verify: Option<&'a BackupRun>,
    pub last_good_verify: Option<&'a BackupRun>,
    pub now: OffsetDateTime,
}

/// `2026-12-17 21:30 UTC`.
pub fn when(at: OffsetDateTime) -> String {
    let at = at.to_offset(time::UtcOffset::UTC);
    format!("{} {:02}:{:02} UTC", at.date(), at.hour(), at.minute())
}

/// The state of the backups, and what is wrong with them, worst first.
pub fn assess(f: &Facts<'_>) -> (State, Vec<Problem>) {
    let mut problems = Vec::new();
    let fail = |problems: &mut Vec<Problem>, text: String| {
        problems.push(Problem {
            level: Level::Failing,
            text,
        })
    };
    let configured = f.service.is_some_and(|s| !s.bucket.is_empty());
    let archiving = f.archiver.mode != "off";
    if !configured && !archiving {
        return (State::Off, Vec::new());
    }
    if !archiving {
        fail(
            &mut problems,
            "PostgreSQL does not archive its WAL (archive_mode is off): a restore can only go \
             back to a daily backup, and loses what came after it. Run PostgreSQL from the \
             msgproxy-postgres image with BACKUP_S3_PREFIX and the public key set."
                .into(),
        );
    }
    match f.service {
        Some(s) if s.bucket.is_empty() => fail(
            &mut problems,
            "The backup service runs without a bucket (BACKUP_S3_PREFIX is not set for it): \
             no daily backup is taken."
                .into(),
        ),
        _ => {}
    }
    let a = f.archiver;
    if let Some(failed) = a.last_failed_at
        && a.last_archived_at.is_none_or(|ok| failed > ok)
    {
        fail(
            &mut problems,
            format!(
                "WAL archiving fails since {}: segment {} could not be stored in the bucket. \
             PostgreSQL's log says why.",
                when(failed),
                a.last_failed_wal.as_deref().unwrap_or("?"),
            ),
        );
    }
    match f.last_good_backup {
        None => fail(&mut problems, "No backup has finished yet.".into()),
        Some(b) if f.now - b.finished_at > STALE_AFTER => fail(
            &mut problems,
            format!(
                "The newest backup finished {}, more than 26 hours ago: the daily backup did not \
             run, or failed.",
                when(b.finished_at)
            ),
        ),
        Some(_) => {}
    }
    if let Some(b) = f.last_backup.filter(|b| !b.ok) {
        fail(
            &mut problems,
            format!(
                "The last backup, {}, failed: {}.",
                when(b.finished_at),
                b.detail
                    .as_deref()
                    .unwrap_or("the backup service's log says why")
            ),
        );
    }
    if let Some(b) = f.last_verify.filter(|b| !b.ok) {
        fail(
            &mut problems,
            format!(
                "The last test restore, {}, failed: {}.",
                when(b.finished_at),
                b.detail.as_deref().unwrap_or("the log says why")
            ),
        );
    }
    // The service's own check also looks in the bucket. Said only when nothing above already
    // explains it, as it usually repeats one of them.
    if problems.is_empty()
        && let Some(s) = f.service
        && s.check_ok == Some(false)
    {
        fail(
            &mut problems,
            format!(
                "The backup service's check fails: {}.",
                s.check_detail.as_deref().unwrap_or("its log says why")
            ),
        );
    }

    let warn = |problems: &mut Vec<Problem>, text: String| {
        problems.push(Problem {
            level: Level::Warning,
            text,
        })
    };
    match f.service {
        None => warn(
            &mut problems,
            "The backup service has not reported to the database: is it running (the backup \
             service of compose.prod.yaml)?"
                .into(),
        ),
        Some(s) if configured => {
            let tested = f
                .last_good_verify
                .is_some_and(|v| f.now - v.finished_at <= VERIFY_WITHIN);
            if !tested {
                let how = if s.verify_possible {
                    "the weekly test restore did not run"
                } else {
                    "the backup service has only the public key: run msgproxy-backup verify \
                     with the private key every week"
                };
                let since = match f.last_good_verify {
                    Some(v) => format!("No test restore since {}", when(v.finished_at)),
                    None => "No test restore yet".into(),
                };
                warn(&mut problems, format!("{since}: {how}."));
            }
            if !s.heartbeat {
                warn(
                    &mut problems,
                    "Nobody is told when a backup fails: set BACKUP_HEARTBEAT_URL, or alert on \
                     msgproxy_backup_failing."
                        .into(),
                );
            }
        }
        Some(_) => {}
    }

    let state = if problems.iter().any(|p| p.level == Level::Failing) {
        State::Failing
    } else if problems.is_empty() {
        State::Ok
    } else {
        State::Warning
    };
    (state, problems)
}

/// The span a restore can reach back to: from the end of the oldest base backup kept to the
/// newest archived WAL. An estimate from the jobs recorded here; `msgproxy-backup list` shows
/// what the bucket holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Window {
    #[serde(with = "time::serde::rfc3339")]
    pub from: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub to: OffsetDateTime,
}

/// The last `msgproxy after-restore`, from the audit log, and what is left to check after it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Restored {
    #[serde(with = "time::serde::rfc3339")]
    pub at: OffsetDateTime,
    pub by: Option<String>,
    pub messages_unknown: i64,
    pub tenants: i64,
    pub logins_ended: i64,
    /// The newest message, audit record or payment the restored database held: roughly where
    /// the backup ends. `null` for a restore made by an older msgproxy.
    #[serde(with = "time::serde::rfc3339::option")]
    pub data_until: Option<OffsetDateTime>,
    /// The workspaces whose waiting messages ended `unknown`, most first.
    pub per_tenant: Vec<RestoredTenant>,
    /// Whether a backup succeeded after it (restore.sh takes one).
    pub backed_up_since: bool,
    /// An operator went through the checklist in the Console.
    pub reviewed: Option<Review>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RestoredTenant {
    pub tenant_id: uuid::Uuid,
    /// `null` once the tenant is gone.
    pub name: Option<String>,
    pub messages: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Review {
    #[serde(with = "time::serde::rfc3339")]
    pub at: OffsetDateTime,
    pub by: Option<String>,
}

/// The newest restore, with its review.
pub async fn restored(db: &sqlx::PgPool) -> sqlx::Result<Option<Restored>> {
    let Some(r) = store::last_restore(db).await? else {
        return Ok(None);
    };
    let detail = &r.detail.0;
    let n = |k: &str| detail.get(k).and_then(|v| v.as_i64()).unwrap_or(0);
    let mut per_tenant: Vec<(uuid::Uuid, i64)> = detail
        .get("per_tenant")
        .and_then(|v| v.as_object())
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| Some((k.parse().ok()?, v.as_i64()?)))
                .collect()
        })
        .unwrap_or_default();
    per_tenant.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let ids: Vec<uuid::Uuid> = per_tenant.iter().map(|(id, _)| *id).collect();
    let names = store::tenant_names(db, &ids).await?;
    let reviewed = store::last_restore_review(db)
        .await?
        .filter(|v| v.id > r.id)
        .map(|v| Review {
            at: v.at,
            by: v.actor_name,
        });
    Ok(Some(Restored {
        at: r.at,
        by: r.actor_name.clone(),
        messages_unknown: n("messages_unknown"),
        tenants: n("tenants"),
        logins_ended: n("logins_ended"),
        data_until: detail
            .get("data_until")
            .and_then(|v| v.as_str())
            .and_then(|t| {
                OffsetDateTime::parse(t, &time::format_description::well_known::Rfc3339).ok()
            }),
        per_tenant: per_tenant
            .into_iter()
            .map(|(tenant_id, messages)| RestoredTenant {
                tenant_id,
                name: names.get(&tenant_id).cloned(),
                messages,
            })
            .collect(),
        backed_up_since: store::backed_up_since(db, r.at).await?,
        reviewed,
    }))
}

/// An operator went through the checklist after the newest restore: the Console stops asking.
pub async fn review_restore(
    db: &sqlx::PgPool,
    who: Who<'_>,
    now: OffsetDateTime,
) -> Result<Restored, ApiError> {
    let restore = restored(db).await?;
    let Some(restore) = restore.filter(|r| r.reviewed.is_none()) else {
        return Err(ApiError::conflict(
            "not_restored",
            "there is no restore left to review",
        ));
    };
    let mut tx = db.begin().await?;
    who.record(
        None,
        "database.restore_reviewed",
        None,
        serde_json::json!({ "after_restore_at": restore.at.format(
            &time::format_description::well_known::Rfc3339).ok() }),
        now,
    )
    .write(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(restored(db).await?.unwrap_or(restore))
}

/// Asks the backup service for a backup now ("Back up now"). It takes the request within 30
/// seconds and records how it went in the request.
pub async fn request_backup(
    db: &sqlx::PgPool,
    who: Who<'_>,
    now: OffsetDateTime,
) -> Result<BackupRequest, ApiError> {
    let service = store::backup_service(db).await?;
    if !service.is_some_and(|s| !s.bucket.is_empty()) {
        return Err(ApiError::conflict(
            "backups_off",
            "backups are not set up, or the backup service has not started: nothing would take \
             the backup",
        ));
    }
    let mut tx = db.begin().await?;
    store::abandon_backup_requests(&mut tx, now, REQUEST_WAIT, REQUEST_RUN).await?;
    let (_, by_id, by_name) = who.actor.columns();
    let Some(request) = store::request_backup(&mut tx, now, by_id.as_deref(), by_name).await?
    else {
        return Err(ApiError::conflict(
            "backup_requested",
            "a backup was already asked for and has not finished",
        ));
    };
    let id = request.id.to_string();
    who.record(
        None,
        "backup.request",
        Some(("backup_request", &id)),
        serde_json::json!({}),
        now,
    )
    .write(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(request)
}

/// Everything the Backups page shows.
#[derive(Debug, Clone, Serialize)]
pub struct Status {
    #[serde(with = "time::serde::rfc3339")]
    pub at: OffsetDateTime,
    pub state: State,
    pub problems: Vec<Problem>,
    pub service: Option<BackupService>,
    pub archiver: Archiver,
    pub database_bytes: i64,
    /// The newest backup and test restore that succeeded.
    pub last_backup: Option<BackupRun>,
    pub last_verify: Option<BackupRun>,
    pub window: Option<Window>,
    /// The newest jobs, newest first.
    pub runs: Vec<BackupRun>,
    pub restored: Option<Restored>,
    /// The newest backup asked for in the Console.
    pub request: Option<BackupRequest>,
}

pub async fn status(db: &sqlx::PgPool, now: OffsetDateTime) -> sqlx::Result<Status> {
    let service = store::backup_service(db).await?;
    let archiver = store::archiver(db).await?;
    let last_backup = store::newest_backup_run(db, "backup", None).await?;
    let last_good_backup = store::newest_backup_run(db, "backup", Some(true)).await?;
    let last_verify = store::newest_backup_run(db, "verify", None).await?;
    let last_good_verify = store::newest_backup_run(db, "verify", Some(true)).await?;
    let (state, problems) = assess(&Facts {
        service: service.as_ref(),
        archiver: &archiver,
        last_backup: last_backup.as_ref(),
        last_good_backup: last_good_backup.as_ref(),
        last_verify: last_verify.as_ref(),
        last_good_verify: last_good_verify.as_ref(),
        now,
    });

    // The retention keeps every base backup of the last keep_days + 1 days (counted from its
    // last run), and the WAL after the oldest of them.
    let mut window = None;
    if let Some(newest) = &last_good_backup
        && let Some(cluster) = &newest.cluster
    {
        let keep = i64::from(service.as_ref().map_or(7, |s| s.keep_days).max(0));
        let since = newest.started_at - Duration::days(keep + 1);
        let oldest = store::oldest_backup_since(db, cluster, since)
            .await?
            .unwrap_or_else(|| newest.clone());
        let archived = archiver
            .last_archived_at
            .filter(|_| archiver.mode != "off")
            .unwrap_or(newest.finished_at);
        window = Some(Window {
            from: oldest.finished_at,
            to: archived.max(newest.finished_at),
        });
    }

    let restored = restored(db).await?;

    Ok(Status {
        at: now,
        state,
        problems,
        service,
        database_bytes: archiver.database_bytes,
        archiver,
        last_backup: last_good_backup,
        last_verify: last_good_verify,
        window,
        runs: store::backup_runs(db, RUNS).await?,
        restored,
        request: store::newest_backup_request(db).await?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    const NOW: OffsetDateTime = datetime!(2026-12-17 12:00 UTC);

    fn archiver() -> Archiver {
        Archiver {
            mode: "on".into(),
            archived_count: 10,
            last_archived_wal: Some("000000010000000000000010".into()),
            last_archived_at: Some(NOW - Duration::minutes(1)),
            failed_count: 0,
            last_failed_wal: None,
            last_failed_at: None,
            database_bytes: 1,
        }
    }

    fn service() -> BackupService {
        BackupService {
            started_at: NOW - Duration::days(3),
            bucket: "s3://backups/msgproxy".into(),
            keep_days: 7,
            backup_at: "21:30".into(),
            verify_day: 7,
            verify_possible: true,
            heartbeat: true,
            check_ok: Some(true),
            check_detail: None,
            check_at: Some(NOW - Duration::minutes(3)),
        }
    }

    fn run(id: i64, kind: &str, ok: bool, ago: Duration) -> BackupRun {
        BackupRun {
            id,
            kind: kind.into(),
            started_at: NOW - ago - Duration::minutes(2),
            finished_at: NOW - ago,
            ok,
            cluster: Some("7450000000000000001".into()),
            base_name: Some("base_000000010000000000000004".into()),
            dump_name: Some("msgproxy-20261216T213000Z.dump".into()),
            dump_bytes: Some(4096),
            detail: (!ok).then(|| "the dump failed".into()),
        }
    }

    struct Case {
        service: Option<BackupService>,
        archiver: Archiver,
        backups: Vec<BackupRun>,
        verifies: Vec<BackupRun>,
    }

    impl Case {
        fn healthy() -> Self {
            Case {
                service: Some(service()),
                archiver: archiver(),
                backups: vec![run(1, "backup", true, Duration::hours(14))],
                verifies: vec![run(2, "verify", true, Duration::days(3))],
            }
        }

        fn assess(&self) -> (State, Vec<String>) {
            fn newest(runs: &[BackupRun], ok: Option<bool>) -> Option<&BackupRun> {
                runs.iter()
                    .filter(|r| ok.is_none_or(|ok| r.ok == ok))
                    .max_by_key(|r| (r.finished_at, r.id))
            }
            let (state, problems) = assess(&Facts {
                service: self.service.as_ref(),
                archiver: &self.archiver,
                last_backup: newest(&self.backups, None),
                last_good_backup: newest(&self.backups, Some(true)),
                last_verify: newest(&self.verifies, None),
                last_good_verify: newest(&self.verifies, Some(true)),
                now: NOW,
            });
            (state, problems.into_iter().map(|p| p.text).collect())
        }
    }

    fn says(problems: &[String], part: &str) -> bool {
        problems.iter().any(|p| p.contains(part))
    }

    #[test]
    fn a_daily_backup_an_archive_and_a_test_restore_are_ok() {
        assert_eq!(Case::healthy().assess(), (State::Ok, vec![]));
    }

    #[test]
    fn nothing_set_up_is_off_and_not_a_list_of_failures() {
        let mut c = Case::healthy();
        c.service = None;
        c.archiver.mode = "off".into();
        c.backups.clear();
        c.verifies.clear();
        assert_eq!(c.assess(), (State::Off, vec![]));
        // A service without a bucket is the same as none.
        c.service = Some(BackupService {
            bucket: String::new(),
            ..service()
        });
        assert_eq!(c.assess().0, State::Off);
    }

    #[test]
    fn a_failing_archive_fails_until_a_segment_is_stored_again() {
        let mut c = Case::healthy();
        c.archiver.failed_count = 3;
        c.archiver.last_failed_wal = Some("000000010000000000000011".into());
        c.archiver.last_failed_at = Some(NOW - Duration::seconds(30));
        let (state, problems) = c.assess();
        assert_eq!(state, State::Failing);
        assert!(says(
            &problems,
            "WAL archiving fails since 2026-12-17 11:59 UTC"
        ));
        assert!(says(&problems, "000000010000000000000011"));
        // An older failure, followed by a success, is history.
        c.archiver.last_failed_at = Some(NOW - Duration::minutes(5));
        assert_eq!(c.assess().0, State::Ok);
        // Never archived, and failing.
        c.archiver.last_archived_at = None;
        assert_eq!(c.assess().0, State::Failing);
    }

    #[test]
    fn archiving_off_with_a_bucket_fails() {
        let mut c = Case::healthy();
        c.archiver.mode = "off".into();
        let (state, problems) = c.assess();
        assert_eq!(state, State::Failing);
        assert!(says(&problems, "archive_mode is off"));
    }

    #[test]
    fn a_service_without_a_bucket_while_postgres_archives_fails() {
        let mut c = Case::healthy();
        c.service.as_mut().unwrap().bucket = String::new();
        let (state, problems) = c.assess();
        assert_eq!(state, State::Failing);
        assert!(says(&problems, "without a bucket"));
    }

    #[test]
    fn no_backup_or_an_old_one_fails() {
        let mut c = Case::healthy();
        c.backups.clear();
        let (state, problems) = c.assess();
        assert_eq!(state, State::Failing);
        assert!(says(&problems, "No backup has finished yet"));

        c.backups = vec![run(
            1,
            "backup",
            true,
            Duration::hours(26) + Duration::minutes(1),
        )];
        let (state, problems) = c.assess();
        assert_eq!(state, State::Failing);
        assert!(says(&problems, "more than 26 hours ago"));

        c.backups = vec![run(1, "backup", true, Duration::hours(26))];
        assert_eq!(c.assess().0, State::Ok);
    }

    #[test]
    fn a_failed_backup_fails_until_one_succeeds_after_it() {
        let mut c = Case::healthy();
        c.backups.push(run(3, "backup", false, Duration::hours(1)));
        let (state, problems) = c.assess();
        assert_eq!(state, State::Failing);
        assert!(says(
            &problems,
            "The last backup, 2026-12-17 11:00 UTC, failed: the dump failed."
        ));
        c.backups
            .push(run(4, "backup", true, Duration::minutes(10)));
        assert_eq!(c.assess().0, State::Ok);
    }

    #[test]
    fn a_failed_test_restore_fails() {
        let mut c = Case::healthy();
        c.verifies.push(run(5, "verify", false, Duration::hours(2)));
        let (state, problems) = c.assess();
        assert_eq!(state, State::Failing);
        assert!(says(&problems, "The last test restore"));
    }

    #[test]
    fn the_services_check_is_said_when_nothing_else_explains_it() {
        let mut c = Case::healthy();
        let s = c.service.as_mut().unwrap();
        s.check_ok = Some(false);
        s.check_detail = Some("there is no base backup of this cluster in the bucket".into());
        let (state, problems) = c.assess();
        assert_eq!(state, State::Failing);
        assert_eq!(
            problems,
            vec![
                "The backup service's check fails: there is no base backup of this cluster in \
                  the bucket."
            ]
        );
        c.backups.clear();
        let (_, problems) = c.assess();
        assert!(!says(&problems, "check fails"), "{problems:?}");
    }

    #[test]
    fn no_test_restore_this_week_or_no_heartbeat_warns() {
        let mut c = Case::healthy();
        c.verifies = vec![run(
            2,
            "verify",
            true,
            Duration::days(8) + Duration::minutes(1),
        )];
        let (state, problems) = c.assess();
        assert_eq!(state, State::Warning);
        assert!(says(
            &problems,
            "No test restore since 2026-12-09 11:59 UTC"
        ));

        c.verifies.clear();
        c.service.as_mut().unwrap().verify_possible = false;
        let (state, problems) = c.assess();
        assert_eq!(state, State::Warning);
        assert!(says(
            &problems,
            "No test restore yet: the backup service has only the public key"
        ));

        let mut c = Case::healthy();
        c.service.as_mut().unwrap().heartbeat = false;
        let (state, problems) = c.assess();
        assert_eq!(state, State::Warning);
        assert!(says(&problems, "BACKUP_HEARTBEAT_URL"));
    }

    #[test]
    fn a_silent_service_warns_while_the_archive_works() {
        let mut c = Case::healthy();
        c.service = None;
        let (state, problems) = c.assess();
        assert_eq!(state, State::Warning);
        assert!(says(&problems, "has not reported"));
    }
}
