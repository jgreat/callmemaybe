//! SQLite persistence for incidents and page attempts (calls and texts).
//!
//! Timestamps are stored as unix seconds so SQL comparisons are numeric.
//!
//! [`SCHEMA`] is the original schema; later changes are [`MIGRATIONS`],
//! applied in order and tracked with SQLite's `user_version`.

use std::{str::FromStr, time::Duration};

use crate::config::Channel;
use anyhow::{Context, Result};
use serde::Serialize;
use sqlx::{
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions},
    FromRow, SqlitePool,
};

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS incidents (
    id              TEXT PRIMARY KEY,
    group_key       TEXT NOT NULL,
    status          TEXT NOT NULL,          -- triggered | acknowledged | resolved
    title           TEXT NOT NULL,
    summary         TEXT NOT NULL,
    created_at      INTEGER NOT NULL,
    updated_at      INTEGER NOT NULL,
    acknowledged_at INTEGER,
    acknowledged_by TEXT,
    resolved_at     INTEGER,
    step_index      INTEGER NOT NULL DEFAULT 0,
    attempt         INTEGER NOT NULL DEFAULT 0,
    cycle           INTEGER NOT NULL DEFAULT 0,
    next_action_at  INTEGER                 -- NULL once escalation is finished
);
-- At most one open incident per alert group.
CREATE UNIQUE INDEX IF NOT EXISTS incidents_open_group
    ON incidents(group_key) WHERE status != 'resolved';
CREATE INDEX IF NOT EXISTS incidents_due
    ON incidents(next_action_at) WHERE status = 'triggered';

CREATE TABLE IF NOT EXISTS call_attempts (
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    incident_id      TEXT NOT NULL REFERENCES incidents(id),
    person           TEXT NOT NULL,
    phone            TEXT NOT NULL,
    provider_call_id TEXT,
    error            TEXT,
    created_at       INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS call_attempts_incident ON call_attempts(incident_id);
"#;

/// Schema changes after [`SCHEMA`]. Entry `i` takes `user_version` from `i`
/// to `i + 1`. Append only: never edit or reorder an entry once released.
const MIGRATIONS: &[&str] = &[
    // 1: a short incident number to reply to texts with, and the channel
    //    (call or sms) of each page attempt.
    r#"
    ALTER TABLE incidents ADD COLUMN number INTEGER;
    UPDATE incidents SET number = r.n
    FROM (SELECT id, ROW_NUMBER() OVER (ORDER BY created_at, rowid) AS n FROM incidents) AS r
    WHERE incidents.id = r.id;
    CREATE UNIQUE INDEX incidents_number ON incidents(number);
    ALTER TABLE call_attempts ADD COLUMN channel TEXT NOT NULL DEFAULT 'call';
    CREATE INDEX call_attempts_phone ON call_attempts(phone);
    "#,
    // 2: silence windows, which hold paging until they end.
    r#"
    CREATE TABLE silences (
        id         TEXT PRIMARY KEY,
        starts_at  INTEGER NOT NULL,
        ends_at    INTEGER NOT NULL,
        reason     TEXT,
        created_by TEXT NOT NULL,
        created_at INTEGER NOT NULL,
        removed_at INTEGER,          -- set when ended early
        removed_by TEXT
    );
    CREATE INDEX silences_ends ON silences(ends_at);
    "#,
];

/// Apply the migrations `pool` hasn't had yet, each in its own transaction.
async fn migrate(pool: &SqlitePool) -> Result<()> {
    for (i, sql) in MIGRATIONS.iter().enumerate() {
        let version = i as i64 + 1;
        let mut tx = pool.begin().await?;
        let current: i64 = sqlx::query_scalar("PRAGMA user_version")
            .fetch_one(&mut *tx)
            .await?;
        if current >= version {
            continue;
        }
        sqlx::raw_sql(*sql)
            .execute(&mut *tx)
            .await
            .with_context(|| format!("applying migration {version}"))?;
        // PRAGMA doesn't take bound parameters; `version` is an integer we
        // computed, not input.
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "PRAGMA user_version = {version}"
        )))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
    }
    Ok(())
}

pub mod status {
    pub const TRIGGERED: &str = "triggered";
    pub const ACKNOWLEDGED: &str = "acknowledged";
    pub const RESOLVED: &str = "resolved";
}

