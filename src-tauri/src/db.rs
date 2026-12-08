//! SQLite storage: history + dictionary. All access goes through one mutex-guarded connection;
//! call from `spawn_blocking` in async contexts.

use crate::stats::DayRow;
use crate::types::{DictionaryWord, HistoryItem, HistoryQuery, Mode};
use anyhow::Context;
use chrono::{DateTime, NaiveDate, NaiveDateTime, SecondsFormat, Utc};
use parking_lot::Mutex;
use rusqlite::{params, Connection, OptionalExtension, Row};
use std::path::{Path, PathBuf};

const SCHEMA_VERSION: i64 = 4;

pub struct Db {
    conn: Mutex<Connection>,
    recordings_dir: PathBuf,
}

#[derive(Clone, Debug)]
pub struct HistoryRow {
    pub id: String,
    pub created_at: String,
    pub mode: Mode,
    pub status: String,
    pub raw_text: Option<String>,
    pub refined_text: Option<String>,
    pub selected_text: Option<String>,
    pub duration_secs: f64,
    pub app_name: Option<String>,
    pub bundle_id: Option<String>,
    pub window_title: Option<String>,
    pub error_message: Option<String>,
    /// File name inside the recordings directory.
    pub audio_path: Option<String>,
    pub source: String,
    pub words: u32,
    /// Per-session timings (ms), recorded by the pipeline for live sessions; NULL for older rows.
    pub asr_ms: Option<u32>,
    pub llm_ms: Option<u32>,
    /// Release/finish to insertion.
    pub total_ms: Option<u32>,
    /// "Provider · model" label matching the usage table.
    pub asr_provider: Option<String>,
    pub llm_model: Option<String>,
}

impl HistoryRow {
    pub fn new(id: String, mode: Mode, status: &str) -> Self {
        Self {
            id,
            created_at: now_ts(),
            mode,
            status: status.to_string(),
            raw_text: None,
            refined_text: None,
            selected_text: None,
            duration_secs: 0.0,
            app_name: None,
            bundle_id: None,
            window_title: None,
            error_message: None,
            audio_path: None,
            source: "hoshiro".into(),
            words: 0,
            asr_ms: None,
            llm_ms: None,
            total_ms: None,
            asr_provider: None,
            llm_model: None,
        }
    }
}

pub fn now_ts() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// Normalise a timestamp (RFC 3339 or "YYYY-MM-DD HH:MM:SS") to UTC RFC 3339 with millis.
pub fn normalize_ts(s: &str) -> Option<String> {
    let s = s.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt.with_timezone(&Utc).to_rfc3339_opts(SecondsFormat::Millis, true));
    }
    for fmt in ["%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S%.f"] {
        if let Ok(n) = NaiveDateTime::parse_from_str(s, fmt) {
            return Some(n.and_utc().to_rfc3339_opts(SecondsFormat::Millis, true));
        }
    }
    None
}

const HISTORY_COLS: &str = "id, created_at, mode, status, raw_text, refined_text, selected_text, duration_secs, \
     app_name, bundle_id, window_title, error_message, audio_path, source, words, \
     asr_ms, llm_ms, total_ms, asr_provider, llm_model";

fn row_to_history(r: &Row<'_>) -> rusqlite::Result<HistoryRow> {
    Ok(HistoryRow {
        id: r.get(0)?,
        created_at: r.get(1)?,
        mode: Mode::parse(&r.get::<_, String>(2)?),
        status: r.get(3)?,
        raw_text: r.get(4)?,
        refined_text: r.get(5)?,
        selected_text: r.get(6)?,
        duration_secs: r.get::<_, Option<f64>>(7)?.unwrap_or(0.0),
        app_name: r.get(8)?,
        bundle_id: r.get(9)?,
        window_title: r.get(10)?,
        error_message: r.get(11)?,
        audio_path: r.get(12)?,
        source: r.get::<_, Option<String>>(13)?.unwrap_or_else(|| "hoshiro".into()),
        words: r.get::<_, Option<i64>>(14)?.unwrap_or(0).max(0) as u32,
        asr_ms: r.get::<_, Option<i64>>(15)?.map(|v| v.clamp(0, u32::MAX as i64) as u32),
        llm_ms: r.get::<_, Option<i64>>(16)?.map(|v| v.clamp(0, u32::MAX as i64) as u32),
        total_ms: r.get::<_, Option<i64>>(17)?.map(|v| v.clamp(0, u32::MAX as i64) as u32),
        asr_provider: r.get(18)?,
        llm_model: r.get(19)?,
    })
}

fn row_to_word(r: &Row<'_>) -> rusqlite::Result<DictionaryWord> {
    Ok(DictionaryWord {
        id: r.get(0)?,
        word: r.get(1)?,
        source: r.get(2)?,
        created_at: r.get(3)?,
    })
}

