use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{Row, SqlitePool};

use super::counter::UsageDelta;

const CREATE_TABLE: &str = r#"
CREATE TABLE IF NOT EXISTS traffic_usage (
    bucket_start INTEGER NOT NULL,
    target TEXT NOT NULL,
    protocol TEXT NOT NULL,

    upload_bytes INTEGER NOT NULL DEFAULT 0,
    download_bytes INTEGER NOT NULL DEFAULT 0,
    request_count INTEGER NOT NULL DEFAULT 0,

    PRIMARY KEY (bucket_start, target, protocol)
)
"#;

const CREATE_INDEX: &str = r#"
CREATE INDEX IF NOT EXISTS idx_traffic_target_time
ON traffic_usage (target, bucket_start)
"#;

const UPSERT: &str = r#"
INSERT INTO traffic_usage
    (bucket_start, target, protocol, upload_bytes, download_bytes, request_count)
VALUES (?, ?, ?, ?, ?, ?)
ON CONFLICT (bucket_start, target, protocol) DO UPDATE SET
    upload_bytes = upload_bytes + excluded.upload_bytes,
    download_bytes = download_bytes + excluded.download_bytes,
    request_count = request_count + excluded.request_count
"#;

#[derive(Debug, Clone)]
pub struct TrafficStore {
    pool: SqlitePool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GroupBy {
    Target,
    Protocol,
    #[default]
    None,
}

impl GroupBy {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.to_ascii_lowercase().as_str() {
            "target" | "targets" => Some(Self::Target),
            "protocol" | "protocols" => Some(Self::Protocol),
            "none" | "total" => Some(Self::None),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Target => "target",
            Self::Protocol => "protocol",
            Self::None => "none",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageTotals {
    pub upload_bytes: u64,
    pub download_bytes: u64,
    pub total_bytes: u64,
    pub requests: u64,
}

impl UsageTotals {
    pub fn add(&mut self, upload: u64, download: u64, requests: u64) {
        self.upload_bytes = self.upload_bytes.saturating_add(upload);
        self.download_bytes = self.download_bytes.saturating_add(download);
        self.total_bytes = self
            .total_bytes
            .saturating_add(upload)
            .saturating_add(download);
        self.requests = self.requests.saturating_add(requests);
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageRow {
    pub key: String,
    pub upload_bytes: u64,
    pub download_bytes: u64,
    pub total_bytes: u64,
    pub requests: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrafficReport {
    pub period: String,
    pub since: i64,
    pub until: i64,
    pub group_by: GroupBy,
    pub totals: UsageTotals,
    pub rows: Vec<UsageRow>,
    pub generated_at: i64,
}

impl TrafficStore {
    pub async fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            tokio::fs::create_dir_all(parent)
                .await
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .busy_timeout(Duration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(options)
            .await
            .with_context(|| format!("failed to open traffic database {}", path.display()))?;
        sqlx::query(CREATE_TABLE).execute(&pool).await?;
        sqlx::query(CREATE_INDEX).execute(&pool).await?;
        Ok(Self { pool })
    }

    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    pub async fn write_batch(&self, deltas: &[UsageDelta]) -> Result<()> {
        if deltas.is_empty() {
            return Ok(());
        }
        let mut tx = self.pool.begin().await?;
        for delta in deltas {
            sqlx::query(UPSERT)
                .bind(delta.bucket_start)
                .bind(&delta.target)
                .bind(delta.protocol.as_str())
                .bind(delta.upload_bytes as i64)
                .bind(delta.download_bytes as i64)
                .bind(delta.requests as i64)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Query aggregated usage. `since = 0` means all retained history.
    pub async fn report(
        &self,
        period: &str,
        since: i64,
        until: i64,
        target: Option<&str>,
        group_by: GroupBy,
    ) -> Result<TrafficReport> {
        let rows = if let Some(target) = target {
            sqlx::query(
                r#"
                SELECT target, protocol,
                       COALESCE(SUM(upload_bytes), 0) AS upload_bytes,
                       COALESCE(SUM(download_bytes), 0) AS download_bytes,
                       COALESCE(SUM(request_count), 0) AS request_count
                FROM traffic_usage
                WHERE bucket_start >= ? AND bucket_start < ? AND target = ?
                GROUP BY target, protocol
                "#,
            )
            .bind(since)
            .bind(until)
            .bind(target)
            .fetch_all(&self.pool)
            .await?
        } else {
            sqlx::query(
                r#"
                SELECT target, protocol,
                       COALESCE(SUM(upload_bytes), 0) AS upload_bytes,
                       COALESCE(SUM(download_bytes), 0) AS download_bytes,
                       COALESCE(SUM(request_count), 0) AS request_count
                FROM traffic_usage
                WHERE bucket_start >= ? AND bucket_start < ?
                GROUP BY target, protocol
                "#,
            )
            .bind(since)
            .bind(until)
            .fetch_all(&self.pool)
            .await?
        };

        let mut totals = UsageTotals::default();
        let mut groups: HashMap<String, UsageTotals> = HashMap::new();
        for row in rows {
            let target: String = row.get("target");
            let protocol: String = row.get("protocol");
            let upload = row.get::<i64, _>("upload_bytes").max(0) as u64;
            let download = row.get::<i64, _>("download_bytes").max(0) as u64;
            let requests = row.get::<i64, _>("request_count").max(0) as u64;
            totals.add(upload, download, requests);

            let key = match group_by {
                GroupBy::Target => Some(target),
                GroupBy::Protocol => Some(protocol),
                GroupBy::None => None,
            };
            if let Some(key) = key {
                groups
                    .entry(key)
                    .or_default()
                    .add(upload, download, requests);
            }
        }

        let mut rows: Vec<UsageRow> = groups
            .into_iter()
            .map(|(key, usage)| UsageRow {
                key,
                upload_bytes: usage.upload_bytes,
                download_bytes: usage.download_bytes,
                total_bytes: usage.total_bytes,
                requests: usage.requests,
            })
            .collect();
        rows.sort_by(|a, b| {
            b.total_bytes
                .cmp(&a.total_bytes)
                .then_with(|| a.key.cmp(&b.key))
        });

        Ok(TrafficReport {
            period: period.to_string(),
            since,
            until,
            group_by,
            totals,
            rows,
            generated_at: chrono::Utc::now().timestamp(),
        })
    }

    pub async fn cleanup_before(&self, bucket_start: i64) -> Result<u64> {
        let result = sqlx::query("DELETE FROM traffic_usage WHERE bucket_start < ?")
            .bind(bucket_start)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::traffic::counter::Protocol;
    use tempfile::tempdir;

    #[tokio::test]
    async fn writes_and_aggregates() {
        let dir = tempdir().unwrap();
        let store = TrafficStore::open(&dir.path().join("traffic.db"))
            .await
            .unwrap();
        let deltas = vec![
            UsageDelta {
                bucket_start: 60,
                target: "a.example".into(),
                protocol: Protocol::Http,
                upload_bytes: 10,
                download_bytes: 20,
                requests: 1,
            },
            UsageDelta {
                bucket_start: 120,
                target: "a.example".into(),
                protocol: Protocol::Http,
                upload_bytes: 5,
                download_bytes: 7,
                requests: 2,
            },
            UsageDelta {
                bucket_start: 60,
                target: "b.example".into(),
                protocol: Protocol::Sse,
                upload_bytes: 1,
                download_bytes: 100,
                requests: 1,
            },
        ];
        store.write_batch(&deltas).await.unwrap();
        // A second batch for the same primary key must add, not replace.
        store.write_batch(&deltas[..1]).await.unwrap();

        let report = store
            .report("all", 0, 1_000, None, GroupBy::Target)
            .await
            .unwrap();
        assert_eq!(report.totals.upload_bytes, 26);
        assert_eq!(report.totals.download_bytes, 147);
        assert_eq!(report.totals.requests, 5);
        assert_eq!(report.rows.len(), 2);
        assert_eq!(report.rows[0].key, "b.example");
        assert_eq!(report.rows[0].total_bytes, 101);
    }

    #[tokio::test]
    async fn filters_by_target_and_groups_by_protocol() {
        let dir = tempdir().unwrap();
        let store = TrafficStore::open(&dir.path().join("traffic.db"))
            .await
            .unwrap();
        store
            .write_batch(&[
                UsageDelta {
                    bucket_start: 60,
                    target: "a.example".into(),
                    protocol: Protocol::Http,
                    upload_bytes: 1,
                    download_bytes: 1,
                    requests: 1,
                },
                UsageDelta {
                    bucket_start: 60,
                    target: "a.example".into(),
                    protocol: Protocol::Sse,
                    upload_bytes: 2,
                    download_bytes: 2,
                    requests: 1,
                },
                UsageDelta {
                    bucket_start: 60,
                    target: "b.example".into(),
                    protocol: Protocol::Http,
                    upload_bytes: 4,
                    download_bytes: 4,
                    requests: 1,
                },
            ])
            .await
            .unwrap();

        let report = store
            .report("all", 0, 1_000, Some("a.example"), GroupBy::Protocol)
            .await
            .unwrap();
        assert_eq!(report.rows.len(), 2);
        assert_eq!(report.totals.total_bytes, 6);
    }
}