#[derive(Debug, Clone, FromRow, Serialize)]
pub struct Incident {
    pub id: String,
    /// Short number for SMS replies ("ACK 42"): one more than the
    /// highest so far, so unique as long as incidents aren't deleted.
    pub number: i64,
    pub group_key: String,
    pub status: String,
    pub title: String,
    pub summary: String,
    #[serde(with = "ts")]
    pub created_at: i64,
    #[serde(with = "ts")]
    pub updated_at: i64,
    #[serde(with = "ts_opt")]
    pub acknowledged_at: Option<i64>,
    pub acknowledged_by: Option<String>,
    #[serde(with = "ts_opt")]
    pub resolved_at: Option<i64>,
    pub step_index: i64,
    pub attempt: i64,
    pub cycle: i64,
    #[serde(with = "ts_opt")]
    pub next_action_at: Option<i64>,
}

#[derive(Debug, Clone, FromRow, Serialize)]
pub struct CallAttempt {
    pub id: i64,
    pub incident_id: String,
    /// `call` or `sms`.
    pub channel: String,
    pub person: String,
    pub phone: String,
    pub provider_call_id: Option<String>,
    pub error: Option<String>,
    #[serde(with = "ts")]
    pub created_at: i64,
}

/// A window during which nobody is paged. Incidents are still opened,
/// updated and resolved; their escalation just waits for the window to end.
#[derive(Debug, Clone, FromRow, Serialize)]
pub struct Silence {
    pub id: String,
    #[serde(with = "ts")]
    pub starts_at: i64,
    #[serde(with = "ts")]
    pub ends_at: i64,
    pub reason: Option<String>,
    pub created_by: String,
    #[serde(with = "ts")]
    pub created_at: i64,
    /// When it was ended early, if it was.
    #[serde(with = "ts_opt")]
    pub removed_at: Option<i64>,
    pub removed_by: Option<String>,
}

impl Silence {
    pub fn is_active(&self, now: i64) -> bool {
        self.removed_at.is_none() && self.starts_at <= now && now < self.ends_at
    }
}

/// Where an incident is in its escalation chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cursor {
    pub step_index: i64,
    pub attempt: i64,
    pub cycle: i64,
    /// `None` once escalation is finished.
    pub next_action_at: Option<i64>,
}

/// A page attempt (call or text) to record. Owned, so a failed save can be
/// kept and retried.
#[derive(Debug, Clone)]
pub struct NewCall {
    pub incident_id: String,
    pub channel: Channel,
    pub person: String,
    pub phone: String,
    pub provider_call_id: Option<String>,
    pub error: Option<String>,
    pub at: i64,
}

fn advance_query<'q>(
    id: &'q str,
    c: &Cursor,
) -> sqlx::query::Query<'q, sqlx::Sqlite, sqlx::sqlite::SqliteArguments> {
    sqlx::query(
        r#"
        UPDATE incidents
        SET step_index = ?2, attempt = ?3, cycle = ?4, next_action_at = ?5
        WHERE id = ?1 AND status = 'triggered'
        "#,
    )
    .bind(id)
    .bind(c.step_index)
    .bind(c.attempt)
    .bind(c.cycle)
    .bind(c.next_action_at)
}

#[derive(Debug, Clone)]
pub struct Db {
    pool: SqlitePool,
}

impl Db {
    pub async fn connect(path: &str) -> Result<Self> {
        let (opts, pool_opts) = if path == ":memory:" {
            // An in-memory DB lives only as long as its connection, so keep exactly one.
            (
                SqliteConnectOptions::from_str("sqlite::memory:")?,
                SqlitePoolOptions::new()
                    .max_connections(1)
                    .min_connections(1)
                    .idle_timeout(None)
                    .max_lifetime(None),
            )
        } else {
            (
                SqliteConnectOptions::new()
                    .filename(path)
                    .create_if_missing(true)
                    .journal_mode(SqliteJournalMode::Wal),
                SqlitePoolOptions::new().max_connections(4),
            )
        };
        let pool = pool_opts
            .connect_with(opts.busy_timeout(Duration::from_secs(5)))
            .await
            .with_context(|| format!("opening database {path}"))?;
        sqlx::raw_sql(SCHEMA)
            .execute(&pool)
            .await
            .context("applying schema")?;
        migrate(&pool).await.context("migrating database")?;
        Ok(Self { pool })
    }