fn migrate(conn: &Connection) -> anyhow::Result<()> {
    let mut version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version < 1 {
        conn.execute_batch(
            "BEGIN;
             CREATE TABLE IF NOT EXISTS history (
                id TEXT PRIMARY KEY,
                created_at TEXT NOT NULL,
                mode TEXT NOT NULL,
                status TEXT NOT NULL,
                raw_text TEXT,
                refined_text TEXT,
                selected_text TEXT,
                duration_secs REAL NOT NULL DEFAULT 0,
                app_name TEXT,
                bundle_id TEXT,
                window_title TEXT,
                error_message TEXT,
                audio_path TEXT,
                source TEXT NOT NULL DEFAULT 'hoshiro',
                words INTEGER NOT NULL DEFAULT 0
             );
             CREATE INDEX IF NOT EXISTS idx_history_created_at ON history(created_at);
             CREATE INDEX IF NOT EXISTS idx_history_mode ON history(mode);
             CREATE TABLE IF NOT EXISTS dictionary (
                id TEXT PRIMARY KEY,
                word TEXT NOT NULL UNIQUE COLLATE NOCASE,
                source TEXT NOT NULL,
                created_at TEXT NOT NULL
             );
             PRAGMA user_version = 1;
             COMMIT;",
        )?;
        version = 1;
    }
    if version < 2 {
        conn.execute_batch(
            "BEGIN;
            CREATE TABLE edits (
                history_id TEXT PRIMARY KEY, inserted TEXT NOT NULL, final_text TEXT NOT NULL,
                app_name TEXT, created_at TEXT NOT NULL
            );
            CREATE TABLE personal_profile (id INTEGER PRIMARY KEY CHECK(id = 1), data TEXT NOT NULL);
            CREATE TABLE analyzed_sessions (history_id TEXT PRIMARY KEY);
            CREATE TABLE usage (
                id INTEGER PRIMARY KEY, created_at TEXT NOT NULL, provider TEXT NOT NULL,
                model TEXT NOT NULL, input_tokens INTEGER, output_tokens INTEGER,
                audio_secs REAL NOT NULL DEFAULT 0
            );
            CREATE INDEX idx_usage_created_at ON usage(created_at);
            CREATE TRIGGER history_cleanup AFTER DELETE ON history BEGIN
                DELETE FROM edits WHERE history_id = OLD.id;
                DELETE FROM analyzed_sessions WHERE history_id = OLD.id;
            END;
            PRAGMA user_version = 2;
            COMMIT;",
        )?;
        version = 2;
    }
    if version < 3 {
        // Additive only: old rows keep NULL timings.
        conn.execute_batch(
            "BEGIN;
            ALTER TABLE history ADD COLUMN asr_ms INTEGER;
            ALTER TABLE history ADD COLUMN llm_ms INTEGER;
            ALTER TABLE history ADD COLUMN total_ms INTEGER;
            ALTER TABLE history ADD COLUMN asr_provider TEXT;
            ALTER TABLE history ADD COLUMN llm_model TEXT;
            ALTER TABLE usage ADD COLUMN cached_tokens INTEGER;
            PRAGMA user_version = 3;
            COMMIT;",
        )?;
        version = 3;
    }
    if version < 4 {
        // Per-day aggregates that outlive history retention, plus a marker table so each
        // completed session is counted exactly once (retries adjust by delta instead).
        conn.execute_batch(
            "BEGIN;
            CREATE TABLE daily_stats (
                day TEXT PRIMARY KEY,
                words INTEGER NOT NULL DEFAULT 0,
                secs REAL NOT NULL DEFAULT 0,
                sessions INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE counted_sessions (
                history_id TEXT PRIMARY KEY,
                day TEXT NOT NULL,
                words INTEGER NOT NULL DEFAULT 0,
                secs REAL NOT NULL DEFAULT 0
            );
            INSERT INTO counted_sessions(history_id, day, words, secs)
                SELECT id, d, words, duration_secs FROM (
                    SELECT id, date(created_at, 'localtime') AS d, words, duration_secs
                    FROM history WHERE status = 'completed'
                ) WHERE d IS NOT NULL;
            INSERT OR REPLACE INTO daily_stats(day, words, secs, sessions)
                SELECT day, SUM(words), SUM(secs), COUNT(*) FROM counted_sessions GROUP BY day;
            INSERT OR IGNORE INTO daily_stats(day, words, secs, sessions)
                SELECT d, 0, SUM(audio_secs), SUM(audio_secs > 0) FROM (
                    SELECT date(created_at, 'localtime') AS d, audio_secs FROM usage
                ) WHERE d IS NOT NULL GROUP BY d;
            PRAGMA user_version = 4;
            COMMIT;",
        )?;
        version = 4;
    }
    debug_assert_eq!(version, SCHEMA_VERSION);
    Ok(())
}

impl Db {
    pub fn open(path: &Path, recordings_dir: PathBuf) -> anyhow::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::create_dir_all(&recordings_dir)?;
        let conn = Connection::open(path).with_context(|| format!("open database {}", path.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        migrate(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
            recordings_dir,
        })
    }

    #[cfg(test)]
    pub fn open_in_memory(recordings_dir: PathBuf) -> anyhow::Result<Self> {
        let conn = Connection::open_in_memory()?;
        migrate(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
            recordings_dir,
        })
    }

    pub fn recordings_dir(&self) -> &Path {
        &self.recordings_dir
    }

    pub fn audio_file(&self, row: &HistoryRow) -> Option<PathBuf> {
        let p = self.recordings_dir.join(row.audio_path.as_ref()?);
        p.is_file().then_some(p)
    }

    pub fn to_item(&self, row: &HistoryRow) -> HistoryItem {
        HistoryItem {
            id: row.id.clone(),
            created_at: row.created_at.clone(),
            mode: row.mode,
            status: row.status.clone(),
            raw_text: row.raw_text.clone(),
            refined_text: row.refined_text.clone(),
            selected_text: row.selected_text.clone(),
            duration_secs: row.duration_secs,
            app_name: row.app_name.clone(),
            bundle_id: row.bundle_id.clone(),
            window_title: row.window_title.clone(),
            error_message: row.error_message.clone(),
            has_audio: self.audio_file(row).is_some(),
            source: row.source.clone(),
        }
    }

    // ───────── history ─────────

    pub fn upsert_history(&self, row: &HistoryRow) -> anyhow::Result<()> {
        let conn = self.conn.lock();
        upsert(&conn, row)
    }

    pub fn get_history(&self, id: &str) -> anyhow::Result<Option<HistoryRow>> {
        let conn = self.conn.lock();
        Ok(conn
            .query_row(
                &format!("SELECT {HISTORY_COLS} FROM history WHERE id = ?1"),
                params![id],
                row_to_history,
            )
            .optional()?)
    }

    pub fn list_history(&self, q: &HistoryQuery) -> anyhow::Result<Vec<HistoryRow>> {
        let conn = self.conn.lock();
        let mut sql = format!("SELECT {HISTORY_COLS} FROM history WHERE 1=1");
        let mut args: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(mode) = q.mode {
            sql.push_str(" AND mode = ?");
            args.push(mode.as_str().to_string().into());
        }
        if let Some(search) = q.search.as_ref().map(|s| s.trim()).filter(|s| !s.is_empty()) {
            sql.push_str(" AND (refined_text LIKE ? ESCAPE '\\' OR raw_text LIKE ? ESCAPE '\\')");
            let escaped = search.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
            let pat = format!("%{escaped}%");
            args.push(pat.clone().into());
            args.push(pat.into());
        }
        sql.push_str(" ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?");
        args.push((q.limit.clamp(1, 500) as i64).into());
        args.push((q.offset as i64).into());
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(args), row_to_history)?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub fn last_completed_text(&self) -> anyhow::Result<Option<String>> {
        let conn = self.conn.lock();
        Ok(conn
            .query_row(
                "SELECT refined_text FROM history WHERE status = 'completed' AND refined_text IS NOT NULL \
                 AND TRIM(refined_text) <> '' ORDER BY created_at DESC LIMIT 1",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()?)
    }

    #[cfg(test)]
    pub fn count_history(&self) -> anyhow::Result<u64> {
        let conn = self.conn.lock();
        Ok(conn
            .query_row("SELECT COUNT(*) FROM history", [], |r| r.get::<_, i64>(0))?
            .max(0) as u64)
    }

    /// Returns true if a row was removed.
    pub fn delete_history(&self, id: &str) -> anyhow::Result<bool> {
        let conn = self.conn.lock();
        let audio: Option<String> = conn
            .query_row("SELECT audio_path FROM history WHERE id = ?1", params![id], |r| {
                r.get(0)
            })
            .optional()?
            .flatten();
        let n = conn.execute("DELETE FROM history WHERE id = ?1", params![id])?;
        drop(conn);
        if let Some(a) = audio {
            self.remove_audio(&a);
        }
        Ok(n > 0)
    }

    pub fn delete_all_history(&self) -> anyhow::Result<usize> {
        let conn = self.conn.lock();
        let audio = collect_audio(&conn, "SELECT audio_path FROM history WHERE audio_path IS NOT NULL", [])?;
        let n = conn.execute("DELETE FROM history", [])?;
        drop(conn);
        for a in audio {
            self.remove_audio(&a);
        }
        Ok(n)
    }

    /// Delete rows (and their audio) older than `cutoff`. Fresh "processing" rows are left alone.
    pub fn purge_older_than(&self, cutoff: DateTime<Utc>) -> anyhow::Result<usize> {
        let cutoff_s = cutoff.to_rfc3339_opts(SecondsFormat::Millis, true);
        let grace = (Utc::now() - chrono::Duration::hours(1)).to_rfc3339_opts(SecondsFormat::Millis, true);
        let conn = self.conn.lock();
        let audio = collect_audio(
            &conn,
            "SELECT audio_path FROM history WHERE created_at < ?1 AND audio_path IS NOT NULL \
             AND (status <> 'processing' OR created_at < ?2)",
            params![cutoff_s, grace],
        )?;
        let n = conn.execute(
            "DELETE FROM history WHERE created_at < ?1 AND (status <> 'processing' OR created_at < ?2)",
            params![cutoff_s, grace],
        )?;
        drop(conn);
        for a in audio {
            self.remove_audio(&a);
        }
        Ok(n)
    }

    /// Rows left in "processing" by a previous run (crash/quit) become retryable errors.
    pub fn fail_stale_processing(&self) -> anyhow::Result<usize> {
        let conn = self.conn.lock();
        Ok(conn.execute(
            "UPDATE history SET status = 'error', error_message = '处理被中断' WHERE status = 'processing'",
            [],
        )?)
    }

    /// Per-day aggregates for the home stats. These survive history retention.
    pub fn stat_rows(&self) -> anyhow::Result<Vec<DayRow>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare("SELECT day, secs, words, sessions FROM daily_stats")?;
        let rows = stmt.query_map([], |r| {
            let day = NaiveDate::parse_from_str(&r.get::<_, String>(0)?, "%Y-%m-%d")
                .map_err(|e| rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, e.into()))?;
            Ok((
                day,
                r.get::<_, f64>(1)?,
                r.get::<_, i64>(2)?.max(0) as u32,
                r.get::<_, i64>(3)?.max(0) as u32,
            ))
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// Insert imported rows, skipping ids that already exist. Returns (imported, skipped).
    pub fn import_rows(&self, rows: &[HistoryRow]) -> anyhow::Result<(u32, u32)> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        let (mut imported, mut skipped) = (0u32, 0u32);
        for r in rows {
            let exists: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM history WHERE id = ?1)",
                params![r.id],
                |x| x.get(0),
            )?;
            if exists {
                skipped += 1;
                continue;
            }
            upsert(&tx, r)?;
            imported += 1;
        }
        tx.commit()?;
        Ok((imported, skipped))
    }

    fn remove_audio(&self, file_name: &str) {
        // Only ever delete plain file names inside the recordings dir.
        if file_name.contains('/') || file_name.contains("..") {
            return;
        }
        let p = self.recordings_dir.join(file_name);
        if let Err(e) = std::fs::remove_file(&p) {
            if e.kind() != std::io::ErrorKind::NotFound {
                log::warn!("cannot remove audio {}: {e}", p.display());
            }
        }
    }

    pub fn save_edit(&self, id: &str, inserted: &str, final_text: &str, app: Option<&str>) -> anyhow::Result<()> {
        self.conn.lock().execute(
            "INSERT INTO edits SELECT ?1, ?2, ?3, ?4, ?5 WHERE EXISTS(SELECT 1 FROM history WHERE id = ?1)
             ON CONFLICT(history_id) DO UPDATE SET final_text=excluded.final_text, created_at=excluded.created_at",
            params![id, inserted, final_text, app, now_ts()],
        )?;
        Ok(())
    }

    pub fn profile(&self) -> anyhow::Result<crate::types::PersonalProfile> {
        let conn = self.conn.lock();
        let data: Option<String> = conn
            .query_row("SELECT data FROM personal_profile WHERE id=1", [], |r| r.get(0))
            .optional()?;
        let mut p = data
            .map(|s| serde_json::from_str::<crate::types::PersonalProfile>(&s))
            .transpose()?
            .unwrap_or_default();
        p.pending_sessions = conn.query_row(
            "SELECT COUNT(*) FROM history h WHERE status='completed' AND mode <> 'ask'
             AND raw_text IS NOT NULL AND NOT EXISTS(SELECT 1 FROM analyzed_sessions a WHERE a.history_id=h.id)",
            [],
            |r| r.get(0),
        )?;
        Ok(p)
    }

    pub fn save_profile(&self, p: &crate::types::PersonalProfile, ids: &[String]) -> anyhow::Result<()> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO personal_profile VALUES(1, ?1)",
            [serde_json::to_string(p)?],
        )?;
        for id in ids {
            tx.execute("INSERT OR IGNORE INTO analyzed_sessions VALUES(?1)", [id])?;
        }
        if !ids.is_empty() {
            for word in &p.vocabulary {
                tx.execute(
                    "INSERT OR IGNORE INTO dictionary (id, word, source, created_at) VALUES (?1, ?2, 'auto', ?3)",
                    params![uuid::Uuid::new_v4().to_string(), word, now_ts()],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn reset_profile(&self) -> anyhow::Result<()> {
        self.conn
            .lock()
            .execute_batch("BEGIN; DELETE FROM personal_profile; DELETE FROM analyzed_sessions; COMMIT;")?;
        Ok(())
    }

    /// Newest completed dictations first; include only whole records within the character budget.
    pub fn learning_samples(&self) -> anyhow::Result<Vec<(String, serde_json::Value)>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare("SELECT h.id, h.app_name, h.raw_text, h.refined_text, e.inserted, e.final_text
            FROM history h LEFT JOIN edits e ON e.history_id=h.id
            WHERE h.status='completed' AND h.mode <> 'ask' AND h.raw_text IS NOT NULL
            ORDER BY EXISTS(SELECT 1 FROM analyzed_sessions a WHERE a.history_id=h.id), h.created_at DESC, h.id DESC LIMIT 500")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                serde_json::json!({
                    "app": r.get::<_, Option<String>>(1)?, "raw": r.get::<_, String>(2)?,
                    "final": r.get::<_, Option<String>>(3)?, "inserted": r.get::<_, Option<String>>(4)?,
                    "user_final": r.get::<_, Option<String>>(5)?
                }),
            ))
        })?;
        let mut out = Vec::new();
        let mut size = 0;
        for row in rows {
            let row = row?;
            let n = row.1.to_string().chars().count();
            if size + n > 55_000 {
                continue;
            }
            size += n;
            out.push(row);
        }
        Ok(out)
    }

    pub fn usage_stats(&self, days: u32) -> anyhow::Result<crate::types::UsageStats> {
        use crate::types::{UsageBucket, UsageStats};
        use crate::usage::{classify, latency, percentile, Kind};
        use chrono::{Datelike, Timelike};
        use std::collections::BTreeMap;
        let cutoff = if days == 0 {
            String::new()
        } else {
            (chrono::Local::now().date_naive() - chrono::Duration::days(days.min(366) as i64 - 1)).to_string()
        };
        let conn = self.conn.lock();
        let mut stats = UsageStats {
            hours: vec![0; 24],
            weekdays: vec![0; 7],
            ..Default::default()
        };
        let (mut daily, mut modes, mut apps, mut providers) = (
            BTreeMap::<String, UsageBucket>::new(),
            BTreeMap::<String, UsageBucket>::new(),
            BTreeMap::<String, UsageBucket>::new(),
            BTreeMap::<String, UsageBucket>::new(),
        );
        // Latency samples, overall and per model label.
        let (mut t_all, mut a_all, mut l_all) = (Vec::<u64>::new(), Vec::<u64>::new(), Vec::<u64>::new());
        let (mut a_by, mut l_by) = (BTreeMap::<String, Vec<u64>>::new(), BTreeMap::<String, Vec<u64>>::new());
        let mut session_secs_sum = 0.0;
        let mut stmt = conn.prepare(
            "SELECT created_at, mode, status, duration_secs, words, app_name, source, asr_ms, llm_ms, total_ms, asr_provider, llm_model, bundle_id FROM history")?;
        type HRow = (
            String,
            String,
            String,
            f64,
            u64,
            Option<String>,
            String,
            Option<u64>,
            Option<u64>,
            Option<u64>,
            Option<String>,
            Option<String>,
            Option<String>,
        );
        let rows = stmt.query_map([], |r| {
            Ok::<HRow, _>((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get::<_, Option<f64>>(3)?.unwrap_or(0.0),
                r.get::<_, Option<i64>>(4)?.unwrap_or(0).max(0) as u64,
                r.get(5)?,
                r.get::<_, Option<String>>(6)?.unwrap_or_default(),
                r.get(7)?,
                r.get(8)?,
                r.get(9)?,
                r.get(10)?,
                r.get(11)?,
                r.get(12)?,
            ))
        })?;
        for row in rows {
            let (
                ts,
                mode,
                status,
                audio,
                words,
                app,
                source,
                asr_ms,
                llm_ms,
                total_ms,
                asr_provider,
                llm_model,
                bundle_id,
            ) = row?;
            let local = DateTime::parse_from_rfc3339(&ts)?.with_timezone(&chrono::Local);
            let date = local.date_naive().to_string();
            if date < cutoff {
                continue;
            }
            stats.total.sessions += 1;
            match status.as_str() {
                "completed" => stats.outcomes.completed += 1,
                "dismissed" => stats.outcomes.dismissed += 1,
                "error" => stats.outcomes.error += 1,
                "empty" => stats.outcomes.empty += 1,
                _ => {}
            }
            stats.error_sessions += u64::from(status == "error");
            if status != "completed" {
                continue;
            }
            stats.completed_sessions += 1;
            let app = match app.as_deref().map(str::trim).filter(|a| !a.is_empty()) {
                Some(a) => a.to_string(),
                None if source == "typeless" => "Typeless 导入".to_string(),
                None => "未知应用".to_string(),
            };
            let bundle = bundle_id
                .filter(|b| !b.trim().is_empty())
                .or_else(|| (app == "Typeless 导入").then(|| "now.typeless.desktop".to_string()));
            for bucket in [
                &mut stats.total,
                daily.entry(date.clone()).or_default(),
                modes.entry(mode.clone()).or_default(),
                apps.entry(app.clone()).or_default(),
            ] {
                bucket.words += words;
                bucket.audio_secs += audio;
            }
            daily.get_mut(&date).unwrap().sessions += 1;
            modes.get_mut(&mode).unwrap().sessions += 1;
            let app_bucket = apps.get_mut(&app).unwrap();
            app_bucket.sessions += 1;
            if app_bucket.bundle_id.is_none() {
                app_bucket.bundle_id = bundle;
            }
            stats.hours[local.hour() as usize] += 1;
            stats.weekdays[local.weekday().num_days_from_monday() as usize] += 1;
            stats.longest_session_secs = stats.longest_session_secs.max(audio);
            session_secs_sum += audio;
            if let Some(v) = total_ms {
                t_all.push(v);
            }
            if let Some(v) = asr_ms {
                a_all.push(v);
                if let Some(p) = asr_provider {
                    a_by.entry(p).or_default().push(v);
                }
            }
            if let Some(v) = llm_ms {
                l_all.push(v);
                if let Some(m) = llm_model {
                    l_by.entry(m).or_default().push(v);
                }
            }
        }
        let n = stats.completed_sessions.max(1) as f64;
        stats.average_session_secs = session_secs_sum / n;
        stats.average_words_per_session = stats.total.words as f64 / n;
        stats.latency = crate::types::LatencyReport {
            total: latency(&mut t_all),
            asr: latency(&mut a_all),
            llm: latency(&mut l_all),
        };

        let mut stmt = conn.prepare(
            "SELECT created_at,provider,model,input_tokens,output_tokens,audio_secs,cached_tokens FROM usage",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<u64>>(3)?,
                r.get::<_, Option<u64>>(4)?,
                r.get::<_, f64>(5)?,
                r.get::<_, Option<u64>>(6)?,
            ))
        })?;
        for row in rows {
            let (ts, provider, model, input, output, audio, cached) = row?;
            let date = DateTime::parse_from_rfc3339(&ts)?
                .with_timezone(&chrono::Local)
                .date_naive()
                .to_string();
            if date < cutoff {
                continue;
            }
            let kind = classify(&provider);
            // Speech services bill by audio time; missing token counts are normal, not "unreported".
            let unreported = kind == Kind::Llm && (input.is_none() || output.is_none());
            let kind_total = if kind == Kind::Asr {
                &mut stats.asr_total
            } else {
                &mut stats.llm_total
            };
            kind_total.requests += 1;
            kind_total.audio_secs += audio;
            kind_total.input_tokens += input.unwrap_or(0);
            kind_total.output_tokens += output.unwrap_or(0);
            kind_total.cached_tokens += cached.unwrap_or(0);
            kind_total.unreported_requests += u64::from(unreported);
            let label = format!("{provider} · {model}");
            let p = providers.entry(label.clone()).or_insert_with(|| UsageBucket {
                kind: kind.as_str().into(),
                ..Default::default()
            });
            p.audio_secs += audio;
            p.cached_tokens += cached.unwrap_or(0);
            for bucket in [&mut stats.total, daily.entry(date).or_default(), p] {
                bucket.requests += 1;
                bucket.input_tokens += input.unwrap_or(0);
                bucket.output_tokens += output.unwrap_or(0);
                bucket.unreported_requests += u64::from(unreported);
            }
        }
        let buckets = |m: BTreeMap<String, UsageBucket>| {
            m.into_iter()
                .map(|(label, b)| UsageBucket { label, ..b })
                .collect::<Vec<_>>()
        };
        stats.days = buckets(daily);
        stats.modes = buckets(modes);
        stats.apps = buckets(apps);
        stats.providers = buckets(providers);
        for p in &mut stats.providers {
            let by = if p.kind == "asr" { &mut a_by } else { &mut l_by };
            if let Some(v) = by.get_mut(&p.label) {
                v.sort_unstable();
                p.latency_samples = v.len() as u64;
                p.median_ms = Some(percentile(v, 0.5));
            }
        }
        stats
            .providers
            .sort_by(|a, b| b.requests.cmp(&a.requests).then_with(|| a.label.cmp(&b.label)));
        stats.asr_models = stats.providers.iter().filter(|p| p.kind == "asr").cloned().collect();
        stats.llm_models = stats.providers.iter().filter(|p| p.kind == "llm").cloned().collect();
        stats
            .apps
            .sort_by(|a, b| b.words.cmp(&a.words).then_with(|| a.label.cmp(&b.label)));
        stats.apps.truncate(6);
        (stats.dictionary_words, stats.auto_words) = conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(source='auto'),0) FROM dictionary",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok(stats)
    }

    pub fn record_usage_cached(
        &self,
        provider: &str,
        model: &str,
        input: Option<u64>,
        output: Option<u64>,
        cached: Option<u64>,
        audio: f64,
    ) -> anyhow::Result<()> {
        self.conn.lock().execute("INSERT INTO usage(created_at,provider,model,input_tokens,output_tokens,audio_secs,cached_tokens) VALUES(?1,?2,?3,?4,?5,?6,?7)",
            params![now_ts(), provider, model, input.map(|v| v as i64), output.map(|v| v as i64), audio, cached.map(|v| v as i64)])?;
        Ok(())
    }

    // ───────── dictionary ─────────

    pub fn list_words(&self) -> anyhow::Result<Vec<DictionaryWord>> {
        let conn = self.conn.lock();
        let mut stmt =
            conn.prepare("SELECT id, word, source, created_at FROM dictionary ORDER BY created_at DESC, word ASC")?;
        let rows = stmt.query_map([], row_to_word)?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// Words for LLM prompts: most recently added first.
    pub fn words_for_prompt(&self, limit: usize) -> anyhow::Result<Vec<String>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare("SELECT word FROM dictionary ORDER BY created_at DESC, word ASC LIMIT ?1")?;
        let rows = stmt.query_map(params![limit as i64], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// Adds words that are not present yet (case-insensitive); returns the newly created entries.
    pub fn add_words(&self, words: &[String], source: &str) -> anyhow::Result<Vec<DictionaryWord>> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        let mut added = Vec::new();
        let base = Utc::now();
        for (i, w) in words.iter().enumerate() {
            let entry = DictionaryWord {
                id: uuid::Uuid::new_v4().to_string(),
                word: w.clone(),
                source: source.to_string(),
                // keep insertion order stable for words added in one batch
                created_at: (base + chrono::Duration::milliseconds(i as i64))
                    .to_rfc3339_opts(SecondsFormat::Millis, true),
            };
            let n = tx.execute(
                "INSERT OR IGNORE INTO dictionary (id, word, source, created_at) VALUES (?1, ?2, ?3, ?4)",
                params![entry.id, entry.word, entry.source, entry.created_at],
            )?;
            if n > 0 {
                added.push(entry);
            }
        }
        tx.commit()?;
        Ok(added)
    }

    pub fn update_word(&self, id: &str, word: &str) -> anyhow::Result<Option<DictionaryWord>> {
        let conn = self.conn.lock();
        let n = conn.execute("UPDATE dictionary SET word = ?2 WHERE id = ?1", params![id, word])?;
        if n == 0 {
            return Ok(None);
        }
        Ok(conn
            .query_row(
                "SELECT id, word, source, created_at FROM dictionary WHERE id = ?1",
                params![id],
                row_to_word,
            )
            .optional()?)
    }

    pub fn delete_words(&self, ids: &[String]) -> anyhow::Result<usize> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        let mut n = 0;
        for id in ids {
            n += tx.execute("DELETE FROM dictionary WHERE id = ?1", params![id])?;
        }
        tx.commit()?;
        Ok(n)
    }
}

