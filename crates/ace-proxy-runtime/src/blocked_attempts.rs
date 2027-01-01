//! Best-effort dashboard statistics, deliberately off the block-response path.
//! No polling, timers, per-request tasks, or shutdown persistence guarantees.
//! Never stores URLs, domains, or browsing history.

use std::collections::HashMap;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};
use std::time::Duration;

use chrono::Timelike;
use tokio::sync::Notify;
use uuid::Uuid;

use ace_db::EngineDB;

const BATCH_DEBOUNCE: Duration = Duration::from_millis(500);

#[derive(Debug, Default, PartialEq, Eq)]
struct MetricsBatch {
    blocked_total: u64,
    blocked_by_block: HashMap<Uuid, u64>,
    resistance_interventions: u64,
}

impl MetricsBatch {
    fn is_empty(&self) -> bool {
        self.blocked_total == 0
            && self.blocked_by_block.is_empty()
            && self.resistance_interventions == 0
    }
}

#[derive(Default)]
pub struct BlockedAttemptRecorder {
    pending: AtomicU64,
    pending_resistance: AtomicU64,
    pending_by_block: Mutex<HashMap<Uuid, u64>>,
    notification: Notify,
}

impl BlockedAttemptRecorder {
    /// Never wait for SQLite before denying a request.
    pub fn record(&self) {
        self.record_block(None);
    }

    /// Record a blocked attempt, optionally attributing it to the matching Network Block ID.
    pub fn record_block(&self, block_id: Option<Uuid>) {
        if let Some(id) = block_id
            && let Ok(mut map) = self.pending_by_block.lock()
        {
            *map.entry(id).or_insert(0) += 1;
        }
        // Wake the single worker only when an empty batch becomes nonempty.
        // Notify retains a permit even if the worker is currently writing.
        let prev_blocks = self.pending.fetch_add(1, Ordering::Relaxed);
        if prev_blocks == 0 && self.pending_resistance.load(Ordering::Relaxed) == 0 {
            self.notification.notify_one();
        }
    }

    /// Record one Resistance Mode script injection into a top-level HTML document.
    pub fn record_resistance_intervention(&self) {
        let prev_res = self.pending_resistance.fetch_add(1, Ordering::Relaxed);
        if prev_res == 0 && self.pending.load(Ordering::Relaxed) == 0 {
            self.notification.notify_one();
        }
    }

    async fn next_metrics_batch(&self) -> MetricsBatch {
        self.next_metrics_batch_with_debounce(BATCH_DEBOUNCE).await
    }

    async fn next_metrics_batch_with_debounce(&self, debounce: Duration) -> MetricsBatch {
        loop {
            self.notification.notified().await;
            if !debounce.is_zero() {
                tokio::time::sleep(debounce).await;
            }
            let blocked_total = self.pending.swap(0, Ordering::Relaxed);
            let resistance_interventions = self.pending_resistance.swap(0, Ordering::Relaxed);
            let blocked_by_block = self
                .pending_by_block
                .lock()
                .map(|mut map| std::mem::take(&mut *map))
                .unwrap_or_default();
            let batch = MetricsBatch {
                blocked_total,
                blocked_by_block,
                resistance_interventions,
            };
            if !batch.is_empty() {
                return batch;
            }
        }
    }

    /// Run once per proxy lifetime. Lost statistics on DB failure or shutdown
    /// are acceptable; enforcement must never depend on this worker.
    pub async fn persist(self: Arc<Self>, db: Arc<EngineDB>) {
        loop {
            let batch = self.next_metrics_batch().await;
            let db = Arc::clone(&db);
            let result = tokio::task::spawn_blocking(move || {
                let now = chrono::Local::now();
                let date = now.date_naive();
                let hour = now.hour() as u8;
                // Daily dashboard columns are i32; saturate rather than overflow.
                let total_blocked = i32::try_from(batch.blocked_total).unwrap_or(i32::MAX);
                let resistance =
                    i32::try_from(batch.resistance_interventions).unwrap_or(i32::MAX);
                let by_block: Vec<(Uuid, i32)> = batch
                    .blocked_by_block
                    .into_iter()
                    .map(|(id, count)| (id, i32::try_from(count).unwrap_or(i32::MAX)))
                    .collect();
                db.record_metrics_batch(date, hour, total_blocked, &by_block, resistance)
            })
            .await;

            match result {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    tracing::warn!(%error, "could not persist dashboard metrics");
                }
                Err(error) => {
                    tracing::warn!(%error, "dashboard metrics worker failed");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn records_are_aggregated_without_a_periodic_timer() {
        let recorder = BlockedAttemptRecorder::default();
        for _ in 0..20 {
            recorder.record();
        }

        let batch = tokio::time::timeout(Duration::from_secs(1), recorder.next_metrics_batch())
            .await
            .unwrap();
        assert_eq!(batch.blocked_total, 20);
        assert_eq!(recorder.pending.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn a_new_burst_while_worker_is_busy_is_not_lost() {
        let recorder = BlockedAttemptRecorder::default();

        recorder.record();
        assert_eq!(recorder.next_metrics_batch().await.blocked_total, 1);

        // Simulates events arriving while the previous batch is being
        // written, before the worker begins waiting again.
        for _ in 0..5 {
            recorder.record();
        }
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), recorder.next_metrics_batch())
                .await
                .unwrap()
                .blocked_total,
            5
        );
    }

    #[tokio::test]
    async fn concurrent_recorders_do_not_lose_increments() {
        let recorder = Arc::new(BlockedAttemptRecorder::default());
        let mut tasks = Vec::new();
        for _ in 0..8 {
            let recorder = Arc::clone(&recorder);
            tasks.push(tokio::spawn(async move {
                for _ in 0..100 {
                    recorder.record();
                }
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }

        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), recorder.next_metrics_batch())
                .await
                .unwrap()
                .blocked_total,
            800
        );
    }

    #[tokio::test]
    async fn staggered_records_within_debounce_window_batch_together() {
        let recorder = Arc::new(BlockedAttemptRecorder::default());
        let batch_recorder = Arc::clone(&recorder);
        let batch_task = tokio::spawn(async move {
            batch_recorder
                .next_metrics_batch_with_debounce(Duration::from_millis(80))
                .await
        });

        let block_a = Uuid::now_v7();
        recorder.record_block(Some(block_a));
        tokio::time::sleep(Duration::from_millis(20)).await;
        recorder.record_block(Some(block_a));
        recorder.record_resistance_intervention();
        tokio::time::sleep(Duration::from_millis(20)).await;
        recorder.record();

        let batch = tokio::time::timeout(Duration::from_secs(1), batch_task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(batch.blocked_total, 3);
        assert_eq!(batch.blocked_by_block.get(&block_a), Some(&2));
        assert_eq!(batch.resistance_interventions, 1);
    }
}