    /// The underlying pool (used by tests to simulate database failures).
    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    pub async fn ping(&self) -> Result<()> {
        sqlx::query("SELECT 1").execute(&self.pool).await?;
        Ok(())
    }

    /// Open a new incident for `group_key`, or refresh the open one.
    /// Returns the incident and whether it was newly created.
    pub async fn upsert_firing(
        &self,
        group_key: &str,
        title: &str,
        summary: &str,
        now: i64,
    ) -> Result<(Incident, bool)> {
        let new_id = uuid::Uuid::new_v4().to_string();
        let inc: Incident = sqlx::query_as(
            r#"
            INSERT INTO incidents
                (id, number, group_key, status, title, summary, created_at, updated_at, next_action_at)
            VALUES (?1, (SELECT COALESCE(MAX(number), 0) + 1 FROM incidents),
                    ?2, 'triggered', ?3, ?4, ?5, ?5, ?5)
            ON CONFLICT(group_key) WHERE status != 'resolved'
            DO UPDATE SET title = excluded.title,
                          summary = excluded.summary,
                          updated_at = excluded.updated_at
            RETURNING *
            "#,
        )
        .bind(&new_id)
        .bind(group_key)
        .bind(title)
        .bind(summary)
        .bind(now)
        .fetch_one(&self.pool)
        .await?;
        let created = inc.id == new_id;
        Ok((inc, created))
    }

    /// Resolve the open incident for `group_key`, if any.
    pub async fn resolve_group(&self, group_key: &str, now: i64) -> Result<Option<Incident>> {
        Ok(sqlx::query_as(
            r#"
            UPDATE incidents
            SET status = 'resolved', resolved_at = ?2, updated_at = ?2, next_action_at = NULL
            WHERE group_key = ?1 AND status != 'resolved'
            RETURNING *
            "#,
        )
        .bind(group_key)
        .bind(now)
        .fetch_optional(&self.pool)
        .await?)
    }

    /// Acknowledge a triggered incident. Returns `None` if it doesn't exist
    /// or is not currently triggered.
    pub async fn acknowledge(&self, id: &str, by: &str, now: i64) -> Result<Option<Incident>> {
        Ok(sqlx::query_as(
            r#"
            UPDATE incidents
            SET status = 'acknowledged', acknowledged_at = ?2, acknowledged_by = ?3,
                updated_at = ?2, next_action_at = NULL
            WHERE id = ?1 AND status = 'triggered'
            RETURNING *
            "#,
        )
        .bind(id)
        .bind(now)
        .bind(by)
        .fetch_optional(&self.pool)
        .await?)
    }

    /// Resolve an incident by id. Returns `None` if missing or already resolved.
    pub async fn resolve(&self, id: &str, now: i64) -> Result<Option<Incident>> {
        Ok(sqlx::query_as(
            r#"
            UPDATE incidents
            SET status = 'resolved', resolved_at = ?2, updated_at = ?2, next_action_at = NULL
            WHERE id = ?1 AND status != 'resolved'
            RETURNING *
            "#,
        )
        .bind(id)
        .bind(now)
        .fetch_optional(&self.pool)
        .await?)
    }

    pub async fn get(&self, id: &str) -> Result<Option<Incident>> {
        Ok(sqlx::query_as("SELECT * FROM incidents WHERE id = ?1")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?)
    }

    pub async fn get_by_number(&self, number: i64) -> Result<Option<Incident>> {
        Ok(sqlx::query_as("SELECT * FROM incidents WHERE number = ?1")
            .bind(number)
            .fetch_optional(&self.pool)
            .await?)
    }

    /// Triggered incidents that `phone` has been paged about, by call or
    /// text, lowest number first. Pages that failed to send don't count.
    pub async fn triggered_paged_to(&self, phone: &str) -> Result<Vec<Incident>> {
        Ok(sqlx::query_as(
            r#"
            SELECT * FROM incidents
            WHERE status = 'triggered'
              AND id IN (SELECT incident_id FROM call_attempts
                         WHERE phone = ?1 AND error IS NULL)
            ORDER BY number
            "#,
        )
        .bind(phone)
        .fetch_all(&self.pool)
        .await?)
    }

