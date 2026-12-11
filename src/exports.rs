//! A workspace's export (phase 5 of `docs/dashboard.md`): its messages (with their sends),
//! webhook events and audit log as gzip-compressed JSON lines, built in the background.
//! Reference: `docs/app-api.md#data`.
//!
//! The owner asks (`POST …/exports`); a row is queued. Every instance runs [`run_worker`],
//! which takes the oldest waiting export with a lease (`SKIP LOCKED`, like the dispatcher's
//! messages), builds the file a page at a time and stores it, in the database or in
//! `data.export_dir`, in the transaction that marks it ready and queues the e-mail with its
//! link. A worker that dies leaves its lease to run out; another instance builds it again. The
//! file can be downloaded by the workspace's owner and admins for `data.export_link_hours`;
//! then [`expire`] deletes it.
//!
//! The file's lines: one `{"type": "export", …}` header, then one object per message
//! (`"type": "message"`), per event (`"event"`) and per audit record (`"audit"`), oldest first.

use std::io::Write;
use std::path::Path;
use std::time::Duration;

use flate2::Compression;
use flate2::write::GzEncoder;
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::audit::Actor;
use crate::mail;
use crate::ops::Who;
use crate::state::AppState;
use crate::store::{self, ClaimedExport, ExportFile};

/// How long a worker holds an export before another may take it; renewed while it builds.
const LEASE: time::Duration = time::Duration::minutes(5);
/// Rows read at a time.
const PAGE: i64 = 1_000;
/// Tries before an export is given up.
pub const MAX_ATTEMPTS: i32 = 3;
/// Expired exports deleted per run.
const EXPIRE_BATCH: i64 = 100;
/// The audit log's actor for what the export worker does.
pub const COMPONENT: &str = "exports";

/// The file name of an export, in `data.export_dir` and for the browser.
pub fn file_name(id: Uuid) -> String {
    format!("export-{id}.jsonl.gz")
}

/// Builds exports until cancelled, looking for one every `data.export_poll_secs`.
pub async fn run_worker(state: AppState, cancel: CancellationToken) {
    let every = Duration::from_secs(state.config.data.export_poll_secs);
    loop {
        match build_once(&state).await {
            Ok(true) => continue,
            Ok(false) => {}
            Err(e) => tracing::warn!(error = %format!("{e:#}"), "exports: building one failed"),
        }
        tokio::select! {
            () = cancel.cancelled() => break,
            () = tokio::time::sleep(every) => {}
        }
    }
}

/// Builds the oldest waiting export, if there is one. `true` when one was taken.
pub async fn build_once(state: &AppState) -> anyhow::Result<bool> {
    let now = OffsetDateTime::now_utc();
    let Some(claimed) = store::claim_export(&state.db, now, now + LEASE).await? else {
        return Ok(false);
    };
    if claimed.attempts > MAX_ATTEMPTS {
        // Taken over from workers whose leases ran out every time: building it may be what
        // stops them (a file too big for memory). It is given up rather than tried forever.
        tracing::warn!(export = %claimed.id, attempts = claimed.attempts,
            "exports: an export whose workers kept stopping is given up");
        store::export_failed(
            &state.db,
            &claimed,
            "the export could not be built",
            true,
            OffsetDateTime::now_utc(),
        )
        .await?;
        return Ok(true);
    }
    match build(state, &claimed).await {
        Ok(()) => {}
        Err(e) => {
            let give_up = claimed.attempts >= MAX_ATTEMPTS;
            tracing::warn!(export = %claimed.id, attempts = claimed.attempts, give_up,
                error = %format!("{e:#}"), "exports: an export could not be built");
            store::export_failed(
                &state.db,
                &claimed,
                "the export could not be built",
                give_up,
                OffsetDateTime::now_utc(),
            )
            .await?;
        }
    }
    Ok(true)
}

/// A gzip file being written, with its row counts.
struct Writer {
    gz: GzEncoder<Vec<u8>>,
}

