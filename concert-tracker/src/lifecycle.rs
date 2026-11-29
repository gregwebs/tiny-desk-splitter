use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use rusqlite::Connection;

use crate::concert_media::{find_downloaded_file, MediaRemovalError};
use crate::db;
use crate::events::{self, Event};
use crate::jobs::run::RecoveryReason;
use crate::jobs::{JobKind, JobRegistry};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeleteDownloadOutcome {
    Deleted { removed_file: Option<PathBuf> },
    MissingFileRequiresConfirmation,
    NotDownloaded,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeleteRedundantSourceOutcome {
    Deleted { removed_file: Option<PathBuf> },
    NotRedundant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteSplitOutcome {
    Deleted,
    NoSplitState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteTrackOutcome {
    pub track_index: usize,
    pub track_title: String,
    pub removed_files: Vec<PathBuf>,
    pub split_cleared: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelJobOutcome {
    CancelledRunning,
    DroppedQueued,
    MarkedStaleFailed,
    NoSuchActiveJob,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InProgressFailureCount {
    pub downloads: usize,
    pub splits: usize,
    pub archives: usize,
}

impl InProgressFailureCount {
    pub fn as_tuple(self) -> (usize, usize, usize) {
        (self.downloads, self.splits, self.archives)
    }
}

pub fn delete_download(
    conn: &Connection,
    working_dir: &Path,
    id: i64,
    force: bool,
) -> Result<DeleteDownloadOutcome> {
    let concert = db::concerts::get_concert(conn, id)?;
    if concert.downloaded_at.is_none() {
        return Ok(DeleteDownloadOutcome::NotDownloaded);
    }

    let mut removed_file = None;
    if !force {
        let path = concert
            .album
            .as_deref()
            .and_then(|album| find_downloaded_file(working_dir, album));
        let Some(path) = path else {
            return Ok(DeleteDownloadOutcome::MissingFileRequiresConfirmation);
        };
        std::fs::remove_file(&path)
            .with_context(|| format!("Failed to remove {}", path.display()))?;
        removed_file = Some(path);
    }

    db::lifecycle::clear_download_state(conn, id)?;
    Ok(DeleteDownloadOutcome::Deleted { removed_file })
}

pub fn delete_redundant_source(
    conn: &Connection,
    working_dir: &Path,
    id: i64,
) -> Result<DeleteRedundantSourceOutcome> {
    let concert = db::concerts::get_concert(conn, id)?;
    let stored_ts = db::split_timestamps::get_split_timestamps(conn, id)?.user;
    let is_redundant = crate::concert_media::ConcertMediaInventory::for_concert(
        working_dir,
        &concert,
        stored_ts.as_deref(),
    )
    .source_redundant();
    if !is_redundant {
        return Ok(DeleteRedundantSourceOutcome::NotRedundant);
    }

    let source_path = concert
        .album
        .as_deref()
        .and_then(|album| find_downloaded_file(working_dir, album));
    if let Some(path) = source_path.as_ref() {
        std::fs::remove_file(path)
            .with_context(|| format!("Failed to remove {}", path.display()))?;
    }

    db::lifecycle::clear_download_state(conn, id)?;
    events::record_now(conn, id, Event::SourceRedundantDelete, None);
    Ok(DeleteRedundantSourceOutcome::Deleted {
        removed_file: source_path,
    })
}

pub fn delete_split(conn: &Connection, id: i64) -> Result<DeleteSplitOutcome> {
    let concert = db::concerts::get_concert(conn, id)?;
    let has_split_error = !concert.split_errors.is_empty();
    if concert.split_at.is_none() && !has_split_error {
        return Ok(DeleteSplitOutcome::NoSplitState);
    }

    db::lifecycle::clear_split_state(conn, id)?;
    Ok(DeleteSplitOutcome::Deleted)
}

pub fn delete_track(
    conn: &Connection,
    working_dir: &Path,
    id: i64,
    track_index: usize,
) -> Result<DeleteTrackOutcome, MediaRemovalError> {
    let concert = db::concerts::get_concert(conn, id)?;
    let track_title = concert
        .set_list
        .get(track_index)
        .ok_or_else(|| anyhow!("track index {track_index} not found"))?
        .clone();
    let album = concert
        .album
        .as_deref()
        .ok_or_else(|| anyhow!("concert has no album"))?;
    // Canonical discovery, not a hand-built path: whatever extension the media
    // is in, deleting the track removes it. The removal holds the publication
    // lock and keeps the published manifest true, so it reports a publication
    // in progress rather than deleting files out from under it.
    let removed_files = crate::concert_media::remove_track_files(working_dir, album, &track_title)
        .map_err(|error| {
            error.add_context(format!("failed to delete media for track {track_title}"))
        })?;
    for path in &removed_files {
        tracing::info!(
            "delete_track: removed {} for concert {}",
            path.display(),
            id
        );
    }

    let mut tracks_present = concert.tracks_present.clone();
    if tracks_present.len() < concert.set_list.len() {
        tracks_present.resize(concert.set_list.len(), true);
    }
    let already_absent = !tracks_present[track_index] && removed_files.is_empty();
    tracks_present[track_index] = false;

    // A retried deletion of a track that is already absent succeeds without
    // recording a second `track_delete` event.
    if !already_absent {
        let json = serde_json::json!({"track_index": track_index, "track_title": &track_title})
            .to_string();
        events::record_now(conn, id, Event::TrackDelete, Some(&json));
    }

    let split_cleared = !already_absent && tracks_present.iter().all(|present| !present);
    if split_cleared {
        db::lifecycle::clear_split_state(conn, id)?;
    } else {
        db::split_timestamps::set_tracks_present(conn, id, &tracks_present)?;
    }

    Ok(DeleteTrackOutcome {
        track_index,
        track_title,
        removed_files,
        split_cleared,
    })
}

/// Remove one interlude's media file, recording an `interlude_delete` event only
/// when a file was actually removed: deleting an interlude whose file is already
/// gone is a successful no-op, so a retried request leaves the audit trail as it
/// was.
pub fn delete_interlude(
    conn: &Connection,
    working_dir: &Path,
    id: i64,
    interlude_index: usize,
) -> Result<DeleteInterludeOutcome, MediaRemovalError> {
    let concert = db::concerts::get_concert(conn, id)?;
    let album = concert
        .album
        .as_deref()
        .ok_or_else(|| anyhow!("concert {id} has no album, so it has no interlude files"))?;

    // Canonical discovery and mutation live in Concert Media Inventory, so this
    // module no longer builds an interlude path or probes extensions itself.
    let removed_files =
        crate::concert_media::remove_interlude_files(working_dir, album, interlude_index).map_err(
            |error| error.add_context(format!("failed to delete interlude {interlude_index}")),
        )?;
    for path in &removed_files {
        tracing::info!(
            "remove_interlude: removed {} for concert {}",
            path.display(),
            id
        );
    }

    if !removed_files.is_empty() {
        let json = serde_json::json!({"interlude_index": interlude_index}).to_string();
        events::record_now(conn, id, Event::InterludeDelete, Some(&json));
    }

    Ok(DeleteInterludeOutcome { removed_files })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteInterludeOutcome {
    pub removed_files: Vec<PathBuf>,
}

/// Cancel the running/queued/stale job named by `(id, job_kind)`.
///
/// All three kinds route through the Job Run engine's
/// [`crate::jobs::run::cancel`]: gate-arbitrated exactly-one-terminal-outcome,
/// and a Failed Job row on a won cancellation (see `docs/jobs.md`). The stale
/// branch commits the same Failed Job row and writes its cancellation log
/// under `log_dir`; a won running cancellation also writes that log.
pub fn cancel_job(
    conn: &Connection,
    registry: &Arc<JobRegistry>,
    id: i64,
    job_kind: JobKind,
    log_dir: Option<&Path>,
) -> Result<CancelJobOutcome> {
    let outcome = match job_kind {
        JobKind::Download => crate::jobs::run::cancel(
            conn,
            registry,
            &crate::jobs::download::DownloadCancellation::new(id),
            log_dir,
        )?,
        JobKind::Split => crate::jobs::run::cancel(
            conn,
            registry,
            &crate::jobs::split::SplitCancellation::new(id),
            log_dir,
        )?,
        JobKind::Archive => crate::jobs::run::cancel(
            conn,
            registry,
            &crate::jobs::archive::ArchiveCancellation::new(id),
            log_dir,
        )?,
    };
    Ok(match outcome {
        crate::jobs::run::CancelOutcome::CancelledRunning => CancelJobOutcome::CancelledRunning,
        crate::jobs::run::CancelOutcome::DroppedQueued => CancelJobOutcome::DroppedQueued,
        crate::jobs::run::CancelOutcome::MarkedStaleFailed => CancelJobOutcome::MarkedStaleFailed,
        crate::jobs::run::CancelOutcome::NoSuchActiveJob => CancelJobOutcome::NoSuchActiveJob,
    })
}

/// Convert every stale accepted Job Run (download, split, archive) into a
/// transactional Failed Job via [`crate::jobs::run::recover_failed`], each
/// with its synthesized log under `log_dir`. Used at server startup (before
/// the registry exists) and after graceful shutdown's
/// `JobRegistry::cancel_all` (once every slot/gate is already gone) — see
/// `recover_failed`'s doc comment for why no gate/reservation is needed here.
/// The [`RecoveryReason`] is the failure message recorded on every row and
/// also selects the log's explanation of what happened to the output the
/// interrupted run had captured.
pub fn fail_in_progress_jobs(
    conn: &Connection,
    reason: RecoveryReason,
    log_dir: Option<&Path>,
) -> Result<InProgressFailureCount> {
    let download_ids = ids_with_column(conn, "download_started_at")?;
    for id in &download_ids {
        crate::jobs::run::recover_failed(
            conn,
            &crate::jobs::download::DownloadCancellation::new(*id),
            reason,
            log_dir,
        )?;
    }

    let split_ids = ids_with_column(conn, "split_started_at")?;
    for id in &split_ids {
        crate::jobs::run::recover_failed(
            conn,
            &crate::jobs::split::SplitCancellation::new(*id),
            reason,
            log_dir,
        )?;
    }

    let archive_ids = ids_with_column(conn, "archive_started_at")?;
    for id in &archive_ids {
        crate::jobs::run::recover_failed(
            conn,
            &crate::jobs::archive::ArchiveCancellation::new(*id),
            reason,
            log_dir,
        )?;
    }

    Ok(InProgressFailureCount {
        downloads: download_ids.len(),
        splits: split_ids.len(),
        archives: archive_ids.len(),
    })
}

pub fn reset_in_progress(conn: &Connection) -> Result<usize> {
    let rows = conn
        .execute(
            "UPDATE concerts SET download_started_at = NULL, split_started_at = NULL, archive_started_at = NULL
             WHERE download_started_at IS NOT NULL OR split_started_at IS NOT NULL OR archive_started_at IS NOT NULL",
            [],
        )
        .context("Failed to reset in-progress")?;
    Ok(rows)
}

fn ids_with_column(conn: &Connection, column: &str) -> Result<Vec<i64>> {
    conn.prepare(&format!(
        "SELECT id FROM concerts WHERE {column} IS NOT NULL ORDER BY id"
    ))?
    .query_map([], |row| row.get::<_, i64>(0))?
    .collect::<rusqlite::Result<_>>()
    .with_context(|| format!("Failed to read concerts with {column}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tokio::sync::oneshot;

    use crate::jobs::run::CANCELLED_BY_USER;
    use crate::jobs::JobKey;
    use crate::model::{concert_dir, sanitize_filename};

    /// Reserve `key` and immediately activate it with `handle`, producing an
    /// accepted, cancellable slot equivalent to what production admission
    /// (`jobs::run::submit`) creates, without driving the full async engine.
    /// Stands in for the removed legacy `JobRegistry::insert` in tests that
    /// only need a running slot for `cancel_job` to act on.
    fn reserve_running(registry: &JobRegistry, key: JobKey, handle: tokio::task::JoinHandle<()>) {
        let (reservation, _signal) = registry
            .try_reserve(key)
            .expect("key must not already be reserved/running");
        reservation.activate(handle);
    }

    fn insert_concert(conn: &Connection, album: &str, tracks: &[&str]) -> i64 {
        let source_url = format!("https://example.test/{album}");
        db::seeds::SeedContext::new(conn)
            .seed_scraped_concert(db::seeds::SeedScrapedConcert {
                source_url: Some(source_url),
                title: Some(album.to_string()),
                concert_date: None,
                artist: Some("Artist".to_string()),
                album: Some(album.to_string()),
                set_list: Some(tracks.iter().map(|track| track.to_string()).collect()),
            })
            .unwrap()
            .id
    }

    fn downloaded_file(working_dir: &Path, album: &str) -> PathBuf {
        let dir = concert_dir(working_dir, album);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{}.mp4", sanitize_filename(album)));
        fs::write(&path, b"source").unwrap();
        path
    }

    fn track_file(working_dir: &Path, album: &str, title: &str, ext: &str) -> PathBuf {
        let dir = concert_dir(working_dir, album);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{}.{}", sanitize_filename(title), ext));
        fs::write(&path, b"track").unwrap();
        path
    }

    fn events_for(conn: &Connection, id: i64) -> Vec<String> {
        events::list_for_concert(conn, id)
            .into_iter()
            .map(|event| event.event)
            .collect()
    }

    #[test]
    fn delete_download_preserves_split_state() {
        let conn = db::connection::open_in_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let id = insert_concert(&conn, "Album", &["One", "Two"]);
        let source = downloaded_file(dir.path(), "Album");
        db::lifecycle::mark_download_succeeded(&conn, id, "mp4").unwrap();
        db::lifecycle::mark_split_succeeded(&conn, id).unwrap();
        db::split_timestamps::set_tracks_present(&conn, id, &[true, true]).unwrap();

        let outcome = delete_download(&conn, dir.path(), id, false).unwrap();

        assert_eq!(
            outcome,
            DeleteDownloadOutcome::Deleted {
                removed_file: Some(source)
            }
        );
        let concert = db::concerts::get_concert(&conn, id).unwrap();
        assert!(concert.downloaded_at.is_none());
        assert!(concert.split_at.is_some());
        assert_eq!(concert.tracks_present, vec![true, true]);
        assert!(events_for(&conn, id).contains(&"download_delete".to_string()));
    }

    #[test]
    fn delete_redundant_source_requires_coverage_and_records_both_events() {
        let conn = db::connection::open_in_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let id = insert_concert(&conn, "Album", &["One"]);
        let source = downloaded_file(dir.path(), "Album");
        db::lifecycle::mark_download_succeeded(&conn, id, "mp4").unwrap();
        db::lifecycle::mark_split_succeeded(&conn, id).unwrap();
        db::split_timestamps::set_tracks_present(&conn, id, &[true]).unwrap();
        db::split_timestamps::set_media_duration(&conn, id, 10.0).unwrap();

        assert_eq!(
            delete_redundant_source(&conn, dir.path(), id).unwrap(),
            DeleteRedundantSourceOutcome::NotRedundant
        );

        let timestamps = serde_json::to_string(&vec![concert_types::SongTimestamp {
            title: "One".to_string(),
            start_time: 0.0,
            end_time: 10.0,
            duration: 10.0,
        }])
        .unwrap();
        conn.execute(
            "UPDATE concerts SET user_split_timestamps_json = ?1 WHERE id = ?2",
            rusqlite::params![timestamps, id],
        )
        .unwrap();

        assert_eq!(
            delete_redundant_source(&conn, dir.path(), id).unwrap(),
            DeleteRedundantSourceOutcome::Deleted {
                removed_file: Some(source)
            }
        );
        let event_names = events_for(&conn, id);
        assert!(event_names.contains(&"download_delete".to_string()));
        assert!(event_names.contains(&"source_redundant_delete".to_string()));
    }

    #[test]
    fn delete_redundant_source_is_not_redundant_once_source_is_already_gone() {
        let conn = db::connection::open_in_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let id = insert_concert(&conn, "Album", &["One"]);
        downloaded_file(dir.path(), "Album");
        db::lifecycle::mark_download_succeeded(&conn, id, "mp4").unwrap();
        db::lifecycle::mark_split_succeeded(&conn, id).unwrap();
        db::split_timestamps::set_tracks_present(&conn, id, &[true]).unwrap();
        db::split_timestamps::set_media_duration(&conn, id, 10.0).unwrap();
        let timestamps = serde_json::to_string(&vec![concert_types::SongTimestamp {
            title: "One".to_string(),
            start_time: 0.0,
            end_time: 10.0,
            duration: 10.0,
        }])
        .unwrap();
        conn.execute(
            "UPDATE concerts SET user_split_timestamps_json = ?1 WHERE id = ?2",
            rusqlite::params![timestamps, id],
        )
        .unwrap();

        assert!(matches!(
            delete_redundant_source(&conn, dir.path(), id).unwrap(),
            DeleteRedundantSourceOutcome::Deleted { .. }
        ));

        // Re-checking now that the source file is gone must fail closed
        // rather than report a second (fictitious) deletion.
        assert_eq!(
            delete_redundant_source(&conn, dir.path(), id).unwrap(),
            DeleteRedundantSourceOutcome::NotRedundant
        );
    }

    #[test]
    fn delete_split_clears_tracks_present_and_split_errors() {
        let conn = db::connection::open_in_memory().unwrap();
        let id = insert_concert(&conn, "Album", &["One"]);
        db::lifecycle::mark_download_succeeded(&conn, id, "mp4").unwrap();
        db::lifecycle::mark_split_succeeded(&conn, id).unwrap();
        db::split_timestamps::set_tracks_present(&conn, id, &[true]).unwrap();
        db::lifecycle::mark_split_failed(&conn, id, "bad split").unwrap();

        assert_eq!(
            delete_split(&conn, id).unwrap(),
            DeleteSplitOutcome::Deleted
        );

        let concert = db::concerts::get_concert(&conn, id).unwrap();
        assert!(concert.split_at.is_none());
        assert!(concert.split_started_at.is_none());
        assert!(concert.tracks_present.is_empty());
        assert!(concert.split_errors.is_empty());
    }

    #[test]
    fn delete_track_clears_split_only_when_last_present_track_is_removed() {
        let conn = db::connection::open_in_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let id = insert_concert(&conn, "Album", &["One", "Two"]);
        track_file(dir.path(), "Album", "One", "mp4");
        track_file(dir.path(), "Album", "Two", "m4a");
        db::lifecycle::mark_split_succeeded(&conn, id).unwrap();
        db::split_timestamps::set_tracks_present(&conn, id, &[true, true]).unwrap();

        let first = delete_track(&conn, dir.path(), id, 0).unwrap();
        assert!(!first.split_cleared);
        let concert = db::concerts::get_concert(&conn, id).unwrap();
        assert!(concert.split_at.is_some());
        assert_eq!(concert.tracks_present, vec![false, true]);

        let second = delete_track(&conn, dir.path(), id, 1).unwrap();
        assert!(second.split_cleared);
        let concert = db::concerts::get_concert(&conn, id).unwrap();
        assert!(concert.split_at.is_none());
        assert!(concert.tracks_present.is_empty());
    }

    #[tokio::test]
    async fn cancel_distinguishes_running_queued_stale_and_absent_jobs() {
        let conn = db::connection::open_in_memory().unwrap();
        let registry = Arc::new(JobRegistry::new());
        let running_id = insert_concert(&conn, "Running", &["One"]);
        let queued_id = insert_concert(&conn, "Queued", &["One"]);
        let stale_id = insert_concert(&conn, "Stale", &["One"]);
        let absent_id = insert_concert(&conn, "Absent", &["One"]);

        db::lifecycle::try_mark_download_started(&conn, running_id).unwrap();
        let (_tx, rx) = oneshot::channel::<()>();
        reserve_running(
            &registry,
            JobKey {
                concert_id: running_id,
                kind: JobKind::Download,
            },
            tokio::spawn(async move {
                let _ = rx.await;
            }),
        );

        registry.add_dependent(
            JobKey {
                concert_id: running_id,
                kind: JobKind::Download,
            },
            JobKey {
                concert_id: queued_id,
                kind: JobKind::Split,
            },
        );

        db::lifecycle::mark_download_succeeded(&conn, stale_id, "mp4").unwrap();
        db::lifecycle::try_mark_split_started(&conn, stale_id).unwrap();

        assert_eq!(
            cancel_job(&conn, &registry, queued_id, JobKind::Split, None).unwrap(),
            CancelJobOutcome::DroppedQueued
        );
        assert_eq!(
            cancel_job(&conn, &registry, running_id, JobKind::Download, None).unwrap(),
            CancelJobOutcome::CancelledRunning
        );
        assert_eq!(
            cancel_job(&conn, &registry, stale_id, JobKind::Split, None).unwrap(),
            CancelJobOutcome::MarkedStaleFailed
        );
        assert_eq!(
            cancel_job(&conn, &registry, absent_id, JobKind::Archive, None).unwrap(),
            CancelJobOutcome::NoSuchActiveJob
        );

        assert!(db::concerts::get_concert(&conn, running_id)
            .unwrap()
            .download_started_at
            .is_none());
        assert!(db::concerts::get_concert(&conn, stale_id)
            .unwrap()
            .split_started_at
            .is_none());
    }

    #[tokio::test]
    async fn cancelling_a_running_download_creates_failed_job_history() {
        // #125 acceptance criterion: user cancellation of an accepted Job
        // Run produces exactly one terminal outcome AND a Failed Job — the
        // legacy Split/Archive path only cleared lifecycle columns.
        let conn = db::connection::open_in_memory().unwrap();
        let registry = Arc::new(JobRegistry::new());
        let id = insert_concert(&conn, "Cancel Me", &["One"]);
        db::lifecycle::try_mark_download_started(&conn, id).unwrap();
        let (_tx, rx) = oneshot::channel::<()>();
        reserve_running(
            &registry,
            JobKey {
                concert_id: id,
                kind: JobKind::Download,
            },
            tokio::spawn(async move {
                let _ = rx.await;
            }),
        );

        assert_eq!(
            cancel_job(&conn, &registry, id, JobKind::Download, None).unwrap(),
            CancelJobOutcome::CancelledRunning
        );

        let concert = db::concerts::get_concert(&conn, id).unwrap();
        assert!(concert.download_started_at.is_none());
        assert_eq!(
            concert.download_errors.last().unwrap().error,
            CANCELLED_BY_USER
        );
        let failed = db::failed_jobs::list_failed_jobs(&conn, 10).unwrap();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].concert_id, id);
        assert_eq!(failed[0].failure_message, CANCELLED_BY_USER);
    }

    #[tokio::test]
    async fn cancelling_a_running_split_creates_failed_job_history() {
        let conn = db::connection::open_in_memory().unwrap();
        let registry = Arc::new(JobRegistry::new());
        let id = insert_concert(&conn, "Cancel Split", &["One"]);
        db::lifecycle::mark_download_succeeded(&conn, id, "mp4").unwrap();
        db::lifecycle::try_mark_split_started(&conn, id).unwrap();
        let (_tx, rx) = oneshot::channel::<()>();
        reserve_running(
            &registry,
            JobKey {
                concert_id: id,
                kind: JobKind::Split,
            },
            tokio::spawn(async move {
                let _ = rx.await;
            }),
        );

        assert_eq!(
            cancel_job(&conn, &registry, id, JobKind::Split, None).unwrap(),
            CancelJobOutcome::CancelledRunning
        );

        let concert = db::concerts::get_concert(&conn, id).unwrap();
        assert!(concert.split_started_at.is_none());
        assert_eq!(
            concert.split_errors.last().unwrap().error,
            CANCELLED_BY_USER
        );
        let failed = db::failed_jobs::list_failed_jobs(&conn, 10).unwrap();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].name, "split");
        assert_eq!(failed[0].failure_message, CANCELLED_BY_USER);
    }

    #[tokio::test]
    async fn cancelling_a_running_archive_creates_failed_job_history() {
        // #127 acceptance criterion: archive cancellation now goes through the
        // same engine as download/split — one terminal outcome AND a Failed
        // Job (the pre-#127 legacy path only cleared lifecycle columns).
        let conn = db::connection::open_in_memory().unwrap();
        let registry = Arc::new(JobRegistry::new());
        let id = insert_concert(&conn, "Cancel Archive", &["One"]);
        db::lifecycle::mark_download_succeeded(&conn, id, "mp4").unwrap();
        db::lifecycle::try_mark_archive_started(&conn, id).unwrap();
        let (_tx, rx) = oneshot::channel::<()>();
        reserve_running(
            &registry,
            JobKey {
                concert_id: id,
                kind: JobKind::Archive,
            },
            tokio::spawn(async move {
                let _ = rx.await;
            }),
        );

        assert_eq!(
            cancel_job(&conn, &registry, id, JobKind::Archive, None).unwrap(),
            CancelJobOutcome::CancelledRunning
        );

        let concert = db::concerts::get_concert(&conn, id).unwrap();
        assert!(concert.archive_started_at.is_none());
        assert!(concert.archived_at.is_none());
        assert_eq!(
            concert.archive_errors.last().unwrap().error,
            CANCELLED_BY_USER
        );
        let failed = db::failed_jobs::list_failed_jobs(&conn, 10).unwrap();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].name, "archive");
        assert_eq!(failed[0].failure_message, CANCELLED_BY_USER);
    }

    #[tokio::test]
    async fn cancelling_a_stale_job_creates_a_consistent_failed_job() {
        let log_root = tempfile::tempdir().unwrap();
        let log_dir = log_root.path().join("log").join("job");
        let conn = db::connection::open_in_memory().unwrap();
        let registry = Arc::new(JobRegistry::new());

        // The stale shape the issue describes: `*_started_at` set, no registry
        // slot. Archive needs no download to be "started".
        let download_id = insert_concert(&conn, "Stale Download", &["One"]);
        db::lifecycle::try_mark_download_started(&conn, download_id).unwrap();
        let split_id = insert_concert(&conn, "Stale Split", &["One"]);
        db::lifecycle::mark_download_succeeded(&conn, split_id, "mp4").unwrap();
        db::lifecycle::try_mark_split_started(&conn, split_id).unwrap();
        let archive_id = insert_concert(&conn, "Stale Archive", &["One"]);
        db::lifecycle::try_mark_archive_started(&conn, archive_id).unwrap();

        for (id, kind, name, error_event) in [
            (download_id, JobKind::Download, "download", "download_error"),
            (split_id, JobKind::Split, "split", "split_error"),
            (archive_id, JobKind::Archive, "archive", "archive_error"),
        ] {
            assert_eq!(
                cancel_job(&conn, &registry, id, kind, Some(&log_dir)).unwrap(),
                CancelJobOutcome::MarkedStaleFailed
            );

            // 1. lifecycle: started cleared, error appended
            let concert = db::concerts::get_concert(&conn, id).unwrap();
            let started = match kind {
                JobKind::Download => concert.download_started_at,
                JobKind::Split => concert.split_started_at,
                JobKind::Archive => concert.archive_started_at,
            };
            assert!(started.is_none(), "{name} started flag must be cleared");
            match kind {
                JobKind::Download => assert_eq!(
                    concert.download_errors.last().unwrap().error,
                    CANCELLED_BY_USER
                ),
                JobKind::Split => assert_eq!(
                    concert.split_errors.last().unwrap().error,
                    CANCELLED_BY_USER
                ),
                JobKind::Archive => assert_eq!(
                    concert.archive_errors.last().unwrap().error,
                    CANCELLED_BY_USER
                ),
            }

            // 2. event history
            let events = crate::events::list_for_concert(&conn, id);
            assert!(
                events.iter().any(|e| e.event == error_event
                    && e.json
                        .as_deref()
                        .is_some_and(|j| j.contains(CANCELLED_BY_USER))),
                "stale cancellation must record {error_event} for concert {id}"
            );

            // 3./4. Jobs page (list_failed_jobs) and the concert's Failed Job
            // history (list_for_concert) are the same rows.
            let mine: Vec<_> = db::failed_jobs::list_failed_jobs(&conn, 100)
                .unwrap()
                .into_iter()
                .filter(|j| j.concert_id == id)
                .collect();
            assert_eq!(mine.len(), 1, "exactly one Failed Job for concert {id}");
            assert_eq!(mine[0].name, name);
            assert_eq!(mine[0].failure_message, CANCELLED_BY_USER);
            assert_eq!(
                db::failed_jobs::list_for_concert(&conn, id).unwrap().len(),
                1
            );

            // 5. the log file the operator asked for
            let path = crate::jobs::job_log_path(&log_dir, mine[0].id);
            let text = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            assert!(text.contains(CANCELLED_BY_USER), "{text}");
            assert!(
                text.contains("No execution output"),
                "the log must say why there is no output: {text}"
            );
            assert!(text.contains(name), "{text}");
            assert!(text.contains(&id.to_string()), "{text}");

            // Cancelling again is an outcome, not a second terminal.
            assert_eq!(
                cancel_job(&conn, &registry, id, kind, Some(&log_dir)).unwrap(),
                CancelJobOutcome::NoSuchActiveJob
            );
            assert_eq!(
                db::failed_jobs::list_for_concert(&conn, id).unwrap().len(),
                1
            );
        }
    }

    #[tokio::test]
    async fn cancelling_a_reserved_but_not_accepted_run_writes_nothing() {
        let log_root = tempfile::tempdir().unwrap();
        let conn = db::connection::open_in_memory().unwrap();
        let registry = Arc::new(JobRegistry::new());
        let id = insert_concert(&conn, "Reserved Not Accepted", &["One"]);
        db::lifecycle::mark_download_succeeded(&conn, id, "mp4").unwrap();

        let key = JobKey {
            concert_id: id,
            kind: JobKind::Split,
        };
        // The admission window: a slot is reserved (handle None), then the
        // started flag is persisted before the run task is activated.
        let (reservation, _signal) = registry.try_reserve(key.clone()).unwrap();
        db::lifecycle::try_mark_split_started(&conn, id).unwrap();

        assert_eq!(
            cancel_job(&conn, &registry, id, JobKind::Split, Some(log_root.path())).unwrap(),
            CancelJobOutcome::NoSuchActiveJob
        );

        // Nothing was written: no error-column change, no row, no log.
        let concert = db::concerts::get_concert(&conn, id).unwrap();
        assert!(concert.split_started_at.is_some(), "started flag untouched");
        assert!(concert.split_errors.is_empty(), "no spurious *_error");
        assert!(db::failed_jobs::list_failed_jobs(&conn, 10)
            .unwrap()
            .is_empty());
        assert_eq!(std::fs::read_dir(log_root.path()).unwrap().count(), 0);

        drop(reservation); // release the reserved slot the test still holds
    }

    #[tokio::test]
    async fn cancelling_a_reserved_upstream_with_queued_dependents_drops_them() {
        let log_root = tempfile::tempdir().unwrap();
        let conn = db::connection::open_in_memory().unwrap();
        let registry = Arc::new(JobRegistry::new());
        let id = insert_concert(&conn, "Reserved Upstream", &["One"]);
        db::lifecycle::try_mark_download_started(&conn, id).unwrap();

        let download_key = JobKey {
            concert_id: id,
            kind: JobKind::Download,
        };
        let split_key = JobKey {
            concert_id: id,
            kind: JobKind::Split,
        };
        // The admission window: a slot is reserved (handle None), then the
        // started flag is persisted before the run task is activated. A split
        // is queued behind the reserved download, as `prepare` does.
        let (reservation, _signal) = registry.try_reserve(download_key.clone()).unwrap();
        registry.add_dependent(download_key.clone(), split_key.clone());

        assert_eq!(
            cancel_job(
                &conn,
                &registry,
                id,
                JobKind::Download,
                Some(log_root.path())
            )
            .unwrap(),
            CancelJobOutcome::DroppedQueued
        );

        // The queued dependent edge is gone, and nothing else was written.
        assert!(!registry.has_dependent(&download_key, &split_key));
        let concert = db::concerts::get_concert(&conn, id).unwrap();
        assert!(
            concert.download_started_at.is_some(),
            "started flag untouched"
        );
        assert!(concert.download_errors.is_empty(), "no spurious *_error");
        let events = crate::events::list_for_concert(&conn, id);
        assert!(
            !events.iter().any(|e| e.event == "download_error"),
            "no spurious download_error event"
        );
        assert!(db::failed_jobs::list_failed_jobs(&conn, 10)
            .unwrap()
            .is_empty());
        assert_eq!(std::fs::read_dir(log_root.path()).unwrap().count(), 0);

        drop(reservation); // release the reserved slot the test still holds
    }

    #[tokio::test]
    async fn stale_cancellation_persistence_failure_writes_no_failed_job_or_log() {
        let dir = tempfile::tempdir().unwrap();
        let conn = db::connection::open_in_memory().unwrap();
        let registry = Arc::new(JobRegistry::new());
        let id = insert_concert(&conn, "Stale Persistence Failure", &["One"]);
        db::lifecycle::mark_download_succeeded(&conn, id, "mp4").unwrap();
        db::lifecycle::try_mark_split_started(&conn, id).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER reject_split_error_event_stale
             BEFORE INSERT ON events
             WHEN NEW.event = 'split_error'
             BEGIN SELECT RAISE(ABORT, 'reject split error event'); END;",
        )
        .unwrap();

        let error = cancel_job(&conn, &registry, id, JobKind::Split, Some(dir.path())).unwrap_err();

        assert!(error
            .to_string()
            .contains("Failed to commit cancelled terminal"));
        assert!(
            db::concerts::get_concert(&conn, id)
                .unwrap()
                .split_started_at
                .is_some(),
            "the transaction rolled back, so started_at must survive"
        );
        assert!(db::failed_jobs::list_failed_jobs(&conn, 10)
            .unwrap()
            .is_empty());
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            0,
            "no orphan <id>.log may exist for a rolled-back Failed Job"
        );
    }

    #[tokio::test]
    async fn cancelling_a_running_split_writes_a_cancellation_log() {
        let log_root = tempfile::tempdir().unwrap();
        let log_dir = log_root.path().join("log").join("job");
        let conn = db::connection::open_in_memory().unwrap();
        let registry = Arc::new(JobRegistry::new());
        let id = insert_concert(&conn, "Cancel Split Log", &["One"]);
        db::lifecycle::mark_download_succeeded(&conn, id, "mp4").unwrap();
        db::lifecycle::try_mark_split_started(&conn, id).unwrap();
        let (_tx, rx) = oneshot::channel::<()>();
        reserve_running(
            &registry,
            JobKey {
                concert_id: id,
                kind: JobKind::Split,
            },
            tokio::spawn(async move {
                let _ = rx.await;
            }),
        );

        assert_eq!(
            cancel_job(&conn, &registry, id, JobKind::Split, Some(&log_dir)).unwrap(),
            CancelJobOutcome::CancelledRunning
        );

        let failed = db::failed_jobs::list_failed_jobs(&conn, 10).unwrap();
        assert_eq!(failed.len(), 1);
        let text = std::fs::read_to_string(crate::jobs::job_log_path(&log_dir, failed[0].id))
            .unwrap_or_else(|e| panic!("{}: {e}", log_dir.display()));
        assert!(text.contains(CANCELLED_BY_USER), "{text}");
        assert!(
            text.contains("aborted the run before it persisted"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn split_cancellation_reports_terminal_persistence_failure() {
        let conn = db::connection::open_in_memory().unwrap();
        let registry = Arc::new(JobRegistry::new());
        let id = insert_concert(&conn, "Cancel Persistence Failure", &["One"]);
        db::lifecycle::mark_download_succeeded(&conn, id, "mp4").unwrap();
        db::lifecycle::try_mark_split_started(&conn, id).unwrap();
        let (_tx, rx) = oneshot::channel::<()>();
        let key = JobKey {
            concert_id: id,
            kind: JobKind::Split,
        };
        reserve_running(
            &registry,
            key.clone(),
            tokio::spawn(async move {
                let _ = rx.await;
            }),
        );
        conn.execute_batch(
            "CREATE TRIGGER reject_split_error_event
             BEFORE INSERT ON events
             WHEN NEW.event = 'split_error'
             BEGIN SELECT RAISE(ABORT, 'reject split error event'); END;",
        )
        .unwrap();

        let error = cancel_job(&conn, &registry, id, JobKind::Split, None).unwrap_err();

        assert!(error
            .to_string()
            .contains("Failed to commit cancelled terminal"));
        assert!(
            !registry.is_running(&key),
            "failed persistence must not leak the slot"
        );
        assert!(db::failed_jobs::list_failed_jobs(&conn, 10)
            .unwrap()
            .is_empty());
        assert!(db::concerts::get_concert(&conn, id)
            .unwrap()
            .split_started_at
            .is_some());
    }

    #[test]
    fn restart_recovery_marks_stale_download_split_and_archive_jobs_failed() {
        let conn = db::connection::open_in_memory().unwrap();
        let download_id = insert_concert(&conn, "Download", &["One"]);
        let split_id = insert_concert(&conn, "Split", &["One"]);
        let archive_id = insert_concert(&conn, "Archive", &["One"]);

        db::lifecycle::try_mark_download_started(&conn, download_id).unwrap();
        db::lifecycle::mark_download_succeeded(&conn, split_id, "mp4").unwrap();
        db::lifecycle::try_mark_split_started(&conn, split_id).unwrap();
        db::lifecycle::try_mark_archive_started(&conn, archive_id).unwrap();

        let counts = fail_in_progress_jobs(&conn, RecoveryReason::Restarted, None).unwrap();

        assert_eq!(
            counts,
            InProgressFailureCount {
                downloads: 1,
                splits: 1,
                archives: 1
            }
        );
        assert_eq!(
            db::concerts::get_concert(&conn, download_id)
                .unwrap()
                .download_errors[0]
                .error,
            "server restarted"
        );
        assert_eq!(
            db::concerts::get_concert(&conn, split_id)
                .unwrap()
                .split_errors[0]
                .error,
            "server restarted"
        );
        assert_eq!(
            db::concerts::get_concert(&conn, archive_id)
                .unwrap()
                .archive_errors[0]
                .error,
            "server restarted"
        );

        // #127: recovery must also produce transactional Failed Job history,
        // not just the lifecycle error column — one row per kind.
        let failed = db::failed_jobs::list_failed_jobs(&conn, 10).unwrap();
        assert_eq!(failed.len(), 3);
        for id in [download_id, split_id, archive_id] {
            let matching: Vec<_> = failed.iter().filter(|j| j.concert_id == id).collect();
            assert_eq!(matching.len(), 1, "exactly one Failed Job for concert {id}");
            assert_eq!(matching[0].failure_message, "server restarted");
        }
        assert_eq!(
            failed
                .iter()
                .find(|j| j.concert_id == download_id)
                .unwrap()
                .name,
            "download"
        );
        assert_eq!(
            failed
                .iter()
                .find(|j| j.concert_id == split_id)
                .unwrap()
                .name,
            "split"
        );
        assert_eq!(
            failed
                .iter()
                .find(|j| j.concert_id == archive_id)
                .unwrap()
                .name,
            "archive"
        );
    }

    #[test]
    fn restart_recovery_writes_a_log_for_every_kind() {
        // The Jobs page links every Failed Job to `/jobs/{id}/log`, so each
        // recovered kind must get its synthesized log — not just a row.
        let log_root = tempfile::tempdir().unwrap();
        let log_dir = log_root.path().join("log").join("job");
        let conn = db::connection::open_in_memory().unwrap();
        let download_id = insert_concert(&conn, "Download Log", &["One"]);
        let split_id = insert_concert(&conn, "Split Log", &["One"]);
        let archive_id = insert_concert(&conn, "Archive Log", &["One"]);

        db::lifecycle::try_mark_download_started(&conn, download_id).unwrap();
        db::lifecycle::mark_download_succeeded(&conn, split_id, "mp4").unwrap();
        db::lifecycle::try_mark_split_started(&conn, split_id).unwrap();
        db::lifecycle::try_mark_archive_started(&conn, archive_id).unwrap();

        fail_in_progress_jobs(&conn, RecoveryReason::Restarted, Some(&log_dir)).unwrap();

        let failed = db::failed_jobs::list_failed_jobs(&conn, 10).unwrap();
        assert_eq!(failed.len(), 3);
        for (id, name) in [
            (download_id, "download"),
            (split_id, "split"),
            (archive_id, "archive"),
        ] {
            let job = failed
                .iter()
                .find(|j| j.concert_id == id && j.name == name)
                .unwrap_or_else(|| panic!("no {name} Failed Job for concert {id}"));
            let path = crate::jobs::job_log_path(&log_dir, job.id);
            let text = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            assert!(text.contains("server restarted"), "{text}");
            assert!(
                text.contains("No execution output"),
                "the log must say why there is no output: {text}"
            );
            assert!(
                text.contains("orphaned temp file in this Job Run's log directory"),
                "{text}"
            );
            assert!(text.contains(name), "{text}");
            assert!(text.contains(&id.to_string()), "{text}");
        }
    }

    #[test]
    fn shutdown_recovery_log_explains_the_aborted_output() {
        // A startup recovery leaves the interrupted run's temp file behind, so
        // its log points at that orphan. Shutdown aborted the run task first,
        // which dropped the NamedTempFile, so its log must not claim an orphan
        // exists. Both record the reason that caused the failure.
        let log_root = tempfile::tempdir().unwrap();
        let log_dir = log_root.path().join("log").join("job");
        let conn = db::connection::open_in_memory().unwrap();
        let id = insert_concert(&conn, "Shutdown Log", &["One"]);
        db::lifecycle::try_mark_download_started(&conn, id).unwrap();

        fail_in_progress_jobs(&conn, RecoveryReason::Shutdown, Some(&log_dir)).unwrap();

        let failed = db::failed_jobs::list_failed_jobs(&conn, 10).unwrap();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].failure_message, "server shutdown");
        let path = crate::jobs::job_log_path(&log_dir, failed[0].id);
        let text =
            std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        assert!(text.contains("server shutdown"), "{text}");
        assert!(
            text.contains("shutdown aborted the run before it persisted"),
            "{text}"
        );
        assert!(!text.contains("orphaned"), "{text}");
    }

    #[test]
    fn recovery_is_transactional_per_kind() {
        // An event-insert failure for one stale kind rolls back that kind's
        // lifecycle/Failed-Job writes without touching the others — and the
        // log is written only after the commit, so no orphan log survives.
        let log_root = tempfile::tempdir().unwrap();
        let log_dir = log_root.path().join("log").join("job");
        let conn = db::connection::open_in_memory().unwrap();
        let download_id = insert_concert(&conn, "Download Tx", &["One"]);
        let split_id = insert_concert(&conn, "Split Tx", &["One"]);

        db::lifecycle::try_mark_download_started(&conn, download_id).unwrap();
        db::lifecycle::mark_download_succeeded(&conn, split_id, "mp4").unwrap();
        db::lifecycle::try_mark_split_started(&conn, split_id).unwrap();

        conn.execute_batch(
            "CREATE TRIGGER reject_split_error_event_recovery
             BEFORE INSERT ON events
             WHEN NEW.event = 'split_error'
             BEGIN SELECT RAISE(ABORT, 'reject split error event'); END;",
        )
        .unwrap();

        let error =
            fail_in_progress_jobs(&conn, RecoveryReason::Restarted, Some(&log_dir)).unwrap_err();
        assert!(
            error.to_string().contains("split_error"),
            "expected the rejected split_error event in the error chain, got: {error:#}"
        );

        // The split row's terminal write must have rolled back entirely...
        let split_concert = db::concerts::get_concert(&conn, split_id).unwrap();
        assert!(
            split_concert.split_started_at.is_some(),
            "split_started_at must survive the rolled-back transaction"
        );
        assert!(split_concert.split_errors.is_empty());
        assert!(db::failed_jobs::list_failed_jobs(&conn, 10)
            .unwrap()
            .iter()
            .all(|j| j.concert_id != split_id));

        // ...but this test only exercises the split failure path directly:
        // recovery processes download before split, so the download row (which
        // has no trigger) committed successfully before the split failure was
        // hit.
        let download_concert = db::concerts::get_concert(&conn, download_id).unwrap();
        assert!(download_concert.download_started_at.is_none());
        assert_eq!(download_concert.download_errors.len(), 1);
        let download_failed: Vec<_> = db::failed_jobs::list_failed_jobs(&conn, 10)
            .unwrap()
            .into_iter()
            .filter(|j| j.concert_id == download_id)
            .collect();
        assert_eq!(download_failed.len(), 1);

        // The split's rolled-back Failed Job left no log behind; the committed
        // download's log is the only file in the directory.
        let mut logs: Vec<_> = std::fs::read_dir(&log_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        logs.sort();
        let expected = std::ffi::OsString::from(format!("{}.log", download_failed[0].id));
        assert_eq!(
            logs,
            vec![expected],
            "only the committed recovery row may have a log"
        );
    }

    #[test]
    fn recovery_does_not_re_fail_an_already_committed_success() {
        // *_started_at is the sole recovery coordination signal (see
        // `run::recover_failed`'s doc comment): a row whose *_started_at is
        // already cleared because the run committed success must not be
        // touched, even if recovery runs concurrently with that commit.
        let conn = db::connection::open_in_memory().unwrap();
        let id = insert_concert(&conn, "Already Archived", &["One"]);
        db::lifecycle::try_mark_download_started(&conn, id).unwrap();
        db::lifecycle::mark_download_succeeded(&conn, id, "mp4").unwrap();
        db::lifecycle::try_mark_archive_started(&conn, id).unwrap();
        db::lifecycle::mark_archive_succeeded(&conn, id).unwrap();

        let counts = fail_in_progress_jobs(&conn, RecoveryReason::Restarted, None).unwrap();

        assert_eq!(
            counts,
            InProgressFailureCount {
                downloads: 0,
                splits: 0,
                archives: 0
            }
        );
        let concert = db::concerts::get_concert(&conn, id).unwrap();
        assert!(concert.archived_at.is_some(), "success must be preserved");
        assert!(concert.archive_errors.is_empty());
        assert!(db::failed_jobs::list_failed_jobs(&conn, 10)
            .unwrap()
            .is_empty());
    }
}