    pub async fn list(&self, open_only: bool, limit: i64) -> Result<Vec<Incident>> {
        let sql = if open_only {
            "SELECT * FROM incidents WHERE status != 'resolved' ORDER BY created_at DESC LIMIT ?1"
        } else {
            "SELECT * FROM incidents ORDER BY created_at DESC LIMIT ?1"
        };
        Ok(sqlx::query_as(sql)
            .bind(limit)
            .fetch_all(&self.pool)
            .await?)
    }

    /// Triggered incidents whose next escalation action is due.
    pub async fn due(&self, now: i64) -> Result<Vec<Incident>> {
        Ok(sqlx::query_as(
            r#"
            SELECT * FROM incidents
            WHERE status = 'triggered' AND next_action_at IS NOT NULL AND next_action_at <= ?1
            ORDER BY next_action_at
            "#,
        )
        .bind(now)
        .fetch_all(&self.pool)
        .await?)
    }

    /// Persist escalation progress. No-op if the incident was acked/resolved meanwhile.
    pub async fn advance(&self, id: &str, cursor: &Cursor) -> Result<()> {
        advance_query(id, cursor).execute(&self.pool).await?;
        Ok(())
    }

    /// Record a placed call and advance the incident's cursor in one
    /// transaction, so a crash or error can't leave the call recorded while
    /// the incident is still due (which would re-dial the same person).
    /// The call is always recorded; the cursor only moves if the incident is
    /// still triggered.
    pub async fn record_call_and_advance(&self, call: &NewCall, cursor: &Cursor) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            r#"
            INSERT INTO call_attempts
                (incident_id, channel, person, phone, provider_call_id, error, created_at)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
            "#,
        )
        .bind(&call.incident_id)
        .bind(call.channel.as_str())
        .bind(&call.person)
        .bind(&call.phone)
        .bind(&call.provider_call_id)
        .bind(&call.error)
        .bind(call.at)
        .execute(&mut *tx)
        .await?;
        advance_query(&call.incident_id, cursor)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Start a silence that lasts from `now` until `ends_at`.
    pub async fn create_silence(
        &self,
        ends_at: i64,
        reason: Option<&str>,
        by: &str,
        now: i64,
    ) -> Result<Silence> {
        Ok(sqlx::query_as(
            r#"
            INSERT INTO silences (id, starts_at, ends_at, reason, created_by, created_at)
            VALUES (?1, ?2, ?3, ?4, ?5, ?2)
            RETURNING *
            "#,
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(now)
        .bind(ends_at)
        .bind(reason)
        .bind(by)
        .fetch_one(&self.pool)
        .await?)
    }

    /// The active silence that ends last, if paging is silenced at `now`.
    pub async fn active_silence(&self, now: i64) -> Result<Option<Silence>> {
        Ok(sqlx::query_as(
            r#"
            SELECT * FROM silences
            WHERE removed_at IS NULL AND starts_at <= ?1 AND ends_at > ?1
            ORDER BY ends_at DESC
            LIMIT 1
            "#,
        )
        .bind(now)
        .fetch_optional(&self.pool)
        .await?)
    }

    /// Active silences, or with `all` every silence, newest first.
    pub async fn list_silences(&self, all: bool, now: i64, limit: i64) -> Result<Vec<Silence>> {
        let sql = if all {
            "SELECT * FROM silences ORDER BY created_at DESC, rowid DESC LIMIT ?2"
        } else {
            r#"SELECT * FROM silences
               WHERE removed_at IS NULL AND starts_at <= ?1 AND ends_at > ?1
               ORDER BY created_at DESC, rowid DESC LIMIT ?2"#
        };
        Ok(sqlx::query_as(sql)
            .bind(now)
            .bind(limit)
            .fetch_all(&self.pool)
            .await?)
    }

    pub async fn get_silence(&self, id: &str) -> Result<Option<Silence>> {
        Ok(sqlx::query_as("SELECT * FROM silences WHERE id = ?1")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?)
    }

    /// End a silence now. Returns `None` if it doesn't exist or has
    /// already ended.
    pub async fn remove_silence(&self, id: &str, by: &str, now: i64) -> Result<Option<Silence>> {
        Ok(sqlx::query_as(
            r#"
            UPDATE silences SET removed_at = ?2, removed_by = ?3
            WHERE id = ?1 AND removed_at IS NULL AND ends_at > ?2
            RETURNING *
            "#,
        )
        .bind(id)
        .bind(now)
        .bind(by)
        .fetch_optional(&self.pool)
        .await?)
    }

    pub async fn calls_for(&self, incident_id: &str) -> Result<Vec<CallAttempt>> {
        Ok(
            sqlx::query_as("SELECT * FROM call_attempts WHERE incident_id = ?1 ORDER BY id")
                .bind(incident_id)
                .fetch_all(&self.pool)
                .await?,
        )
    }
}