impl Writer {
    fn line(&mut self, value: &Value) -> anyhow::Result<()> {
        serde_json::to_writer(&mut self.gz, value)?;
        self.gz.write_all(b"\n")?;
        Ok(())
    }
}

async fn build(state: &AppState, e: &ClaimedExport) -> anyhow::Result<()> {
    let cfg = &state.config.data;
    let max = cfg.export_max_rows;
    let started = OffsetDateTime::now_utc();
    let workspace = store::tenant_workspace(&state.db, e.tenant_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("the tenant is gone"))?;
    let mut w = Writer {
        gz: GzEncoder::new(Vec::new(), Compression::default()),
    };
    w.line(&json!({
        "type": "export",
        "format": 1,
        "id": e.id,
        "workspace": {
            "id": workspace.id,
            "name": workspace.name,
            "display_name": workspace.display_name,
        },
        "created_at": started.format(&Rfc3339)?,
        "max_rows_per_kind": max,
    }))?;

    let keep_lease = |w: &ClaimedExport| {
        let db = state.db.clone();
        let w = w.clone();
        async move {
            let until = OffsetDateTime::now_utc() + LEASE;
            if !store::extend_export_lease(&db, &w, until).await? {
                anyhow::bail!("the lease on the export was lost");
            }
            anyhow::Ok(())
        }
    };

    let mut messages = 0_i64;
    let mut after = None;
    while messages < max {
        let page =
            store::export_messages_page(&state.db, e.tenant_id, after, PAGE.min(max - messages))
                .await?;
        for (_, _, row) in &page {
            w.line(row)?;
        }
        messages += i64::try_from(page.len())?;
        match page.last() {
            Some((at, id, _)) if i64::try_from(page.len())? == PAGE => after = Some((*at, *id)),
            _ => break,
        }
        keep_lease(e).await?;
    }
    let mut events = 0_i64;
    let mut after = None;
    while events < max {
        let page = store::export_events_page(&state.db, e.tenant_id, after, PAGE.min(max - events))
            .await?;
        for (_, _, row) in &page {
            w.line(row)?;
        }
        events += i64::try_from(page.len())?;
        match page.last() {
            Some((at, id, _)) if i64::try_from(page.len())? == PAGE => after = Some((*at, *id)),
            _ => break,
        }
        keep_lease(e).await?;
    }
    let mut audit = 0_i64;
    let mut after = 0;
    while audit < max {
        let page =
            store::export_audit_page(&state.db, e.tenant_id, after, PAGE.min(max - audit)).await?;
        for (_, row) in &page {
            w.line(row)?;
        }
        audit += i64::try_from(page.len())?;
        match page.last() {
            Some((id, _)) if i64::try_from(page.len())? == PAGE => after = *id,
            _ => break,
        }
        keep_lease(e).await?;
    }
    let bytes = w.gz.finish()?;
    let counts = json!({
        "messages": messages,
        "events": events,
        "audit": audit,
        // A kind that reached the limit may have more rows than the file holds.
        "truncated": messages >= max || events >= max || audit >= max,
    });

    // The file goes where it is kept, then the row says it is ready.
    let name = file_name(e.id);
    let in_dir = cfg.export_dir.as_deref();
    if let Some(dir) = in_dir {
        tokio::fs::create_dir_all(dir).await?;
        let part = dir.join(format!("{name}.part"));
        tokio::fs::write(&part, &bytes).await?;
        tokio::fs::rename(&part, dir.join(&name)).await?;
    }
    let now = OffsetDateTime::now_utc();
    let expires_at = now + time::Duration::hours(cfg.export_link_hours);
    let size = i64::try_from(bytes.len())?;
    let mut tx = state.db.begin().await?;
    let ready = store::export_ready(
        &mut tx,
        e,
        &ExportFile {
            data: in_dir.is_none().then_some(bytes.as_slice()),
            path: in_dir.is_some().then_some(name.as_str()),
            size_bytes: size,
            counts: &counts,
        },
        now,
        expires_at,
    )
    .await?;
    if !ready {
        tx.rollback().await?;
        remove_files(in_dir, &[name]).await;
        anyhow::bail!("the lease on the export was lost");
    }
    let actor = Actor::System {
        component: COMPONENT,
    };
    let target = e.id.to_string();
    Who::cli(&actor)
        .record(
            Some(e.tenant_id),
            "export.ready",
            Some(("export", &target)),
            json!({ "size_bytes": size, "counts": counts }),
            now,
        )
        .write(&mut *tx)
        .await?;
    if let Some(to) = &e.requested_email {
        let label = store::tenant_label(&mut *tx, e.tenant_id).await?;
        let link = format!(
            "{}/w/{}/data?export={}",
            state.config.app.url.as_deref().unwrap_or_default(),
            e.tenant_id,
            e.id
        );
        let email = mail::export_ready(&label, &expires_at.format(&Rfc3339)?, &link);
        store::enqueue_email(&mut *tx, to, &email.subject, &email.body, now).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Deletes exports past their end: their data in the database, their files in
/// `data.export_dir`. Returns how many.
pub async fn expire(state: &AppState, now: OffsetDateTime) -> anyhow::Result<usize> {
    let gone = store::expire_exports(&state.db, now, EXPIRE_BATCH).await?;
    let files: Vec<String> = gone.iter().filter_map(|(_, p)| p.clone()).collect();
    remove_files(state.config.data.export_dir.as_deref(), &files).await;
    Ok(gone.len())
}

/// Deletes export files from `dir`. A file that is already gone is no error; another failure
/// is logged (the file is then an orphan an operator can delete).
pub async fn remove_files(dir: Option<&Path>, names: &[String]) {
    let Some(dir) = dir else { return };
    for name in names {
        // Only names this module made: never a path that leaves the directory.
        if name.contains('/') || name.contains('\\') || name.starts_with('.') {
            continue;
        }
        match tokio::fs::remove_file(dir.join(name)).await {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!(file = %name, error = %e, "an export file was not deleted"),
        }
    }
}

/// The file of a ready export: from the database, or read from `data.export_dir`.
pub async fn read_file(
    dir: Option<&Path>,
    data: Option<Vec<u8>>,
    path: Option<String>,
) -> anyhow::Result<Vec<u8>> {
    match (data, path, dir) {
        (Some(data), _, _) => Ok(data),
        (None, Some(name), Some(dir)) if !name.contains('/') && !name.starts_with('.') => {
            Ok(tokio::fs::read(dir.join(name)).await?)
        }
        _ => anyhow::bail!("the export's file is not where it should be"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn lines_are_gzip_json() {
        let mut w = Writer {
            gz: GzEncoder::new(Vec::new(), Compression::default()),
        };
        w.line(&json!({ "type": "message", "text": "a\nb" }))
            .unwrap();
        w.line(&json!({ "type": "audit" })).unwrap();
        let bytes = w.gz.finish().unwrap();
        let mut text = String::new();
        flate2::read::GzDecoder::new(bytes.as_slice())
            .read_to_string(&mut text)
            .unwrap();
        let lines: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["text"], "a\nb");
        assert_eq!(lines[1]["type"], "audit");
    }

    #[test]
    fn file_names_stay_in_their_directory() {
        let id = Uuid::nil();
        assert_eq!(
            file_name(id),
            "export-00000000-0000-0000-0000-000000000000.jsonl.gz"
        );
        assert!(!file_name(id).contains('/'));
    }

    #[tokio::test]
    async fn a_file_outside_the_directory_is_never_read_or_removed() {
        let dir = std::env::temp_dir();
        assert!(
            read_file(Some(&dir), None, Some("../etc/passwd".into()))
                .await
                .is_err()
        );
        assert!(read_file(None, None, Some("x".into())).await.is_err());
        assert_eq!(
            read_file(None, Some(vec![1, 2]), None).await.unwrap(),
            vec![1, 2]
        );
        // Nothing to remove, nothing fails.
        remove_files(Some(&dir), &["../nothing".into(), "missing.gz".into()]).await;
    }
}