fn collect_audio(conn: &Connection, sql: &str, p: impl rusqlite::Params) -> anyhow::Result<Vec<String>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map(p, |r| r.get::<_, String>(0))?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

/// Add `words`/`secs`/`sessions` to a day's aggregate, clamped at zero.
fn bump_day(conn: &Connection, day: &str, words: i64, secs: f64, sessions: i64) -> anyhow::Result<()> {
    conn.execute(
        "INSERT INTO daily_stats(day, words, secs, sessions) VALUES(?1, MAX(0, ?2), MAX(0.0, ?3), MAX(0, ?4))
         ON CONFLICT(day) DO UPDATE SET words = MAX(0, words + ?2), secs = MAX(0.0, secs + ?3), sessions = MAX(0, sessions + ?4)",
        params![day, words, secs, sessions],
    )?;
    Ok(())
}

fn local_day(ts: &str) -> Option<String> {
    DateTime::parse_from_rfc3339(ts)
        .ok()
        .map(|d| d.with_timezone(&chrono::Local).date_naive().to_string())
}

/// Count a completed session in `daily_stats` exactly once per history id. A retry that
/// rewrites the same row adjusts the day by the delta; a moved day is rebalanced.
fn record_completed(conn: &Connection, row: &HistoryRow) -> anyhow::Result<()> {
    if row.status != "completed" {
        return Ok(());
    }
    let Some(day) = local_day(&row.created_at) else {
        return Ok(());
    };
    let prev = conn
        .query_row(
            "SELECT day, words, secs FROM counted_sessions WHERE history_id = ?1",
            params![row.id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, f64>(2)?)),
        )
        .optional()?;
    let (words, secs) = (row.words as i64, row.duration_secs);
    match prev {
        None => {
            conn.execute(
                "INSERT INTO counted_sessions(history_id, day, words, secs) VALUES(?1, ?2, ?3, ?4)",
                params![row.id, day, words, secs],
            )?;
            bump_day(conn, &day, words, secs, 1)?;
        }
        Some((pday, pw, ps)) => {
            conn.execute(
                "UPDATE counted_sessions SET day = ?2, words = ?3, secs = ?4 WHERE history_id = ?1",
                params![row.id, day, words, secs],
            )?;
            if pday == day {
                bump_day(conn, &day, words - pw, secs - ps, 0)?;
            } else {
                bump_day(conn, &pday, -pw, -ps, -1)?;
                bump_day(conn, &day, words, secs, 1)?;
            }
        }
    }
    Ok(())
}

