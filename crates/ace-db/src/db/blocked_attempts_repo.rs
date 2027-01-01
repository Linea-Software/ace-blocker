use std::collections::HashMap;

use crate::db::{
    DBError, EngineDB,
    models::{
        BlockedAttemptsByBlockModel, BlockedAttemptsHourlyModel, BlockedAttemptsModel,
        ResistanceInterventionsModel,
    },
};
use chrono::NaiveDate;
use diesel::prelude::*;
use uuid::Uuid;

impl EngineDB {
    /// Increments the aggregate blocked-attempts counter for `date` by one.
    pub fn increment_blocked_attempts(&self, date: NaiveDate) -> Result<(), DBError> {
        self.increment_blocked_attempts_by(date, 1)
    }

    /// Best-effort batched increment. Called by the event-driven proxy statistics
    /// worker, not by the traffic enforcement path.
    pub fn increment_blocked_attempts_by(
        &self,
        date: NaiveDate,
        amount: i32,
    ) -> Result<(), DBError> {
        use crate::schema_main_db::blocked_attempts::dsl;

        let conn = &mut self.get_db_connection()?;
        let date_str = date.to_string();

        diesel::insert_into(dsl::blocked_attempts)
            .values((
                dsl::date.eq(date_str.clone()),
                dsl::attempts_count.eq(amount),
            ))
            .on_conflict(dsl::date)
            .do_update()
            .set(dsl::attempts_count.eq(dsl::attempts_count + amount))
            .execute(conn)
            .map_err(|error| DBError::InsertionError {
                table: "blocked_attempts".to_string(),
                message: error.to_string(),
            })?;

        Ok(())
    }

    /// Persists a debounced batch of privacy-safe aggregate metrics in a single
    /// SQLite transaction (daily totals, hourly buckets, per-block counts, and
    /// Resistance Mode script injections). No domains or URLs are ever stored.
    pub fn record_metrics_batch(
        &self,
        date: NaiveDate,
        hour: u8,
        total_blocked: i32,
        by_block: &[(Uuid, i32)],
        resistance_interventions: i32,
    ) -> Result<(), DBError> {
        use crate::schema_main_db::{
            blocked_attempts, blocked_attempts_by_block, blocked_attempts_hourly, network_blocks,
            resistance_interventions as res_table,
        };

        let conn = &mut self.get_db_connection()?;
        let date_str = date.to_string();
        let clamped_hour = i32::from(hour.min(23));

        conn.transaction::<(), diesel::result::Error, _>(|conn| {
            if total_blocked > 0 {
                diesel::insert_into(blocked_attempts::table)
                    .values((
                        blocked_attempts::date.eq(&date_str),
                        blocked_attempts::attempts_count.eq(total_blocked),
                    ))
                    .on_conflict(blocked_attempts::date)
                    .do_update()
                    .set(
                        blocked_attempts::attempts_count
                            .eq(blocked_attempts::attempts_count + total_blocked),
                    )
                    .execute(conn)?;

                diesel::insert_into(blocked_attempts_hourly::table)
                    .values((
                        blocked_attempts_hourly::date.eq(&date_str),
                        blocked_attempts_hourly::hour.eq(clamped_hour),
                        blocked_attempts_hourly::attempts_count.eq(total_blocked),
                    ))
                    .on_conflict((blocked_attempts_hourly::date, blocked_attempts_hourly::hour))
                    .do_update()
                    .set(
                        blocked_attempts_hourly::attempts_count
                            .eq(blocked_attempts_hourly::attempts_count + total_blocked),
                    )
                    .execute(conn)?;
            }

            for &(block_id, count) in by_block {
                if count <= 0 {
                    continue;
                }
                let block_id_str = block_id.to_string();
                let exists = diesel::select(diesel::dsl::exists(
                    network_blocks::table.filter(network_blocks::id.eq(&block_id_str)),
                ))
                .get_result::<bool>(conn)?;
                if !exists {
                    continue;
                }
                diesel::insert_into(blocked_attempts_by_block::table)
                    .values((
                        blocked_attempts_by_block::date.eq(&date_str),
                        blocked_attempts_by_block::network_block_id.eq(&block_id_str),
                        blocked_attempts_by_block::attempts_count.eq(count),
                    ))
                    .on_conflict((
                        blocked_attempts_by_block::date,
                        blocked_attempts_by_block::network_block_id,
                    ))
                    .do_update()
                    .set(
                        blocked_attempts_by_block::attempts_count
                            .eq(blocked_attempts_by_block::attempts_count + count),
                    )
                    .execute(conn)?;
            }

            if resistance_interventions > 0 {
                diesel::insert_into(res_table::table)
                    .values((
                        res_table::date.eq(&date_str),
                        res_table::interventions_count.eq(resistance_interventions),
                    ))
                    .on_conflict(res_table::date)
                    .do_update()
                    .set(
                        res_table::interventions_count
                            .eq(res_table::interventions_count + resistance_interventions),
                    )
                    .execute(conn)?;
            }

            Ok(())
        })
        .map_err(|error| DBError::InsertionError {
            table: "blocked_attempts".to_string(),
            message: error.to_string(),
        })
    }

