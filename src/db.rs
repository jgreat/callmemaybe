//! SQLite persistence for incidents and call attempts.
//!
//! Timestamps are stored as unix seconds so SQL comparisons are numeric.

use std::{str::FromStr, time::Duration};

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

pub mod status {
    pub const TRIGGERED: &str = "triggered";
    pub const ACKNOWLEDGED: &str = "acknowledged";
    pub const RESOLVED: &str = "resolved";
}

#[derive(Debug, Clone, FromRow, Serialize)]
pub struct Incident {
    pub id: String,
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
    pub person: String,
    pub phone: String,
    pub provider_call_id: Option<String>,
    pub error: Option<String>,
    #[serde(with = "ts")]
    pub created_at: i64,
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

/// A call attempt to record. Owned, so a failed save can be kept and retried.
#[derive(Debug, Clone)]
pub struct NewCall {
    pub incident_id: String,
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
                (id, group_key, status, title, summary, created_at, updated_at, next_action_at)
            VALUES (?1, ?2, 'triggered', ?3, ?4, ?5, ?5, ?5)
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
            INSERT INTO call_attempts (incident_id, person, phone, provider_call_id, error, created_at)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6)
            "#,
        )
        .bind(&call.incident_id)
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

    pub async fn calls_for(&self, incident_id: &str) -> Result<Vec<CallAttempt>> {
        Ok(
            sqlx::query_as("SELECT * FROM call_attempts WHERE incident_id = ?1 ORDER BY id")
                .bind(incident_id)
                .fetch_all(&self.pool)
                .await?,
        )
    }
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
    async fn ack_only_from_triggered() {
        let db = Db::connect(":memory:").await.unwrap();
        let (a, _) = db.upsert_firing("g1", "t", "s", 100).await.unwrap();
        let acked = db.acknowledge(&a.id, "alice", 150).await.unwrap().unwrap();
        assert_eq!(acked.status, status::ACKNOWLEDGED);
        assert_eq!(acked.next_action_at, None);
        assert!(db.acknowledge(&a.id, "bob", 160).await.unwrap().is_none());
        assert!(db.due(10_000).await.unwrap().is_empty());
    }
}
