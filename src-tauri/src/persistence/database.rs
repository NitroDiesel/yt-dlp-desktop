use std::{collections::HashMap, path::Path, str::FromStr};

use chrono::Utc;
use sqlx::{
    Row, SqlitePool,
    sqlite::{SqliteConnectOptions, SqlitePoolOptions},
};

use crate::{
    domain::{AppSettings, DownloadJob, JobStatus, RemovalOutcome, RemovalResult},
    error::{AppError, AppResult},
};

#[derive(Clone)]
pub struct Database {
    pool: SqlitePool,
}

impl Database {
    pub async fn connect(path: &Path) -> AppResult<Self> {
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let options =
            SqliteConnectOptions::from_str(&format!("sqlite://{}", path.to_string_lossy()))?
                .create_if_missing(true)
                .foreign_keys(true)
                .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
                .busy_timeout(std::time::Duration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(options)
            .await?;
        sqlx::migrate!("./migrations")
            .run(&pool)
            .await
            .map_err(|e| AppError::Database(e.into()))?;
        Ok(Self { pool })
    }

    /// Saved settings. A value this version can't read, for example after a
    /// downgrade, is kept aside in `app_state` and the defaults are used, so the
    /// app still opens.
    pub async fn settings(&self) -> AppResult<AppSettings> {
        let value =
            sqlx::query_scalar::<_, String>("SELECT value_json FROM settings WHERE singleton = 1")
                .fetch_optional(&self.pool)
                .await?;
        let Some(value) = value else {
            return Ok(AppSettings::default());
        };
        match serde_json::from_str(&value) {
            Ok(settings) => Ok(settings),
            Err(error) => {
                eprintln!("Saved settings are unreadable, so defaults are used: {error}");
                self.set_state("unreadable_settings", &value).await?;
                Ok(AppSettings::default())
            }
        }
    }

    /// Small app-wide values that are not user settings, such as the paused queue.
    pub async fn state(&self, key: &str) -> AppResult<Option<String>> {
        Ok(
            sqlx::query_scalar::<_, String>("SELECT value FROM app_state WHERE key=?")
                .bind(key)
                .fetch_optional(&self.pool)
                .await?,
        )
    }

    pub async fn set_state(&self, key: &str, value: &str) -> AppResult<()> {
        sqlx::query("INSERT INTO app_state(key,value) VALUES(?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value")
            .bind(key)
            .bind(value)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn save_settings(&self, settings: &AppSettings) -> AppResult<()> {
        let value = serde_json::to_string(settings)?;
        sqlx::query("INSERT INTO settings(singleton,value_json,schema_version,updated_at) VALUES(1,?,1,?) ON CONFLICT(singleton) DO UPDATE SET value_json=excluded.value_json,updated_at=excluded.updated_at")
            .bind(value).bind(Utc::now().to_rfc3339()).execute(&self.pool).await?;
        Ok(())
    }

    pub async fn recover_interrupted(&self) -> AppResult<()> {
        sqlx::query("UPDATE jobs SET status='interrupted', error_category='interrupted', error_message='The app closed before this job finished', finished_at=?, revision=revision+1 WHERE status IN ('analyzing','downloading','post_processing')")
            .bind(Utc::now().to_rfc3339()).execute(&self.pool).await?;
        Ok(())
    }

    /// Startup housekeeping: deletes downloads that are in neither list (older
    /// versions only hid them) and renumbers the queue so every entry has its own
    /// position.
    pub async fn tidy(&self) -> AppResult<()> {
        let mut transaction = self.pool.begin().await?;
        sqlx::query(DELETE_UNLISTED)
            .execute(&mut *transaction)
            .await?;
        sqlx::query("UPDATE jobs SET queue_position=(SELECT ordered.position FROM (SELECT id, ROW_NUMBER() OVER (ORDER BY queue_position, created_at) - 1 AS position FROM jobs WHERE in_queue=1) AS ordered WHERE ordered.id=jobs.id) WHERE in_queue=1")
            .execute(&mut *transaction)
            .await?;
        transaction.commit().await?;
        Ok(())
    }

    /// Adds a download to the queue: before every other entry when `first`,
    /// otherwise after them. The position is chosen inside the insert, so two
    /// downloads never share one.
    pub async fn insert_job(&self, job: &DownloadJob, first: bool) -> AppResult<()> {
        let sql = if first { INSERT_FIRST } else { INSERT_LAST };
        sqlx::query(sql)
            .bind(&job.id)
            .bind(serde_json::to_string(&job.request)?)
            .bind(&job.title)
            .bind(job.status.as_str())
            .bind(serde_json::to_string(&job.progress)?)
            .bind(&job.created_at)
            .bind(&job.started_at)
            .bind(&job.finished_at)
            .bind(&job.output_path)
            .bind(&job.error_category)
            .bind(&job.error_message)
            .bind(serde_json::to_string(&job.diagnostics)?)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// The next queued downloads in queue order, at most `limit`.
    pub async fn next_queued(&self, limit: usize) -> AppResult<Vec<DownloadJob>> {
        let rows = sqlx::query("SELECT * FROM jobs WHERE status='queued' AND in_queue=1 ORDER BY queue_position, created_at LIMIT ?")
            .bind(limit as i64)
            .fetch_all(&self.pool)
            .await?;
        Ok(readable_jobs(&rows))
    }

    /// Marks a queued download as started. False when it is no longer queued.
    pub async fn claim(&self, id: &str, started_at: &str) -> AppResult<bool> {
        let result = sqlx::query("UPDATE jobs SET status='downloading', started_at=?, revision=revision+1 WHERE id=? AND status='queued' AND in_queue=1")
            .bind(started_at)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Whether a listed download other than `id` records `path` as its file.
    pub async fn output_shared(&self, id: &str, path: &str) -> AppResult<bool> {
        let count = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM jobs WHERE id<>? AND output_path=? AND (in_queue=1 OR EXISTS (SELECT 1 FROM history WHERE history.job_id=jobs.id))")
            .bind(id)
            .bind(path)
            .fetch_one(&self.pool)
            .await?;
        Ok(count > 0)
    }

    pub async fn update_job(&self, job: &DownloadJob) -> AppResult<()> {
        let mut transaction = self.pool.begin().await?;
        sqlx::query("UPDATE jobs SET title=?,status=?,progress_json=?,started_at=?,finished_at=?,output_path=?,error_category=?,error_message=?,diagnostics_json=?,revision=revision+1 WHERE id=?")
            .bind(&job.title).bind(job.status.as_str()).bind(serde_json::to_string(&job.progress)?).bind(&job.started_at).bind(&job.finished_at)
            .bind(&job.output_path).bind(&job.error_category).bind(&job.error_message).bind(serde_json::to_string(&job.diagnostics)?).bind(&job.id)
            .execute(&mut *transaction).await?;
        if matches!(
            job.status,
            JobStatus::Completed | JobStatus::Failed | JobStatus::Cancelled
        ) {
            sqlx::query("INSERT INTO history(job_id,finished_at) VALUES(?,?) ON CONFLICT(job_id) DO UPDATE SET finished_at=excluded.finished_at")
                .bind(&job.id).bind(job.finished_at.as_deref().unwrap_or(&job.created_at)).execute(&mut *transaction).await?;
        }
        transaction.commit().await?;
        Ok(())
    }

    pub async fn queue(&self) -> AppResult<Vec<DownloadJob>> {
        self.load_jobs("SELECT * FROM jobs WHERE in_queue=1 ORDER BY queue_position, created_at")
            .await
    }

    pub async fn history(&self) -> AppResult<Vec<DownloadJob>> {
        self.load_jobs("SELECT jobs.* FROM jobs JOIN history ON history.job_id=jobs.id ORDER BY history.finished_at DESC").await
    }

    async fn load_jobs(&self, sql: &'static str) -> AppResult<Vec<DownloadJob>> {
        let rows = sqlx::query(sql).fetch_all(&self.pool).await?;
        Ok(readable_jobs(&rows))
    }

    pub async fn job(&self, id: &str) -> AppResult<DownloadJob> {
        let row = sqlx::query("SELECT * FROM jobs WHERE id=?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?
            .ok_or(AppError::NotFound)?;
        job_from_row(&row)
    }

    /// Takes a download off the queue list unless it is running. Returns false
    /// when nothing matched. A download left in neither list is deleted.
    pub async fn hide_job(&self, id: &str) -> AppResult<bool> {
        let mut transaction = self.pool.begin().await?;
        let result = sqlx::query("UPDATE jobs SET in_queue=0 WHERE id=? AND status NOT IN ('analyzing','downloading','post_processing')")
            .bind(id)
            .execute(&mut *transaction)
            .await?;
        sqlx::query(DELETE_UNLISTED)
            .execute(&mut *transaction)
            .await?;
        transaction.commit().await?;
        Ok(result.rows_affected() > 0)
    }

    /// Removes completed records from the downloads list. Media files are untouched;
    /// failed, cancelled, and interrupted records stay so they can be retried.
    pub async fn clear_completed(&self) -> AppResult<()> {
        let mut transaction = self.pool.begin().await?;
        sqlx::query(
            "DELETE FROM history WHERE job_id IN (SELECT id FROM jobs WHERE status='completed')",
        )
        .execute(&mut *transaction)
        .await?;
        sqlx::query("UPDATE jobs SET in_queue=0 WHERE status='completed'")
            .execute(&mut *transaction)
            .await?;
        sqlx::query(DELETE_UNLISTED)
            .execute(&mut *transaction)
            .await?;
        transaction.commit().await?;
        Ok(())
    }

    /// Takes a download off the history list; one left in neither list is deleted.
    pub async fn remove_history(&self, id: &str) -> AppResult<()> {
        let mut transaction = self.pool.begin().await?;
        sqlx::query("DELETE FROM history WHERE job_id=?")
            .bind(id)
            .execute(&mut *transaction)
            .await?;
        sqlx::query(DELETE_UNLISTED)
            .execute(&mut *transaction)
            .await?;
        transaction.commit().await?;
        Ok(())
    }

    /// Takes completed and waiting downloads off every list in one transaction, so
    /// either all of them go or none do. Running and stopped ones stay. Every
    /// requested ID gets an outcome, read back from the database.
    pub async fn remove_unstopped(&self, ids: &[String]) -> AppResult<Vec<RemovalResult>> {
        if ids.len() > MAX_REMOVAL_BATCH {
            return Err(AppError::Validation(format!(
                "At most {MAX_REMOVAL_BATCH} downloads can be removed at once"
            )));
        }
        let selected = serde_json::to_string(ids)?;
        // Takes the write lock first, so no status can change before the delete.
        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        // History entries go with their job (ON DELETE CASCADE).
        let removed = sqlx::query_scalar::<_, String>("DELETE FROM jobs WHERE id IN (SELECT value FROM json_each(?)) AND status IN ('completed','queued') RETURNING id")
            .bind(&selected)
            .fetch_all(&mut *transaction)
            .await?;
        let left = sqlx::query_as::<_, (String, String)>(
            "SELECT id, status FROM jobs WHERE id IN (SELECT value FROM json_each(?))",
        )
        .bind(&selected)
        .fetch_all(&mut *transaction)
        .await?;
        transaction.commit().await?;

        let mut outcomes: HashMap<String, RemovalOutcome> = removed
            .into_iter()
            .map(|id| (id, RemovalOutcome::Removed))
            .collect();
        outcomes.extend(left.into_iter().map(|(id, status)| {
            let outcome = match status.as_str() {
                "analyzing" | "downloading" | "post_processing" => RemovalOutcome::Running,
                _ => RemovalOutcome::Kept,
            };
            (id, outcome)
        }));
        Ok(ids
            .iter()
            .map(|id| RemovalResult {
                job_id: id.clone(),
                outcome: outcomes.get(id).copied().unwrap_or(RemovalOutcome::Missing),
            })
            .collect())
    }

    /// Swaps a queued download with its queued neighbour, in one transaction.
    pub async fn reorder(&self, id: &str, direction: &str) -> AppResult<()> {
        let mut transaction = self.pool.begin().await?;
        let current = sqlx::query(
            "SELECT queue_position FROM jobs WHERE id=? AND status='queued' AND in_queue=1",
        )
        .bind(id)
        .fetch_optional(&mut *transaction)
        .await?;
        let Some(current) = current else {
            return Ok(());
        };
        let current_pos: i64 = current.get("queue_position");
        let neighbor = if direction == "up" {
            sqlx::query("SELECT id,queue_position FROM jobs WHERE status='queued' AND in_queue=1 AND queue_position < ? ORDER BY queue_position DESC LIMIT 1").bind(current_pos).fetch_optional(&mut *transaction).await?
        } else {
            sqlx::query("SELECT id,queue_position FROM jobs WHERE status='queued' AND in_queue=1 AND queue_position > ? ORDER BY queue_position ASC LIMIT 1").bind(current_pos).fetch_optional(&mut *transaction).await?
        };
        if let Some(neighbor) = neighbor {
            let neighbor_id: String = neighbor.get("id");
            let neighbor_pos: i64 = neighbor.get("queue_position");
            sqlx::query("UPDATE jobs SET queue_position=? WHERE id=?")
                .bind(neighbor_pos)
                .bind(id)
                .execute(&mut *transaction)
                .await?;
            sqlx::query("UPDATE jobs SET queue_position=? WHERE id=?")
                .bind(current_pos)
                .bind(neighbor_id)
                .execute(&mut *transaction)
                .await?;
        }
        transaction.commit().await?;
        Ok(())
    }
}

/// Keeps each transaction, and the wait it causes for other writes, short.
const MAX_REMOVAL_BATCH: usize = 500;

/// Downloads in neither the queue list nor history. Running downloads are always
/// listed, so deleting these never touches active work.
const DELETE_UNLISTED: &str = "DELETE FROM jobs WHERE in_queue=0 AND NOT EXISTS (SELECT 1 FROM history WHERE history.job_id=jobs.id)";

const INSERT_FIRST: &str = concat!(
    "INSERT INTO jobs(id,request_json,title,status,progress_json,created_at,started_at,finished_at,output_path,error_category,error_message,diagnostics_json,queue_position,in_queue) ",
    "VALUES(?,?,?,?,?,?,?,?,?,?,?,?,(SELECT COALESCE(MIN(queue_position), 1) - 1 FROM jobs WHERE in_queue=1),1)"
);
const INSERT_LAST: &str = concat!(
    "INSERT INTO jobs(id,request_json,title,status,progress_json,created_at,started_at,finished_at,output_path,error_category,error_message,diagnostics_json,queue_position,in_queue) ",
    "VALUES(?,?,?,?,?,?,?,?,?,?,?,?,(SELECT COALESCE(MAX(queue_position), -1) + 1 FROM jobs WHERE in_queue=1),1)"
);

/// Rows this version can read. One unreadable record, for example after a
/// downgrade, is skipped instead of keeping the app from opening.
fn readable_jobs(rows: &[sqlx::sqlite::SqliteRow]) -> Vec<DownloadJob> {
    rows.iter()
        .filter_map(|row| {
            job_from_row(row)
                .map_err(|error| eprintln!("Skipping an unreadable download record: {error}"))
                .ok()
        })
        .collect()
}

fn job_from_row(row: &sqlx::sqlite::SqliteRow) -> AppResult<DownloadJob> {
    let status = match row.get::<String, _>("status").as_str() {
        "queued" => JobStatus::Queued,
        "analyzing" => JobStatus::Analyzing,
        "downloading" => JobStatus::Downloading,
        "post_processing" => JobStatus::PostProcessing,
        "completed" => JobStatus::Completed,
        "failed" => JobStatus::Failed,
        "cancelled" => JobStatus::Cancelled,
        "interrupted" => JobStatus::Interrupted,
        other => {
            return Err(AppError::Parse(format!(
                "Unknown stored job state: {other}"
            )));
        }
    };
    Ok(DownloadJob {
        id: row.get("id"),
        request: serde_json::from_str(&row.get::<String, _>("request_json"))?,
        title: row.get("title"),
        status,
        progress: serde_json::from_str(&row.get::<String, _>("progress_json"))?,
        created_at: row.get("created_at"),
        started_at: row.get("started_at"),
        finished_at: row.get("finished_at"),
        output_path: row.get("output_path"),
        error_category: row.get("error_category"),
        error_message: row.get("error_message"),
        diagnostics: serde_json::from_str(&row.get::<String, _>("diagnostics_json"))?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{
        AudioFormat, AudioQuality, DownloadOptions, DownloadProgress, DownloadRequest, MediaMode,
    };

    fn job(status: JobStatus) -> DownloadJob {
        DownloadJob {
            id: "job-1".into(),
            request: DownloadRequest {
                url: "https://example.com/video".into(),
                destination: if cfg!(windows) {
                    r"C:\Downloads".into()
                } else {
                    "/tmp".into()
                },
                filename_template: "%(title)s.%(ext)s".into(),
                thumbnail: None,
                is_playlist: false,
                options: DownloadOptions {
                    mode: MediaMode::Video,
                    quality: "best".into(),
                    audio_format: AudioFormat::Best,
                    audio_quality: AudioQuality::Best,
                    subtitle_languages: vec![],
                    write_subtitles: false,
                    write_automatic_subtitles: false,
                    embed_subtitles: false,
                    embed_metadata: true,
                    embed_thumbnail: false,
                    playlist_items: None,
                    custom_format: None,
                    custom_arguments: vec![],
                    clip: None,
                    video_conversion: None,
                    ..crate::domain::DownloadOptions::default()
                },
            },
            title: Some("Test".into()),
            status,
            progress: DownloadProgress::default(),
            created_at: Utc::now().to_rfc3339(),
            started_at: None,
            finished_at: None,
            output_path: None,
            error_category: None,
            error_message: None,
            diagnostics: vec![],
        }
    }

    #[tokio::test]
    async fn migrations_and_restart_recovery_preserve_jobs() {
        let directory = tempfile::tempdir().unwrap();
        let db = Database::connect(&directory.path().join("test.sqlite3"))
            .await
            .unwrap();
        db.insert_job(&job(JobStatus::Downloading), false)
            .await
            .unwrap();
        db.recover_interrupted().await.unwrap();
        let restored = db.job("job-1").await.unwrap();
        assert_eq!(restored.status, JobStatus::Interrupted);
    }

    #[tokio::test]
    async fn clearing_completed_keeps_records_that_can_be_retried() {
        let directory = tempfile::tempdir().unwrap();
        let db = Database::connect(&directory.path().join("test.sqlite3"))
            .await
            .unwrap();
        let mut completed = job(JobStatus::Completed);
        completed.finished_at = Some(Utc::now().to_rfc3339());
        db.insert_job(&completed, false).await.unwrap();
        db.update_job(&completed).await.unwrap();
        let mut failed = job(JobStatus::Failed);
        failed.id = "job-2".into();
        failed.finished_at = Some(Utc::now().to_rfc3339());
        db.insert_job(&failed, false).await.unwrap();
        db.update_job(&failed).await.unwrap();

        db.clear_completed().await.unwrap();

        let queue = db.queue().await.unwrap();
        let history = db.history().await.unwrap();
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].id, "job-2");
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].id, "job-2");
    }

    #[tokio::test]
    async fn last_download_directory_survives_a_database_reconnect() {
        let directory = tempfile::tempdir().unwrap();
        let database_path = directory.path().join("test.sqlite3");
        let db = Database::connect(&database_path).await.unwrap();
        let recent = if cfg!(windows) {
            r"D:\Saved videos"
        } else {
            "/media/saved-videos"
        };
        let settings = AppSettings {
            last_download_directory: Some(recent.into()),
            ..AppSettings::default()
        };
        db.save_settings(&settings).await.unwrap();
        drop(db);

        let reopened = Database::connect(&database_path).await.unwrap();
        let restored = reopened.settings().await.unwrap();
        assert_eq!(restored.last_download_directory.as_deref(), Some(recent));
    }

    async fn open() -> (tempfile::TempDir, Database) {
        let directory = tempfile::tempdir().unwrap();
        let db = Database::connect(&directory.path().join("test.sqlite3"))
            .await
            .unwrap();
        (directory, db)
    }

    fn queued(id: &str) -> DownloadJob {
        DownloadJob {
            id: id.into(),
            ..job(JobStatus::Queued)
        }
    }

    fn ids(jobs: &[DownloadJob]) -> Vec<&str> {
        jobs.iter().map(|job| job.id.as_str()).collect()
    }

    #[tokio::test]
    async fn start_now_goes_first_and_every_position_is_unique() {
        let (_directory, db) = open().await;
        db.insert_job(&queued("a"), false).await.unwrap();
        db.insert_job(&queued("b"), false).await.unwrap();
        db.insert_job(&queued("now-1"), true).await.unwrap();
        db.insert_job(&queued("now-2"), true).await.unwrap();
        assert_eq!(
            ids(&db.queue().await.unwrap()),
            ["now-2", "now-1", "a", "b"]
        );

        // Two "start now" downloads used to share position -1 and couldn't be swapped.
        db.reorder("now-2", "down").await.unwrap();
        assert_eq!(
            ids(&db.queue().await.unwrap()),
            ["now-1", "now-2", "a", "b"]
        );
        db.reorder("now-2", "down").await.unwrap();
        assert_eq!(
            ids(&db.queue().await.unwrap()),
            ["now-1", "a", "now-2", "b"]
        );
    }

    #[tokio::test]
    async fn tidy_renumbers_shared_positions_and_deletes_unlisted_downloads() {
        let (_directory, db) = open().await;
        for id in ["x", "y", "gone"] {
            db.insert_job(&queued(id), false).await.unwrap();
        }
        sqlx::query("UPDATE jobs SET queue_position=-1")
            .execute(&db.pool)
            .await
            .unwrap();
        sqlx::query("UPDATE jobs SET in_queue=0 WHERE id='gone'")
            .execute(&db.pool)
            .await
            .unwrap();

        db.tidy().await.unwrap();

        assert!(matches!(db.job("gone").await, Err(AppError::NotFound)));
        let positions: Vec<i64> =
            sqlx::query_scalar("SELECT queue_position FROM jobs ORDER BY queue_position")
                .fetch_all(&db.pool)
                .await
                .unwrap();
        assert_eq!(positions, [0, 1]);
        db.reorder("y", "up").await.unwrap();
        assert_eq!(ids(&db.queue().await.unwrap()), ["y", "x"]);
    }

    #[tokio::test]
    async fn removing_from_both_lists_deletes_the_record() {
        let (_directory, db) = open().await;
        let mut completed = job(JobStatus::Completed);
        completed.finished_at = Some(Utc::now().to_rfc3339());
        db.insert_job(&completed, false).await.unwrap();
        db.update_job(&completed).await.unwrap();

        assert!(db.hide_job("job-1").await.unwrap());
        assert_eq!(db.history().await.unwrap().len(), 1);
        db.remove_history("job-1").await.unwrap();
        assert!(matches!(db.job("job-1").await, Err(AppError::NotFound)));

        db.insert_job(&queued("waiting"), false).await.unwrap();
        assert!(db.hide_job("waiting").await.unwrap());
        assert!(matches!(db.job("waiting").await, Err(AppError::NotFound)));
    }

    #[tokio::test]
    async fn running_downloads_are_neither_hidden_nor_claimed_twice() {
        let (_directory, db) = open().await;
        db.insert_job(&queued("a"), false).await.unwrap();
        db.insert_job(&queued("b"), false).await.unwrap();

        assert_eq!(ids(&db.next_queued(1).await.unwrap()), ["a"]);
        assert!(db.claim("a", "2026-12-22T00:00:00Z").await.unwrap());
        assert!(!db.claim("a", "2026-12-22T00:00:00Z").await.unwrap());
        assert_eq!(db.job("a").await.unwrap().status, JobStatus::Downloading);
        assert_eq!(ids(&db.next_queued(5).await.unwrap()), ["b"]);

        assert!(!db.hide_job("a").await.unwrap());
        assert_eq!(db.queue().await.unwrap().len(), 2);
        assert!(!db.hide_job("missing").await.unwrap());
    }

    #[tokio::test]
    async fn unreadable_records_and_settings_do_not_stop_the_app() {
        let (_directory, db) = open().await;
        db.insert_job(&queued("good"), false).await.unwrap();
        db.insert_job(&queued("bad"), false).await.unwrap();
        sqlx::query("UPDATE jobs SET request_json='{' WHERE id='bad'")
            .execute(&db.pool)
            .await
            .unwrap();
        assert_eq!(ids(&db.queue().await.unwrap()), ["good"]);

        sqlx::query("INSERT INTO settings(singleton,value_json,schema_version,updated_at) VALUES(1,'{\"accent\":42}',1,'now')")
            .execute(&db.pool)
            .await
            .unwrap();
        let settings = db.settings().await.unwrap();
        assert_eq!(settings.accent, AppSettings::default().accent);
        assert_eq!(
            db.state("unreadable_settings").await.unwrap().as_deref(),
            Some("{\"accent\":42}")
        );
    }

    async fn finished(db: &Database, id: &str, status: JobStatus, output: Option<&Path>) {
        let job = DownloadJob {
            id: id.into(),
            finished_at: Some(Utc::now().to_rfc3339()),
            output_path: output.map(|path| path.to_string_lossy().into_owned()),
            ..job(status)
        };
        db.insert_job(&job, false).await.unwrap();
        db.update_job(&job).await.unwrap();
    }

    fn strings(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| id.to_string()).collect()
    }

    async fn integrity(db: &Database) -> (String, i64) {
        let check = sqlx::query_scalar("PRAGMA integrity_check")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        let orphans = sqlx::query_scalar(
            "SELECT COUNT(*) FROM history WHERE job_id NOT IN (SELECT id FROM jobs)",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        (check, orphans)
    }

    #[tokio::test]
    async fn batch_removal_takes_only_selected_completed_and_waiting_downloads() {
        let (directory, db) = open().await;
        let shared = directory.path().join("shared.mp4");
        let partials = directory.path().join(".yt-dlp-desktop-0123456789abcdef");
        let partial = partials.join("video.mp4.part");
        std::fs::create_dir(&partials).unwrap();
        std::fs::write(&shared, b"finished file").unwrap();
        std::fs::write(&partial, b"partial file").unwrap();
        for id in ["done", "unselected"] {
            finished(&db, id, JobStatus::Completed, Some(&shared)).await;
        }
        for (id, status) in [
            ("failed", JobStatus::Failed),
            ("cancelled", JobStatus::Cancelled),
        ] {
            finished(&db, id, status, None).await;
        }
        for id in ["waiting", "unselected waiting", "claimed", "odd"] {
            db.insert_job(&queued(id), false).await.unwrap();
        }
        for (id, status) in [
            ("analyzing", JobStatus::Analyzing),
            ("converting", JobStatus::PostProcessing),
            ("interrupted", JobStatus::Interrupted),
        ] {
            let job = DownloadJob {
                id: id.into(),
                ..job(status)
            };
            db.insert_job(&job, false).await.unwrap();
        }
        // It was waiting when it was selected, and started before the request arrived.
        assert!(db.claim("claimed", "2026-12-27T00:00:00Z").await.unwrap());
        sqlx::query("UPDATE jobs SET status='from a newer version' WHERE id='odd'")
            .execute(&db.pool)
            .await
            .unwrap();
        let queue_before = db.queue().await.unwrap();
        let history_before = db.history().await.unwrap();

        let results = db
            .remove_unstopped(&strings(&[
                "done",
                "waiting",
                "gone",
                "done",
                "claimed",
                "analyzing",
                "converting",
                "failed",
                "cancelled",
                "interrupted",
                "odd",
            ]))
            .await
            .unwrap();

        // The exact shape the UI reads, in request order.
        assert_eq!(
            serde_json::to_value(&results).unwrap(),
            serde_json::json!([
                {"jobId": "done", "outcome": "removed"},
                {"jobId": "waiting", "outcome": "removed"},
                {"jobId": "gone", "outcome": "missing"},
                {"jobId": "done", "outcome": "removed"},
                {"jobId": "claimed", "outcome": "running"},
                {"jobId": "analyzing", "outcome": "running"},
                {"jobId": "converting", "outcome": "running"},
                {"jobId": "failed", "outcome": "kept"},
                {"jobId": "cancelled", "outcome": "kept"},
                {"jobId": "interrupted", "outcome": "kept"},
                {"jobId": "odd", "outcome": "kept"},
            ])
        );
        let without_removed = |jobs: Vec<DownloadJob>| -> Vec<DownloadJob> {
            jobs.into_iter()
                .filter(|job| job.id != "done" && job.id != "waiting")
                .collect()
        };
        assert_eq!(db.queue().await.unwrap(), without_removed(queue_before));
        assert_eq!(db.history().await.unwrap(), without_removed(history_before));
        for id in ["done", "waiting"] {
            assert!(matches!(db.job(id).await, Err(AppError::NotFound)));
        }
        assert_eq!(integrity(&db).await, ("ok".into(), 0));
        assert_eq!(std::fs::read(&shared).unwrap(), b"finished file");
        assert_eq!(std::fs::read(&partial).unwrap(), b"partial file");
    }

    #[tokio::test]
    async fn a_batch_removal_that_fails_midway_changes_nothing_and_can_be_retried() {
        let (directory, db) = open().await;
        let selected = strings(&["a", "b", "c", "d"]);
        for id in &selected {
            finished(&db, id, JobStatus::Completed, None).await;
        }
        // Fails once two rows are already deleted.
        sqlx::query("CREATE TRIGGER fail_midway BEFORE DELETE ON jobs WHEN (SELECT COUNT(*) FROM jobs) <= 2 BEGIN SELECT RAISE(ABORT, 'disk trouble'); END")
            .execute(&db.pool)
            .await
            .unwrap();
        let before = (db.queue().await.unwrap(), db.history().await.unwrap());

        let error = db.remove_unstopped(&selected).await.unwrap_err();
        assert!(error.to_string().contains("disk trouble"), "{error}");
        db.pool.close().await;

        let db = Database::connect(&directory.path().join("test.sqlite3"))
            .await
            .unwrap();
        assert_eq!(integrity(&db).await, ("ok".into(), 0));
        assert_eq!(
            (db.queue().await.unwrap(), db.history().await.unwrap()),
            before
        );

        sqlx::query("DROP TRIGGER fail_midway")
            .execute(&db.pool)
            .await
            .unwrap();
        for expected in [RemovalOutcome::Removed, RemovalOutcome::Missing] {
            let results = db.remove_unstopped(&selected).await.unwrap();
            assert!(results.iter().all(|result| result.outcome == expected));
        }
        assert!(db.queue().await.unwrap().is_empty());
        assert!(db.history().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn batch_removal_refuses_more_than_its_limit() {
        let (_directory, db) = open().await;
        finished(&db, "a", JobStatus::Completed, None).await;
        let mut ids = vec!["a".to_string(); MAX_REMOVAL_BATCH + 1];
        assert!(matches!(
            db.remove_unstopped(&ids).await,
            Err(AppError::Validation(_))
        ));
        assert!(db.job("a").await.is_ok());
        ids.pop();
        assert_eq!(
            db.remove_unstopped(&ids).await.unwrap().len(),
            MAX_REMOVAL_BATCH
        );
        assert!(db.remove_unstopped(&[]).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_file_recorded_by_another_listed_download_is_shared() {
        let (_directory, db) = open().await;
        for id in ["first", "second"] {
            let mut done = job(JobStatus::Completed);
            done.id = id.into();
            done.output_path = Some("/downloads/video.mp4".into());
            done.finished_at = Some(Utc::now().to_rfc3339());
            db.insert_job(&done, false).await.unwrap();
            db.update_job(&done).await.unwrap();
        }
        assert!(
            db.output_shared("first", "/downloads/video.mp4")
                .await
                .unwrap()
        );
        db.hide_job("second").await.unwrap();
        db.remove_history("second").await.unwrap();
        assert!(
            !db.output_shared("first", "/downloads/video.mp4")
                .await
                .unwrap()
        );
    }
}