    /// Returns the aggregate blocked-attempts count for `date` (0 when the day
    /// has no recorded blocks).
    pub fn get_blocked_attempts_for_date(&self, date: NaiveDate) -> Result<u64, DBError> {
        use crate::schema_main_db::blocked_attempts::dsl;

        let conn = &mut self.get_db_connection()?;
        let date_str = date.to_string();

        let row = dsl::blocked_attempts
            .filter(dsl::date.eq(date_str))
            .select(BlockedAttemptsModel::as_select())
            .first::<BlockedAttemptsModel>(conn)
            .optional()
            .map_err(|error| DBError::DataFetchError {
                table: "blocked_attempts".to_string(),
                message: error.to_string(),
            })?;

        Ok(row.map(|r| r.attempts_count.max(0) as u64).unwrap_or(0))
    }

    /// Returns a contiguous daily series from `from` through `to` (inclusive)
    /// for blocked attempts, filling missing days with 0.
    pub fn get_blocked_attempts_range(
        &self,
        from: NaiveDate,
        to: NaiveDate,
    ) -> Result<Vec<(NaiveDate, u64)>, DBError> {
        use crate::schema_main_db::blocked_attempts::dsl;

        let conn = &mut self.get_db_connection()?;
        let from_str = from.to_string();
        let to_str = to.to_string();

        let rows = dsl::blocked_attempts
            .filter(dsl::date.ge(&from_str))
            .filter(dsl::date.le(&to_str))
            .select(BlockedAttemptsModel::as_select())
            .load::<BlockedAttemptsModel>(conn)
            .map_err(|error| DBError::DataFetchError {
                table: "blocked_attempts".to_string(),
                message: error.to_string(),
            })?;

        let by_date: HashMap<String, u64> = rows
            .into_iter()
            .map(|row| (row.date, row.attempts_count.max(0) as u64))
            .collect();

        Ok(fill_date_series(from, to, &by_date))
    }

    /// Returns a contiguous daily series from `from` through `to` (inclusive)
    /// for Resistance Mode script interventions, filling missing days with 0.
    pub fn get_resistance_interventions_range(
        &self,
        from: NaiveDate,
        to: NaiveDate,
    ) -> Result<Vec<(NaiveDate, u64)>, DBError> {
        use crate::schema_main_db::resistance_interventions::dsl;

        let conn = &mut self.get_db_connection()?;
        let from_str = from.to_string();
        let to_str = to.to_string();

        let rows = dsl::resistance_interventions
            .filter(dsl::date.ge(&from_str))
            .filter(dsl::date.le(&to_str))
            .select(ResistanceInterventionsModel::as_select())
            .load::<ResistanceInterventionsModel>(conn)
            .map_err(|error| DBError::DataFetchError {
                table: "resistance_interventions".to_string(),
                message: error.to_string(),
            })?;

        let by_date: HashMap<String, u64> = rows
            .into_iter()
            .map(|row| (row.date, row.interventions_count.max(0) as u64))
            .collect();

        Ok(fill_date_series(from, to, &by_date))
    }

    /// Returns total blocked attempts per Network Block from `from` through `to`
    /// (inclusive), sorted descending by count.
    pub fn get_blocked_attempts_by_block_range(
        &self,
        from: NaiveDate,
        to: NaiveDate,
    ) -> Result<Vec<(Uuid, u64)>, DBError> {
        use crate::schema_main_db::blocked_attempts_by_block::dsl;

        let conn = &mut self.get_db_connection()?;
        let from_str = from.to_string();
        let to_str = to.to_string();

        let rows = dsl::blocked_attempts_by_block
            .filter(dsl::date.ge(&from_str))
            .filter(dsl::date.le(&to_str))
            .select(BlockedAttemptsByBlockModel::as_select())
            .load::<BlockedAttemptsByBlockModel>(conn)
            .map_err(|error| DBError::DataFetchError {
                table: "blocked_attempts_by_block".to_string(),
                message: error.to_string(),
            })?;

        let mut totals: HashMap<Uuid, u64> = HashMap::new();
        for row in rows {
            if let Ok(id) = Uuid::parse_str(&row.network_block_id) {
                *totals.entry(id).or_insert(0) += row.attempts_count.max(0) as u64;
            }
        }

        let mut sorted: Vec<(Uuid, u64)> = totals.into_iter().filter(|(_, c)| *c > 0).collect();
        sorted.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        Ok(sorted)
    }

