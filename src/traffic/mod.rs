pub mod counter;
pub mod storage;
pub mod stream;

use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Result};
use chrono::{Datelike, Local, TimeZone};
use tokio::sync::watch;
use tokio::task::JoinHandle;

pub use counter::{
    ActiveGauges, ActiveGuard, LiveSnapshot, Protocol, TrafficCollector, TrafficHandle,
};
pub use storage::{GroupBy, TrafficReport, TrafficStore, UsageRow, UsageTotals};

/// Coordinates the in-memory collector and the SQLite persistence layer.
#[derive(Debug)]
pub struct Traffic {
    pub collector: TrafficCollector,
    store: Option<Arc<TrafficStore>>,
    retention_days: u64,
}

impl Traffic {
    pub fn new(
        collector: TrafficCollector,
        store: Option<Arc<TrafficStore>>,
        retention_days: u64,
    ) -> Self {
        Self {
            collector,
            store,
            retention_days,
        }
    }

    pub fn persistence_enabled(&self) -> bool {
        self.store.is_some()
    }

    pub fn record_request(&self, target: &str, protocol: Protocol) -> (TrafficHandle, ActiveGuard) {
        self.collector.record_request(target, protocol)
    }

    pub fn live_snapshot(&self) -> LiveSnapshot {
        self.collector.live_snapshot()
    }

    pub fn gauges(&self) -> ActiveGauges {
        self.collector.gauges()
    }

    /// Drain and persist all pending counters. Called before queries, on a
    /// timer, and during graceful shutdown.
    pub async fn flush_now(&self) -> Result<()> {
        let deltas = self.collector.flush_pending();
        if deltas.is_empty() {
            return Ok(());
        }
        let Some(store) = &self.store else {
            return Ok(());
        };
        if let Err(error) = store.write_batch(&deltas).await {
            self.collector.restore_pending(deltas);
            return Err(error);
        }
        Ok(())
    }

    pub async fn report(
        &self,
        period: &TimeRange,
        target: Option<&str>,
        group_by: GroupBy,
    ) -> Result<TrafficReport> {
        let Some(store) = &self.store else {
            bail!("traffic persistence is disabled in the gateway configuration");
        };
        self.flush_now().await?;
        store
            .report(&period.label, period.since, period.until, target, group_by)
            .await
    }

    pub async fn cleanup(&self) -> Result<u64> {
        let Some(store) = &self.store else {
            return Ok(0);
        };
        let cutoff = chrono::Utc::now().timestamp() - (self.retention_days as i64 * 86_400);
        let cutoff = cutoff.div_euclid(60) * 60;
        store.cleanup_before(cutoff).await
    }

    /// Spawn the periodic flush/cleanup task. The task performs a final flush
    /// when the shutdown watch is set to `true`.
    pub fn spawn_flush_task(
        self: &Arc<Self>,
        flush_interval: Duration,
        mut shutdown: watch::Receiver<bool>,
    ) -> JoinHandle<()> {
        let traffic = Arc::clone(self);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(flush_interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await;

            if traffic.persistence_enabled() {
                if let Err(error) = traffic.cleanup().await {
                    tracing::warn!(%error, "traffic retention cleanup failed");
                }
            }
            let mut next_cleanup = tokio::time::Instant::now() + Duration::from_secs(86_400);

            loop {
                tokio::select! {
                    _ = ticker.tick() => {
                        if let Err(error) = traffic.flush_now().await {
                            tracing::warn!(%error, "traffic flush failed; batch restored for retry");
                        }
                        if tokio::time::Instant::now() >= next_cleanup {
                            if let Err(error) = traffic.cleanup().await {
                                tracing::warn!(%error, "traffic retention cleanup failed");
                            }
                            next_cleanup = tokio::time::Instant::now() + Duration::from_secs(86_400);
                        }
                    }
                    result = shutdown.changed() => {
                        if result.is_err() || *shutdown.borrow() {
                            if let Err(error) = traffic.flush_now().await {
                                tracing::error!(%error, "final traffic flush failed");
                            }
                            break;
                        }
                    }
                }
            }
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimeRange {
    pub since: i64,
    pub until: i64,
    pub label: String,
}

/// Resolve CLI/API period strings using the server's local timezone.
///
/// Accepted forms: `today`, `month`, `all`, `1h`, `24h`, `7d`, `30d`.
pub fn resolve_period(raw: &str) -> Result<TimeRange> {
    let raw = raw.trim().to_ascii_lowercase();
    let now = Local::now();
    let until = now.timestamp();

    let (since, label) = match raw.as_str() {
        "" | "today" | "day" => {
            let midnight = Local
                .with_ymd_and_hms(now.year(), now.month(), now.day(), 0, 0, 0)
                .single()
                .ok_or_else(|| anyhow::anyhow!("could not resolve local midnight"))?;
            (midnight.timestamp(), "today".to_string())
        }
        "month" => {
            let first = Local
                .with_ymd_and_hms(now.year(), now.month(), 1, 0, 0, 0)
                .single()
                .ok_or_else(|| anyhow::anyhow!("could not resolve the first day of the month"))?;
            (first.timestamp(), "month".to_string())
        }
        "all" => (0, "all".to_string()),
        other => {
            let (number, unit) = other
                .split_at_checked(other.len().saturating_sub(1))
                .ok_or_else(|| anyhow::anyhow!("invalid period: {other}"))?;
            if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
                bail!("invalid period {other:?}; use today, month, all, 1h, 24h or 7d");
            }
            let value: i64 = number
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid period: {other}"))?;
            if value <= 0 || value > 3650 {
                bail!("period must be between 1 and 3650 units");
            }
            let seconds = match unit {
                "h" => value * 3600,
                "d" => value * 86_400,
                _ => bail!("invalid period unit in {other:?}; use h or d"),
            };
            (now.timestamp() - seconds, other.to_string())
        }
    };

    Ok(TimeRange {
        since,
        until,
        label,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn period_parsing() {
        let today = resolve_period("today").unwrap();
        assert!(today.since <= today.until);
        let hour = resolve_period("1h").unwrap();
        assert_eq!(hour.until - hour.since, 3600);
        let all = resolve_period("all").unwrap();
        assert_eq!(all.since, 0);
        assert!(resolve_period("0d").is_err());
        assert!(resolve_period("1w").is_err());
        assert!(resolve_period("abc").is_err());
    }
}