fn upsert(conn: &Connection, row: &HistoryRow) -> anyhow::Result<()> {
    conn.execute(
        &format!(
            "INSERT INTO history ({HISTORY_COLS}) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20) \
             ON CONFLICT(id) DO UPDATE SET status=excluded.status, raw_text=excluded.raw_text, \
             refined_text=excluded.refined_text, error_message=excluded.error_message, \
             audio_path=excluded.audio_path, words=excluded.words, duration_secs=excluded.duration_secs, \
             asr_ms=COALESCE(excluded.asr_ms, asr_ms), llm_ms=COALESCE(excluded.llm_ms, llm_ms), \
             total_ms=COALESCE(excluded.total_ms, total_ms), asr_provider=COALESCE(excluded.asr_provider, asr_provider), \
             llm_model=COALESCE(excluded.llm_model, llm_model)"
        ),
        params![
            row.id,
            row.created_at,
            row.mode.as_str(),
            row.status,
            row.raw_text,
            row.refined_text,
            row.selected_text,
            row.duration_secs,
            row.app_name,
            row.bundle_id,
            row.window_title,
            row.error_message,
            row.audio_path,
            row.source,
            row.words as i64,
            row.asr_ms.map(i64::from),
            row.llm_ms.map(i64::from),
            row.total_ms.map(i64::from),
            row.asr_provider,
            row.llm_model,
        ],
    )?;
    record_completed(conn, row)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir() -> PathBuf {
        let d = std::env::temp_dir().join(format!("hoshiro-db-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn row(id: &str, mode: Mode, status: &str, text: &str, ts: &str) -> HistoryRow {
        let mut r = HistoryRow::new(id.into(), mode, status);
        r.created_at = ts.into();
        r.refined_text = Some(text.into());
        r.raw_text = Some(format!("raw {text}"));
        r.words = crate::stats::count_words(text);
        r
    }

    fn q(mode: Option<Mode>, search: Option<&str>) -> HistoryQuery {
        HistoryQuery {
            mode,
            limit: 50,
            offset: 0,
            search: search.map(String::from),
        }
    }

    #[test]
    fn learning_commit_rolls_back_profile_markers_and_vocabulary_together() {
        let dir = tmp_dir();
        let db = Db::open_in_memory(dir.clone()).unwrap();
        db.upsert_history(&row("learn", Mode::Dictation, "completed", "hello", &now_ts()))
            .unwrap();
        db.conn.lock().execute_batch("CREATE TRIGGER reject_word BEFORE INSERT ON dictionary BEGIN SELECT RAISE(ABORT, 'test failure'); END;").unwrap();
        let p = crate::types::PersonalProfile {
            vocabulary: vec!["Hoshiro".into()],
            ..Default::default()
        };
        assert!(db.save_profile(&p, &["learn".into()]).is_err());
        assert!(db.profile().unwrap().vocabulary.is_empty());
        assert_eq!(db.profile().unwrap().pending_sessions, 1);
        db.conn.lock().execute_batch("DROP TRIGGER reject_word;").unwrap();
        db.save_profile(&p, &["learn".into()]).unwrap();
        assert_eq!(db.profile().unwrap().pending_sessions, 0);
        assert_eq!(db.words_for_prompt(10).unwrap(), vec!["Hoshiro"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn migration_preserves_history_and_edits_follow_retention() {
        let dir = tmp_dir();
        let db = Db::open_in_memory(dir.clone()).unwrap();
        let mut h = row(
            "learn",
            Mode::Dictation,
            "completed",
            "请使用 Hoshiro 输入文字",
            &now_ts(),
        );
        db.upsert_history(&h).unwrap();
        db.save_edit(
            &h.id,
            "请使用 Hoshira 输入文字",
            "请使用 Hoshiro 输入文字",
            Some("Notes"),
        )
        .unwrap();
        let p = crate::types::PersonalProfile {
            analyzed_sessions: 1,
            ..Default::default()
        };
        db.save_profile(&p, &[h.id.clone()]).unwrap();
        assert_eq!(db.profile().unwrap().pending_sessions, 0);
        h.refined_text = Some("retry".into());
        db.upsert_history(&h).unwrap();
        assert_eq!(
            db.learning_samples().unwrap()[0].1["user_final"],
            "请使用 Hoshiro 输入文字"
        );
        assert_eq!(db.profile().unwrap().pending_sessions, 0);
        db.delete_history(&h.id).unwrap();
        assert!(db.learning_samples().unwrap().is_empty());
        assert_eq!(
            db.conn
                .lock()
                .query_row("SELECT COUNT(*) FROM edits", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
        db.save_edit(&h.id, "old", "late observation", None).unwrap();
        assert_eq!(
            db.conn
                .lock()
                .query_row("SELECT COUNT(*) FROM edits", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn upgrades_v1_without_losing_rows() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE history(id TEXT PRIMARY KEY, created_at TEXT NOT NULL, mode TEXT NOT NULL, status TEXT NOT NULL, raw_text TEXT, refined_text TEXT, selected_text TEXT, duration_secs REAL NOT NULL DEFAULT 0, app_name TEXT, bundle_id TEXT, window_title TEXT, error_message TEXT, audio_path TEXT, source TEXT NOT NULL DEFAULT 'hoshiro', words INTEGER NOT NULL DEFAULT 0);
            INSERT INTO history(id,created_at,mode,status,words) VALUES('old','2026-01-01T00:00:00.000Z','dictation','completed',7);
            PRAGMA user_version=1;").unwrap();
        migrate(&conn).unwrap();
        migrate(&conn).unwrap();
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM history", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            4
        );
    }

    #[test]
    fn upgrades_v2_to_v3_keeping_data() {
        let v2 = Connection::open_in_memory().unwrap();
        v2.execute_batch("CREATE TABLE history(id TEXT PRIMARY KEY, created_at TEXT NOT NULL, mode TEXT NOT NULL, status TEXT NOT NULL, raw_text TEXT, refined_text TEXT, selected_text TEXT, duration_secs REAL NOT NULL DEFAULT 0, app_name TEXT, bundle_id TEXT, window_title TEXT, error_message TEXT, audio_path TEXT, source TEXT NOT NULL DEFAULT 'hoshiro', words INTEGER NOT NULL DEFAULT 0);
            CREATE TABLE edits (history_id TEXT PRIMARY KEY, inserted TEXT NOT NULL, final_text TEXT NOT NULL, app_name TEXT, created_at TEXT NOT NULL);
            CREATE TABLE usage (id INTEGER PRIMARY KEY, created_at TEXT NOT NULL, provider TEXT NOT NULL, model TEXT NOT NULL, input_tokens INTEGER, output_tokens INTEGER, audio_secs REAL NOT NULL DEFAULT 0);
            INSERT INTO history(id,created_at,mode,status,words) VALUES('old','2026-01-01T00:00:00.000Z','dictation','completed',7);
            INSERT INTO usage(created_at,provider,model,input_tokens,output_tokens) VALUES('2026-01-01T00:00:00.000Z','Gemini','m',1,2);
            PRAGMA user_version=2;").unwrap();
        migrate(&v2).unwrap();
        migrate(&v2).unwrap();
        assert_eq!(
            v2.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0)).unwrap(),
            4
        );
        let (w, t, a): (i64, Option<i64>, Option<String>) = v2
            .query_row(
                "SELECT words,total_ms,asr_provider FROM history WHERE id='old'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((w, t, a), (7, None, None));
        assert_eq!(
            v2.query_row("SELECT input_tokens FROM usage", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
        v2.execute("UPDATE usage SET cached_tokens=3", []).unwrap();
    }

    #[test]
    fn usage_counts_retries_without_inflating_sessions_and_survives_history_deletion() {
        let dir = tmp_dir();
        let db = Db::open_in_memory(dir.clone()).unwrap();
        let mut h = row("one", Mode::Dictation, "completed", "你好世界", &now_ts());
        h.duration_secs = 12.0;
        db.upsert_history(&h).unwrap();
        db.upsert_history(&h).unwrap();
        db.record_usage_cached("MiMo", "asr", None, None, None, 12.0).unwrap();
        db.record_usage_cached("Gemini", "flash", Some(10), Some(20), None, 0.0)
            .unwrap();
        db.record_usage_cached("Gemini", "flash", Some(30), Some(5), None, 0.0)
            .unwrap();
        let s = db.usage_stats(7).unwrap();
        assert_eq!(s.completed_sessions, 1);
        assert_eq!(s.total.requests, 3);
        assert_eq!(s.total.input_tokens, 40);
        assert_eq!(s.total.output_tokens, 25);
        // ASR rows are never "unreported"; only LLM calls without usage would be.
        assert_eq!(s.total.unreported_requests, 0);
        assert_eq!(s.llm_total.unreported_requests, 0);
        assert_eq!((s.asr_total.requests, s.llm_total.requests), (1, 2));
        assert_eq!(s.asr_models.len(), 1);
        assert_eq!(s.llm_models.len(), 1);
        assert_eq!(s.llm_models[0].input_tokens, 40);
        assert_eq!(s.total.audio_secs, 12.0);
        db.delete_all_history().unwrap();
        let s = db.usage_stats(0).unwrap();
        assert_eq!(s.total.sessions, 0);
        assert_eq!(s.total.requests, 3);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn llm_without_usage_is_unreported_and_asr_is_not() {
        let dir = tmp_dir();
        let db = Db::open_in_memory(dir.clone()).unwrap();
        db.record_usage_cached("Cloudflare", "whisper", None, None, None, 5.0)
            .unwrap();
        db.record_usage_cached("Gemini", "flash", None, None, None, 0.0)
            .unwrap();
        db.record_usage_cached("Anthropic", "haiku", Some(100), Some(10), Some(80), 0.0)
            .unwrap();
        let s = db.usage_stats(0).unwrap();
        assert_eq!(s.asr_total.unreported_requests, 0);
        assert_eq!(s.llm_total.unreported_requests, 1);
        assert_eq!(s.llm_total.cached_tokens, 80);
        assert_eq!(s.asr_total.audio_secs, 5.0);
        assert!(s
            .asr_models
            .iter()
            .all(|m| m.kind == "asr" && m.unreported_requests == 0));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn sessions_latency_apps_outcomes_and_period() {
        let dir = tmp_dir();
        let db = Db::open_in_memory(dir.clone()).unwrap();
        let old = (Utc::now() - chrono::Duration::days(20)).to_rfc3339_opts(SecondsFormat::Millis, true);
        let mk = |id: &str, status: &str, ts: &str, total: Option<u32>| {
            let mut r = row(id, Mode::Dictation, status, "你好世界", ts);
            r.duration_secs = 10.0;
            r.total_ms = total;
            r.asr_ms = total.map(|t| t / 2);
            r.asr_provider = total.map(|_| "MiMo · asr".to_string());
            r
        };
        for (i, t) in [1000u32, 2000, 3000, 4000, 10_000].into_iter().enumerate() {
            db.upsert_history(&mk(&format!("c{i}"), "completed", &now_ts(), Some(t)))
                .unwrap();
        }
        db.upsert_history(&mk("old", "completed", &old, Some(500))).unwrap();
        db.upsert_history(&mk("legacy", "completed", &now_ts(), None)).unwrap();
        db.upsert_history(&mk("x", "error", &now_ts(), None)).unwrap();
        db.upsert_history(&mk("d", "dismissed", &now_ts(), None)).unwrap();
        db.upsert_history(&mk("e", "empty", &now_ts(), None)).unwrap();
        let mut t = mk("t", "completed", &now_ts(), None);
        t.source = "typeless".into();
        db.upsert_history(&t).unwrap();
        let s7 = db.usage_stats(7).unwrap();
        assert_eq!(s7.outcomes.completed, 7);
        assert_eq!(s7.outcomes.error, 1);
        assert_eq!((s7.outcomes.dismissed, s7.outcomes.empty), (1, 1));
        // only rows with timings count: 5 recent ones (the 20-day-old one is outside 7 days)
        assert_eq!(s7.latency.total.samples, 5);
        assert_eq!(s7.latency.total.median_ms, 3000);
        assert_eq!(s7.latency.total.p90_ms, 7600);
        assert_eq!(s7.latency.llm.samples, 0);
        assert!(s7.apps.iter().any(|a| a.label == "Typeless 导入"));
        assert!(s7.apps.iter().any(|a| a.label == "未知应用"));
        assert_eq!(s7.hours.iter().sum::<u64>(), 7);
        assert_eq!(s7.weekdays.iter().sum::<u64>(), 7);
        assert_eq!(s7.longest_session_secs, 10.0);
        let all = db.usage_stats(0).unwrap();
        assert_eq!(all.latency.total.samples, 6);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn learning_budget_keeps_records_whole_and_excludes_ask() {
        let dir = tmp_dir();
        let db = Db::open_in_memory(dir.clone()).unwrap();
        db.upsert_history(&row("ask", Mode::Ask, "completed", "question", &now_ts()))
            .unwrap();
        db.upsert_history(&row(
            "large",
            Mode::Dictation,
            "completed",
            &"字".repeat(40_000),
            &now_ts(),
        ))
        .unwrap();
        db.upsert_history(&row("small", Mode::Dictation, "completed", "你好", &now_ts()))
            .unwrap();
        let samples = db.learning_samples().unwrap();
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0].0, "small");
        assert_eq!(db.profile().unwrap().pending_sessions, 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn history_roundtrip_and_filters() {
        let dir = tmp_dir();
        let db = Db::open_in_memory(dir.clone()).unwrap();
        db.upsert_history(&row(
            "a",
            Mode::Dictation,
            "completed",
            "hello world",
            "2026-10-01T10:00:00.000Z",
        ))
        .unwrap();
        db.upsert_history(&row(
            "b",
            Mode::Translation,
            "completed",
            "你好 100%",
            "2026-10-02T10:00:00.000Z",
        ))
        .unwrap();
        db.upsert_history(&row("c", Mode::Ask, "error", "x", "2026-10-03T10:00:00.000Z"))
            .unwrap();

        let all = db.list_history(&q(None, None)).unwrap();
        assert_eq!(
            all.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec!["c", "b", "a"]
        );
        assert_eq!(db.list_history(&q(Some(Mode::Translation), None)).unwrap().len(), 1);
        assert_eq!(db.list_history(&q(None, Some("hello"))).unwrap().len(), 1);
        assert_eq!(db.list_history(&q(None, Some("100%"))).unwrap().len(), 1);
        assert_eq!(db.list_history(&q(None, Some("%"))).unwrap().len(), 1);
        assert_eq!(db.last_completed_text().unwrap().as_deref(), Some("你好 100%"));

        let got = db.get_history("a").unwrap().unwrap();
        assert_eq!(got.mode, Mode::Dictation);
        assert_eq!(got.words, 2);
        assert!(db.delete_history("a").unwrap());
        assert!(!db.delete_history("a").unwrap());
        assert_eq!(db.count_history().unwrap(), 2);
        db.delete_all_history().unwrap();
        assert_eq!(db.count_history().unwrap(), 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn purge_removes_old_rows_and_audio() {
        let dir = tmp_dir();
        let db = Db::open_in_memory(dir.clone()).unwrap();
        let mut old = row("old", Mode::Dictation, "completed", "old", "2020-01-01T00:00:00.000Z");
        old.audio_path = Some("old.wav".into());
        std::fs::write(dir.join("old.wav"), b"x").unwrap();
        let fresh = row("fresh", Mode::Dictation, "completed", "fresh", &now_ts());
        db.upsert_history(&old).unwrap();
        db.upsert_history(&fresh).unwrap();
        assert!(db.to_item(&old).has_audio);

        let n = db.purge_older_than(Utc::now() - chrono::Duration::days(30)).unwrap();
        assert_eq!(n, 1);
        assert!(!dir.join("old.wav").exists());
        assert_eq!(db.count_history().unwrap(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn stale_processing_becomes_error() {
        let db = Db::open_in_memory(tmp_dir()).unwrap();
        db.upsert_history(&row("p", Mode::Dictation, "processing", "", &now_ts()))
            .unwrap();
        assert_eq!(db.fail_stale_processing().unwrap(), 1);
        assert_eq!(db.get_history("p").unwrap().unwrap().status, "error");
    }

    #[test]
    fn dictionary_is_case_insensitive_unique() {
        let db = Db::open_in_memory(tmp_dir()).unwrap();
        let added = db
            .add_words(&["Typeless".into(), "typeless".into(), "MiMo".into()], "manual")
            .unwrap();
        assert_eq!(added.len(), 2);
        let again = db.add_words(&["TYPELESS".into()], "auto").unwrap();
        assert!(again.is_empty());
        assert_eq!(db.list_words().unwrap().len(), 2);

        let id = added[0].id.clone();
        let upd = db.update_word(&id, "Hoshiro").unwrap().unwrap();
        assert_eq!(upd.word, "Hoshiro");
        assert!(db.update_word(&id, "mimo").is_err());
        assert!(db.update_word("nope", "x").unwrap().is_none());
        assert_eq!(db.delete_words(&[id]).unwrap(), 1);
        assert_eq!(db.words_for_prompt(10).unwrap(), vec!["MiMo".to_string()]);
    }

    #[test]
    fn import_skips_existing() {
        let db = Db::open_in_memory(tmp_dir()).unwrap();
        db.upsert_history(&row(
            "a",
            Mode::Dictation,
            "completed",
            "one",
            "2026-10-01T10:00:00.000Z",
        ))
        .unwrap();
        let mut b = row("b", Mode::Dictation, "completed", "two", "2026-10-02T10:00:00.000Z");
        b.source = "typeless".into();
        let a2 = row("a", Mode::Dictation, "completed", "dup", "2026-10-01T10:00:00.000Z");
        let (i, s) = db.import_rows(&[a2, b]).unwrap();
        assert_eq!((i, s), (1, 1));
        assert_eq!(
            db.get_history("a").unwrap().unwrap().refined_text.as_deref(),
            Some("one")
        );
        assert_eq!(db.stat_rows().unwrap().len(), 2);
    }

    #[test]
    fn daily_stats_survive_purge_and_count_once() {
        let dir = tmp_dir();
        let db = Db::open_in_memory(dir.clone()).unwrap();
        let old_ts = (Utc::now() - chrono::Duration::days(40)).to_rfc3339_opts(SecondsFormat::Millis, true);
        let mut a = row("a", Mode::Dictation, "completed", "你好世界", &old_ts);
        a.duration_secs = 10.0;
        db.upsert_history(&a).unwrap();
        db.upsert_history(&a).unwrap(); // re-persist must not double count
                                        // Retry with the same id adjusts the day by delta rather than re-adding.
        a.words = 12;
        a.duration_secs = 14.0;
        db.upsert_history(&a).unwrap();
        db.upsert_history(&row("b", Mode::Dictation, "completed", "today", &now_ts()))
            .unwrap();
        db.upsert_history(&row("e", Mode::Dictation, "error", "x", &now_ts()))
            .unwrap();

        let rows = db.stat_rows().unwrap();
        assert_eq!(rows.len(), 2);
        let old_day = DateTime::parse_from_rfc3339(&old_ts)
            .unwrap()
            .with_timezone(&chrono::Local)
            .date_naive();
        let old = rows.iter().find(|r| r.0 == old_day).unwrap();
        assert_eq!((old.2, old.3), (12, 1));
        assert!((old.1 - 14.0).abs() < 1e-9);

        // Deleting all history leaves the aggregates intact.
        db.delete_all_history().unwrap();
        assert_eq!(db.count_history().unwrap(), 0);
        assert_eq!(db.stat_rows().unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn usage_backfills_days_without_history() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE history(id TEXT PRIMARY KEY, created_at TEXT NOT NULL, mode TEXT NOT NULL, status TEXT NOT NULL, raw_text TEXT, refined_text TEXT, selected_text TEXT, duration_secs REAL NOT NULL DEFAULT 0, app_name TEXT, bundle_id TEXT, window_title TEXT, error_message TEXT, audio_path TEXT, source TEXT NOT NULL DEFAULT 'hoshiro', words INTEGER NOT NULL DEFAULT 0);
            CREATE TABLE usage (id INTEGER PRIMARY KEY, created_at TEXT NOT NULL, provider TEXT NOT NULL, model TEXT NOT NULL, input_tokens INTEGER, output_tokens INTEGER, audio_secs REAL NOT NULL DEFAULT 0);
            INSERT INTO usage(created_at,provider,model,audio_secs) VALUES('2026-10-01T02:00:00.000Z','MiMo','asr',5.0),('2026-10-01T02:00:01.000Z','Gemini','m',0.0);
            PRAGMA user_version=3;").unwrap();
        migrate(&conn).unwrap();
        let (w, s, n): (i64, f64, i64) = conn
            .query_row("SELECT words, secs, sessions FROM daily_stats", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap();
        assert_eq!((w, n), (0, 1)); // only the ASR call counts as a session
        assert!(s >= 5.0);
    }

    #[test]
    fn migrations_on_disk_are_idempotent() {
        let dir = tmp_dir();
        let p = dir.join("t.db");
        {
            let db = Db::open(&p, dir.join("rec")).unwrap();
            db.upsert_history(&row("a", Mode::Dictation, "completed", "x", &now_ts()))
                .unwrap();
        }
        let db = Db::open(&p, dir.join("rec")).unwrap();
        assert_eq!(db.count_history().unwrap(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn timestamp_normalisation() {
        assert_eq!(
            normalize_ts("2026-10-09T18:57:31.104Z").unwrap(),
            "2026-10-09T18:57:31.104Z"
        );
        assert_eq!(
            normalize_ts("2026-10-09T20:57:31+02:00").unwrap(),
            "2026-10-09T18:57:31.000Z"
        );
        assert_eq!(normalize_ts("2026-10-09 18:57:31").unwrap(), "2026-10-09T18:57:31.000Z");
        assert!(normalize_ts("garbage").is_none());
    }
}