    /// Returns 24 hourly totals (hours 0..=23) summing blocked attempts across
    /// `from..=to`.
    pub fn get_blocked_attempts_hourly_range(
        &self,
        from: NaiveDate,
        to: NaiveDate,
    ) -> Result<[u64; 24], DBError> {
        use crate::schema_main_db::blocked_attempts_hourly::dsl;

        let conn = &mut self.get_db_connection()?;
        let from_str = from.to_string();
        let to_str = to.to_string();

        let rows = dsl::blocked_attempts_hourly
            .filter(dsl::date.ge(&from_str))
            .filter(dsl::date.le(&to_str))
            .select(BlockedAttemptsHourlyModel::as_select())
            .load::<BlockedAttemptsHourlyModel>(conn)
            .map_err(|error| DBError::DataFetchError {
                table: "blocked_attempts_hourly".to_string(),
                message: error.to_string(),
            })?;

        let mut buckets = [0u64; 24];
        for row in rows {
            if (0..24).contains(&row.hour) {
                buckets[row.hour as usize] += row.attempts_count.max(0) as u64;
            }
        }
        Ok(buckets)
    }
}

fn fill_date_series(
    from: NaiveDate,
    to: NaiveDate,
    values: &HashMap<String, u64>,
) -> Vec<(NaiveDate, u64)> {
    let mut series = Vec::new();
    let mut cursor = from;
    while cursor <= to {
        let count = values.get(&cursor.to_string()).copied().unwrap_or(0);
        series.push((cursor, count));
        let Some(next) = cursor.succ_opt() else {
            break;
        };
        cursor = next;
    }
    series
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batched_and_single_increments_share_daily_aggregate() {
        let directory = tempfile::tempdir().unwrap();
        let db = EngineDB::from(&directory.path().join("statistics.sqlite")).unwrap();
        let first_day = NaiveDate::from_ymd_opt(2026, 11, 9).unwrap();
        let second_day = NaiveDate::from_ymd_opt(2026, 11, 10).unwrap();

        assert_eq!(db.get_blocked_attempts_for_date(first_day).unwrap(), 0);
        db.increment_blocked_attempts_by(first_day, 25).unwrap();
        db.increment_blocked_attempts(first_day).unwrap();
        db.increment_blocked_attempts_by(first_day, 75).unwrap();
        db.increment_blocked_attempts_by(second_day, 3).unwrap();

        assert_eq!(db.get_blocked_attempts_for_date(first_day).unwrap(), 101);
        assert_eq!(db.get_blocked_attempts_for_date(second_day).unwrap(), 3);
    }

    #[test]
    fn record_metrics_batch_persists_daily_hourly_block_and_resistance_counts() {
        use crate::schema_main_db::network_blocks;

        let directory = tempfile::tempdir().unwrap();
        let db = EngineDB::from(&directory.path().join("metrics.sqlite")).unwrap();

        let block_a = Uuid::now_v7();
        let block_b = Uuid::now_v7();
        let deleted_block = Uuid::now_v7();

        {
            let conn = &mut db.get_db_connection().unwrap();
            for (id, name) in [(block_a, "Social"), (block_b, "Streaming")] {
                diesel::insert_into(network_blocks::table)
                    .values((
                        network_blocks::id.eq(id.to_string()),
                        network_blocks::name.eq(name),
                        network_blocks::enabled.eq(true),
                        network_blocks::safe_search.eq(false),
                        network_blocks::schedule_timezone.eq("UTC"),
                        network_blocks::schedule_mode.eq("always"),
                    ))
                    .execute(conn)
                    .unwrap();
            }
        }

        let day1 = NaiveDate::from_ymd_opt(2026, 12, 20).unwrap();
        let day2 = NaiveDate::from_ymd_opt(2026, 12, 21).unwrap();
        let day3 = NaiveDate::from_ymd_opt(2026, 12, 22).unwrap();

        db.record_metrics_batch(
            day1,
            9,
            15,
            &[(block_a, 10), (block_b, 5), (deleted_block, 99)],
            4,
        )
        .unwrap();
        db.record_metrics_batch(day1, 9, 5, &[(block_a, 5)], 2)
            .unwrap();
        db.record_metrics_batch(day3, 21, 7, &[(block_b, 7)], 11)
            .unwrap();

        let daily = db.get_blocked_attempts_range(day1, day3).unwrap();
        assert_eq!(daily, vec![(day1, 20), (day2, 0), (day3, 7)]);

        let resistance = db.get_resistance_interventions_range(day1, day3).unwrap();
        assert_eq!(resistance, vec![(day1, 6), (day2, 0), (day3, 11)]);

        let by_block = db
            .get_blocked_attempts_by_block_range(day1, day3)
            .unwrap();
        assert_eq!(by_block, vec![(block_a, 15), (block_b, 12)]);

        let hourly = db.get_blocked_attempts_hourly_range(day1, day3).unwrap();
        assert_eq!(hourly[9], 20);
        assert_eq!(hourly[21], 7);
        assert_eq!(hourly[0], 0);
    }
}