/// Serialize unix seconds as an RFC 3339 time, like the stored timestamps.
pub fn serialize_ts<S: serde::Serializer>(v: &i64, s: S) -> Result<S::Ok, S::Error> {
    ts::serialize(v, s)
}

fn rfc3339(secs: i64) -> String {
    jiff::Timestamp::from_second(secs)
        .unwrap_or_default()
        .display_with_offset(jiff::tz::Offset::UTC)
        .to_string()
}

mod ts {
    pub fn serialize<S: serde::Serializer>(v: &i64, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&super::rfc3339(*v))
    }
}

mod ts_opt {
    pub fn serialize<S: serde::Serializer>(v: &Option<i64>, s: S) -> Result<S::Ok, S::Error> {
        match v {
            Some(v) => s.serialize_some(&super::rfc3339(*v)),
            None => s.serialize_none(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc3339_format_is_stable() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00+00:00");
        assert_eq!(rfc3339(1_767_625_200), "2026-01-05T15:00:00+00:00");
    }

    #[tokio::test]
    async fn dedups_open_incidents_per_group() {
        let db = Db::connect(":memory:").await.unwrap();
        let (a, created_a) = db.upsert_firing("g1", "t", "s", 100).await.unwrap();
        let (b, created_b) = db.upsert_firing("g1", "t2", "s2", 200).await.unwrap();
        assert!(created_a);
        assert!(!created_b);
        assert_eq!(a.id, b.id);
        assert_eq!(b.title, "t2");
        assert_eq!(
            b.next_action_at,
            Some(100),
            "refresh must not reset escalation"
        );

        let resolved = db.resolve_group("g1", 300).await.unwrap().unwrap();
        assert_eq!(resolved.status, status::RESOLVED);

        // After resolution the same group opens a fresh incident.
        let (c, created_c) = db.upsert_firing("g1", "t", "s", 400).await.unwrap();
        assert!(created_c);
        assert_ne!(c.id, a.id);
    }

    #[tokio::test]
    async fn records_call_and_advances_together() {
        let db = Db::connect(":memory:").await.unwrap();
        let (a, _) = db.upsert_firing("g1", "t", "s", 100).await.unwrap();
        let call = NewCall {
            incident_id: a.id.clone(),
            channel: Channel::Call,
            person: "alice".into(),
            phone: "+15550000001".into(),
            provider_call_id: Some("CA1".into()),
            error: None,
            at: 110,
        };
        let cursor = Cursor {
            step_index: 0,
            attempt: 1,
            cycle: 0,
            next_action_at: Some(410),
        };
        db.record_call_and_advance(&call, &cursor).await.unwrap();
        let a = db.get(&a.id).await.unwrap().unwrap();
        assert_eq!((a.attempt, a.next_action_at), (1, Some(410)));
        assert_eq!(db.calls_for(&a.id).await.unwrap().len(), 1);

        // Acked meanwhile: the call is still recorded, the cursor doesn't move.
        db.acknowledge(&a.id, "alice", 120).await.unwrap();
        let later = Cursor {
            attempt: 2,
            next_action_at: Some(999),
            ..cursor
        };
        db.record_call_and_advance(&NewCall { at: 130, ..call }, &later)
            .await
            .unwrap();
        let a = db.get(&a.id).await.unwrap().unwrap();
        assert_eq!((a.attempt, a.next_action_at), (1, None));
        assert_eq!(db.calls_for(&a.id).await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn numbers_incidents_and_finds_pages_by_phone() {
        let db = Db::connect(":memory:").await.unwrap();
        let (a, _) = db.upsert_firing("g1", "t", "s", 100).await.unwrap();
        let (b, _) = db.upsert_firing("g2", "t", "s", 100).await.unwrap();
        let (a2, _) = db.upsert_firing("g1", "t", "s", 200).await.unwrap();
        assert_eq!((a.number, b.number, a2.number), (1, 2, 1));
        assert_eq!(db.get_by_number(2).await.unwrap().unwrap().id, b.id);
        assert!(db.get_by_number(3).await.unwrap().is_none());

        let page = |id: &str, channel, phone: &str| NewCall {
            incident_id: id.into(),
            channel,
            person: "p".into(),
            phone: phone.into(),
            provider_call_id: None,
            error: None,
            at: 110,
        };
        let cursor = Cursor {
            step_index: 0,
            attempt: 1,
            cycle: 0,
            next_action_at: Some(400),
        };
        let failed = NewCall {
            error: Some("undeliverable".into()),
            ..page(&b.id, Channel::Sms, "+1")
        };
        for call in [
            page(&a.id, Channel::Sms, "+1"),
            page(&a.id, Channel::Call, "+1"),
            page(&b.id, Channel::Call, "+2"),
            failed,
        ] {
            db.record_call_and_advance(&call, &cursor).await.unwrap();
        }
        let ids = |v: Vec<Incident>| v.into_iter().map(|i| i.id).collect::<Vec<_>>();
        assert_eq!(
            ids(db.triggered_paged_to("+1").await.unwrap()),
            std::slice::from_ref(&a.id)
        );
        assert_eq!(db.calls_for(&a.id).await.unwrap()[0].channel, "sms");

        db.acknowledge(&a.id, "x", 120).await.unwrap();
        assert!(db.triggered_paged_to("+1").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn migrates_existing_database() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::raw_sql(SCHEMA).execute(&pool).await.unwrap();
        for (id, created) in [("b", 200), ("a", 100)] {
            sqlx::query(
                "INSERT INTO incidents (id, group_key, status, title, summary, created_at, updated_at)
                 VALUES (?1, ?1, 'triggered', 't', 's', ?2, ?2)",
            )
            .bind(id)
            .bind(created)
            .execute(&pool)
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO call_attempts (incident_id, person, phone, created_at) VALUES ('a', 'p', '+1', 1)",
        )
        .execute(&pool)
        .await
        .unwrap();

        migrate(&pool).await.unwrap();
        migrate(&pool).await.unwrap(); // idempotent
        let db = Db { pool };
        // Existing incidents are numbered by creation time.
        assert_eq!(db.get("a").await.unwrap().unwrap().number, 1);
        assert_eq!(db.get("b").await.unwrap().unwrap().number, 2);
        assert_eq!(db.calls_for("a").await.unwrap()[0].channel, "call");
        let (c, _) = db.upsert_firing("c", "t", "s", 300).await.unwrap();
        assert_eq!(c.number, 3);
    }

    #[tokio::test]
    async fn ack_only_from_triggered() {
        let db = Db::connect(":memory:").await.unwrap();
        let (a, _) = db.upsert_firing("g1", "t", "s", 100).await.unwrap();
        let acked = db.acknowledge(&a.id, "alice", 150).await.unwrap().unwrap();
        assert_eq!(acked.status, status::ACKNOWLEDGED);
        assert_eq!(acked.next_action_at, None);
        assert!(db.acknowledge(&a.id, "bob", 160).await.unwrap().is_none());
        assert!(db.due(10_000).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn silences_are_active_until_they_end_or_are_removed() {
        let db = Db::connect(":memory:").await.unwrap();
        assert!(db.active_silence(100).await.unwrap().is_none());
        let short = db.create_silence(200, None, "api", 100).await.unwrap();
        let long = db
            .create_silence(300, Some("maint"), "alice", 100)
            .await
            .unwrap();
        // The one that ends last decides how long paging is held.
        assert_eq!(db.active_silence(150).await.unwrap().unwrap().id, long.id);
        assert_eq!(db.list_silences(false, 150, 50).await.unwrap().len(), 2);
        // `short` expires at 200; only `long` is active after that.
        let active = db.list_silences(false, 200, 50).await.unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].id, long.id);
        // An expired silence can't be removed.
        assert!(db
            .remove_silence(&short.id, "bob", 250)
            .await
            .unwrap()
            .is_none());
        let removed = db
            .remove_silence(&long.id, "bob", 250)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(removed.removed_at, Some(250));
        assert_eq!(removed.removed_by.as_deref(), Some("bob"));
        assert!(!removed.is_active(260));
        assert!(db.active_silence(260).await.unwrap().is_none());
        // Removing twice is refused.
        assert!(db
            .remove_silence(&long.id, "bob", 260)
            .await
            .unwrap()
            .is_none());
        assert_eq!(db.list_silences(true, 260, 50).await.unwrap().len(), 2);
    }
}
