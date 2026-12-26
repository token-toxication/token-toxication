//! Persistence for quota observations. Called with one SQLite transaction per
//! response so concurrent manual/background fetches cannot reorder the baseline.
use super::Db;
use crate::{
    models::{CodexAccountQuotaResponse, RequestSummary},
    quota_capacity::{self, CapacityReport, CapacityTokens, CapacityWorkload, Sample, Segment},
};
use chrono::{DateTime, Duration, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::BTreeMap;

pub(super) fn migrate(conn: &Connection) -> Result<(), rusqlite::Error> {
    conn.execute_batch("CREATE TABLE IF NOT EXISTS quota_capacity_samples (
        account_id TEXT NOT NULL, started_at INTEGER NOT NULL, finished_at INTEGER NOT NULL,
        payload TEXT NOT NULL, PRIMARY KEY(account_id, started_at));
        CREATE TABLE IF NOT EXISTS quota_capacity_state (
        account_id TEXT NOT NULL, limit_id TEXT NOT NULL, window TEXT NOT NULL, payload TEXT NOT NULL,
        PRIMARY KEY(account_id, limit_id, window));
        CREATE TABLE IF NOT EXISTS quota_capacity_history (
        id INTEGER PRIMARY KEY, account_id TEXT NOT NULL, payload TEXT NOT NULL);
        CREATE INDEX IF NOT EXISTS idx_capacity_history_account ON quota_capacity_history(account_id, id DESC);
        CREATE INDEX IF NOT EXISTS idx_request_logs_account_time ON request_logs(provider_account_id, created_at);")
}

fn encode<T: serde::Serialize>(value: &T) -> Result<String, rusqlite::Error> {
    serde_json::to_string(value).map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
}
fn decode<T: serde::de::DeserializeOwned>(value: &str) -> Result<T, rusqlite::Error> {
    serde_json::from_str(value).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
    })
}

impl Db {
    pub async fn capacity_idle_sample_due(
        &self,
        id: &str,
        now: DateTime<Utc>,
    ) -> Result<bool, rusqlite::Error> {
        let conn = self.conn.lock().await;
        conn.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM quota_capacity_samples WHERE account_id=?1 AND finished_at>?2)",
            params![id, (now - Duration::minutes(3)).timestamp_millis()],
            |row| row.get(0),
        )
    }

    pub async fn record_capacity_sample(
        &self,
        quota: &CodexAccountQuotaResponse,
        started: DateTime<Utc>,
        finished: DateTime<Utc>,
        idle: bool,
        observer_started_at: DateTime<Utc>,
    ) -> Result<(), rusqlite::Error> {
        let mut conn = self.conn.lock().await;
        let tx = conn.transaction()?;
        let last: Option<i64> = tx.query_row(
            "SELECT MAX(finished_at) FROM quota_capacity_samples WHERE account_id=?1",
            [&quota.account_id],
            |row| row.get(0),
        )?;
        if last.is_some_and(|last| started.timestamp_millis() <= last) {
            return Ok(());
        }
        let recent: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM request_logs WHERE provider_account_id=?1 AND created_at>=?2)",
            params![quota.account_id, (started - Duration::seconds(30)).to_rfc3339()], |row| row.get(0))?;
        let settled = idle && !recent;
        // Only the sanitized quota payload is retained; no credentials or bodies.
        let mut payload = quota.clone();
        payload.capacity.clear();
        tx.execute(
            "INSERT INTO quota_capacity_samples VALUES (?1,?2,?3,?4)",
            params![
                quota.account_id,
                started.timestamp_millis(),
                finished.timestamp_millis(),
                encode(&payload)?
            ],
        )?;
        let exhausted = crate::codex_subscription::subscription_exhausted(quota);
        let mut missing = vec!["primary", "secondary"];
        for limit in &quota.limits {
            let pool_exhausted = exhausted && limit.limit_id == "codex";
            for (window, value) in [
                ("primary", &limit.primary_window),
                ("secondary", &limit.secondary_window),
            ] {
                let Some(value) = value else { continue };
                let Some(used) = value
                    .used_percent
                    .filter(|v| v.is_finite() && (0.0..=100.0).contains(v))
                else {
                    continue;
                };
                if pool_exhausted {
                    missing.retain(|name| *name != window);
                }
                let sample = Sample {
                    observer_started_at,
                    started_at: started,
                    finished_at: finished,
                    used,
                    reset_at: value.reset_at,
                    duration: value.limit_window_seconds,
                    plan: quota.plan_type.clone(),
                    settled,
                    pool_exhausted,
                };
                let raw: Option<String> = tx.query_row("SELECT payload FROM quota_capacity_state WHERE account_id=?1 AND limit_id=?2 AND window=?3",
                    params![quota.account_id, limit.limit_id, window], |row| row.get(0)).optional()?;
                let state = if let Some(raw) = raw {
                    let mut previous: Segment = decode(&raw)?;
                    if let Some(archived) = previous.observe(sample) {
                        tx.execute(
                            "INSERT INTO quota_capacity_history(account_id,payload) VALUES (?1,?2)",
                            params![quota.account_id, encode(&archived)?],
                        )?;
                    }
                    previous
                } else {
                    Segment::new(limit.limit_id.clone(), window.into(), sample, "baseline")
                };
                tx.execute("INSERT INTO quota_capacity_state VALUES (?1,?2,?3,?4) ON CONFLICT(account_id,limit_id,window) DO UPDATE SET payload=excluded.payload",
                    params![quota.account_id, limit.limit_id, window, encode(&state)?])?;
            }
        }
        // A missing window has no reliable endpoint at exhaustion. Close it
        // at its last observation so a later sample cannot include paid usage.
        if exhausted {
            for window in missing {
                let raw: Option<String> = tx.query_row(
                    "DELETE FROM quota_capacity_state WHERE account_id=?1 AND limit_id='codex' AND window=?2 RETURNING payload",
                    params![quota.account_id, window], |row| row.get(0),
                ).optional()?;
                if let Some(raw) = raw {
                    tx.execute(
                        "INSERT INTO quota_capacity_history(account_id,payload) VALUES (?1,?2)",
                        params![quota.account_id, raw],
                    )?;
                }
            }
        }
        tx.execute(
            "DELETE FROM quota_capacity_samples WHERE account_id=?1 AND finished_at<?2",
            params![
                quota.account_id,
                (finished - Duration::days(90)).timestamp_millis()
            ],
        )?;
        tx.execute("DELETE FROM quota_capacity_history WHERE account_id=?1 AND id NOT IN (SELECT id FROM quota_capacity_history WHERE account_id=?1 ORDER BY id DESC LIMIT 40)", [&quota.account_id])?;
        tx.commit()
    }

    pub async fn capacity_reports(
        &self,
        id: &str,
        now: DateTime<Utc>,
    ) -> Result<Vec<CapacityReport>, crate::error::AppError> {
        let id = id.to_owned();
        self.analytics
            .read(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT payload, 0 FROM (SELECT payload FROM quota_capacity_state
                         WHERE account_id=?1 ORDER BY limit_id, window)
                     UNION ALL
                     SELECT payload, 1 FROM (SELECT payload FROM quota_capacity_history
                         WHERE account_id=?1 ORDER BY id DESC LIMIT 6)",
                )?;
                stmt.query_map([&id], |row| {
                    let mut segment: Segment = decode(&row.get::<_, String>(0)?)?;
                    let historical = row.get(1)?;
                    let report = summarize(conn, &id, &segment, historical, now)?;
                    if matches!(report.status.as_str(), "incomplete" | "collecting")
                        && segment.use_latest_if_active()
                    {
                        return summarize(conn, &id, &segment, historical, now);
                    }
                    Ok(report)
                })?
                .collect()
            })
            .await
    }
}

fn summarize(
    conn: &Connection,
    id: &str,
    state: &Segment,
    historical: bool,
    now: DateTime<Utc>,
) -> Result<CapacityReport, rusqlite::Error> {
    let mut tokens = CapacityTokens::default();
    let (mut attempts, mut complete) = (0, 0);
    let mut workloads = BTreeMap::<(String, String), u64>::new();
    if state.limit_id == "codex" {
        let mut stmt = conn.prepare("SELECT input_tokens,cached_input_tokens,output_tokens,request_summary,COALESCE(upstream_model,model,'unknown')
            FROM request_logs WHERE provider_account_id=?1 AND created_at>?2 AND created_at<=?3")?;
        let rows = stmt.query_map(
            params![
                id,
                state.baseline.finished_at.to_rfc3339(),
                state.cutoff().started_at.to_rfc3339()
            ],
            |row| {
                Ok((
                    row.get::<_, u64>(0)?,
                    row.get::<_, u64>(1)?,
                    row.get::<_, u64>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, String>(4)?,
                ))
            },
        )?;
        for row in rows {
            let (input, cached, output, raw, model) = row?;
            let summary = raw.and_then(|s| serde_json::from_str::<RequestSummary>(&s).ok());
            attempts += 1;
            if cached <= input
                && summary.as_ref().is_some_and(|s| {
                    s.usage_complete == Some(true)
                        && s.attempt_started_at
                            .is_some_and(|at| at >= state.baseline.finished_at)
                })
            {
                complete += 1;
                tokens.uncached_input = tokens.uncached_input.saturating_add(input - cached);
                tokens.cached_input = tokens.cached_input.saturating_add(cached);
                tokens.output = tokens.output.saturating_add(output);
            }
            let tier = summary
                .and_then(|s| s.service_tier)
                .unwrap_or_else(|| "unknown".into());
            *workloads.entry((model, tier)).or_default() += 1;
        }
    }
    let workload = workloads
        .into_iter()
        .map(|((model, service_tier), attempts)| CapacityWorkload {
            model,
            service_tier,
            attempts,
        })
        .collect();
    Ok(quota_capacity::report(
        state, tokens, attempts, complete, workload, historical, now,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn at(seconds: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000 + seconds, 0).unwrap()
    }
    fn quota(used: f64) -> CodexAccountQuotaResponse {
        serde_json::from_value(json!({"accountId":"account-a","authMode":"codex-oauth","endpoint":"https://example.test/usage","planType":"plus",
            "limits":[{"limitId":"codex","displayName":"Codex","primaryWindow":{"usedPercent":used,"limitWindowSeconds":18000,"resetAt":at(18000)}}]})).unwrap()
    }
    async fn db() -> Db {
        Db::open(std::path::Path::new(":memory:")).await.unwrap()
    }
    async fn log(db: &Db, id: &str, complete: bool, start: i64, end: i64, cached: u64) {
        let summary = json!({"usageComplete":complete,"attemptStartedAt":at(start),"serviceTier":"priority","topLevelKeys":[],"bodyBytes":0,"stream":true,"strippedParams":[]});
        db.conn.lock().await.execute("INSERT INTO request_logs(id,api_key_id,provider_account_id,method,path,status_code,latency_ms,input_tokens,cached_input_tokens,output_tokens,created_at,request_summary,model,logical_request_id) VALUES (?1,'key','account-a','POST','/responses',500,1000,100,?2,20,?3,?4,'model-a','same-logical-request')",
            params![id,cached,at(end).to_rfc3339(),summary.to_string()]).unwrap();
    }
    async fn sample(db: &Db, seconds: i64, used: f64) {
        db.record_capacity_sample(&quota(used), at(seconds), at(seconds + 1), true, at(0))
            .await
            .unwrap();
    }
    #[tokio::test]
    async fn stores_samples_and_sums_failed_and_retried_attempts_once_each() {
        let db = db().await;
        sample(&db, 0, 0.0).await;
        log(&db, "a", true, 10, 30, 80).await;
        log(&db, "b", true, 40, 60, 90).await;
        sample(&db, 180, 20.0).await;
        let r = db
            .capacity_reports("account-a", at(182))
            .await
            .unwrap()
            .remove(0);
        assert_eq!(r.attempts, 2);
        assert_eq!(r.tokens.uncached_input, 30);
        assert_eq!(r.tokens.cached_input, 170);
        assert_eq!(r.tokens.output, 40);
        assert_eq!(r.status, "ready");
        assert_eq!(r.estimate.unwrap().output, 200.0);
        assert_eq!(r.workload[0].service_tier, "priority");
        assert!(
            db.capacity_reports("different-account", at(182))
                .await
                .unwrap()
                .is_empty()
        );
    }
    #[tokio::test]
    async fn invalid_attempts_are_skipped_without_resetting_the_baseline() {
        for (complete, start, cached) in [(false, 10, 80), (true, -10, 80), (true, 10, 200)] {
            let db = db().await;
            sample(&db, 0, 0.0).await;
            log(&db, "a", complete, start, 30, cached).await;
            sample(&db, 180, 20.0).await;
            let reports = db.capacity_reports("account-a", at(182)).await.unwrap();
            assert_eq!(reports.len(), 1);
            assert_eq!(reports[0].status, "incomplete");
            assert_eq!(reports[0].tokens.output, 0);
            for i in 0..9 {
                log(&db, &format!("good-{i}"), true, 200, 220, 80).await;
            }
            sample(&db, 300, 40.0).await;
            let recovered = db
                .capacity_reports("account-a", at(302))
                .await
                .unwrap()
                .remove(0);
            assert_eq!(recovered.status, "ready");
            assert_eq!(recovered.attempts, 10);
            assert_eq!(recovered.complete_attempts, 9);
            assert_eq!(recovered.tokens.cached_input, 720);
            assert_eq!(recovered.estimate.unwrap().output, 450.0);
        }
    }
    #[tokio::test]
    async fn rejects_late_responses_and_retains_recovery_history() {
        let db = db().await;
        sample(&db, 0, 0.0).await;
        sample(&db, 60, 80.0).await;
        sample(&db, 20, 0.0).await;
        let r = db
            .capacity_reports("account-a", at(62))
            .await
            .unwrap()
            .remove(0);
        assert_eq!(r.remaining_end, 20.0);
        sample(&db, 120, 5.0).await;
        sample(&db, 180, 10.0).await;
        let reports = db.capacity_reports("account-a", at(182)).await.unwrap();
        assert_eq!(reports[0].event, "quota_recovery");
        assert_eq!(reports[0].remaining_start, 90.0);
        assert!(reports.iter().any(|r| r.historical));
        assert!(
            reports
                .iter()
                .filter(|r| r.historical)
                .all(|r| r.status != "pending_recovery")
        );
        let count: i64 = db
            .conn
            .lock()
            .await
            .query_row("SELECT COUNT(*) FROM quota_capacity_samples", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(count, 4);
    }
    #[tokio::test]
    async fn special_pool_does_not_claim_whole_account_tokens() {
        let db = db().await;
        let mut q = quota(0.0);
        q.limits[0].limit_id = "special".into();
        db.record_capacity_sample(&q, at(0), at(1), true, at(0))
            .await
            .unwrap();
        log(&db, "a", true, 10, 30, 80).await;
        q.limits[0].primary_window.as_mut().unwrap().used_percent = Some(20.0);
        db.record_capacity_sample(&q, at(180), at(181), true, at(0))
            .await
            .unwrap();
        let r = db
            .capacity_reports("account-a", at(182))
            .await
            .unwrap()
            .remove(0);
        assert_eq!(r.status, "unassigned_pool");
        assert_eq!(r.attempts, 0);
        assert!(r.estimate.is_none());
    }
    #[tokio::test]
    async fn idle_baselines_preserve_the_first_busy_session() {
        let db = db().await;
        assert!(
            db.capacity_idle_sample_due("account-a", at(0))
                .await
                .unwrap()
        );
        sample(&db, 0, 0.0).await;
        assert!(
            !db.capacity_idle_sample_due("account-a", at(120))
                .await
                .unwrap()
        );
        assert!(
            db.capacity_idle_sample_due("account-a", at(181))
                .await
                .unwrap()
        );
        for second in (180..=3600).step_by(180) {
            sample(&db, second, 0.0).await;
        }
        // An uninterrupted session after an idle hour retains its earlier settled baseline.
        log(&db, "busy", true, 3610, 3690, 80).await;
        db.record_capacity_sample(&quota(10.0), at(3660), at(3661), false, at(0))
            .await
            .unwrap();
        sample(&db, 3780, 20.0).await;
        let reports = db.capacity_reports("account-a", at(3782)).await.unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].status, "ready");
        assert_eq!(reports[0].attempts, 1);
        assert_eq!(reports[0].started_at, at(1));
    }
    #[tokio::test]
    async fn busy_account_can_outgrow_an_incomplete_settled_sample() {
        let db = db().await;
        sample(&db, 0, 0.0).await;
        for i in 0..10 {
            log(&db, &format!("a{i}"), i < 8, 10, 20, 80).await;
        }
        sample(&db, 60, 3.0).await;
        for i in 0..90 {
            log(&db, &format!("b{i}"), true, 80, 110, 80).await;
        }
        sample(&db, 120, 10.0).await;
        let reports = db.capacity_reports("account-a", at(122)).await.unwrap();
        let r = &reports[0];
        assert_eq!((r.complete_attempts, r.attempts), (98, 100));
        assert_eq!(r.observed_at, at(121));
        assert_eq!(r.estimate.as_ref().unwrap().output, 19600.0);

        sample(&db, 540, 11.0).await;
        let reports = db.capacity_reports("account-a", at(542)).await.unwrap();
        let old = reports.iter().find(|r| r.historical).unwrap();
        assert_eq!(old.complete_attempts, 98);
        assert_eq!(old.observed_at, at(121));
        assert_eq!(old.estimate.as_ref().unwrap().output, 19600.0);
    }

    #[tokio::test]
    async fn paid_usage_is_excluded_from_both_windows_until_recovery() {
        let db = db().await;
        for (time, short, week) in [
            (0, 0., 0.),
            (60, 100., 10.),
            (120, 100., 10.),
            (180, 0., 10.),
            (240, 0., 10.),
        ] {
            let mut q = quota(short);
            let limit = &mut q.limits[0];
            let mut weekly = limit.primary_window.clone().unwrap();
            weekly.used_percent = Some(week);
            weekly.limit_window_seconds = Some(604800);
            limit.secondary_window = Some(weekly);
            if time == 60 {
                log(&db, "included", true, 10, 20, 80).await;
            }
            if time == 120 {
                log(&db, "paid", true, 80, 90, 80).await;
            }
            db.record_capacity_sample(&q, at(time), at(time + 1), true, at(0))
                .await
                .unwrap();
            if time == 120 {
                let reports = db.capacity_reports("account-a", at(122)).await.unwrap();
                assert_eq!(reports.len(), 2);
                assert!(
                    reports
                        .iter()
                        .all(|r| r.attempts == 1 && r.observed_at == at(61))
                );
            }
        }
        let reports = db.capacity_reports("account-a", at(242)).await.unwrap();
        assert_eq!(reports.len(), 4);
        assert!(
            reports
                .iter()
                .filter(|r| !r.historical)
                .all(|r| r.started_at == at(241) && r.attempts == 0)
        );
    }

    #[tokio::test]
    async fn exhaustion_without_a_window_closes_its_last_observation() {
        let db = db().await;
        let mut both = quota(0.0);
        both.limits[0].secondary_window = both.limits[0].primary_window.clone();
        db.record_capacity_sample(&both, at(0), at(1), true, at(0))
            .await
            .unwrap();
        sample(&db, 60, 100.0).await;
        log(&db, "paid", true, 70, 80, 80).await;
        both.limits[0].primary_window.as_mut().unwrap().used_percent = Some(100.0);
        db.record_capacity_sample(&both, at(120), at(121), true, at(0))
            .await
            .unwrap();
        let reports = db.capacity_reports("account-a", at(122)).await.unwrap();
        assert!(reports.iter().all(|r| r.attempts == 0));
        assert!(
            reports
                .iter()
                .any(|r| r.historical && r.window == "secondary")
        );
    }

    #[tokio::test]
    async fn top_level_exhaustion_stops_collection_below_three_points() {
        let db = db().await;
        sample(&db, 0, 98.0).await;
        let mut q = quota(99.0);
        q.rate_limit_reached_type = Some("usage_limit_reached".into());
        db.record_capacity_sample(&q, at(60), at(61), true, at(0))
            .await
            .unwrap();
        log(&db, "paid", true, 70, 80, 80).await;
        db.record_capacity_sample(&q, at(120), at(121), true, at(0))
            .await
            .unwrap();
        let reports = db.capacity_reports("account-a", at(122)).await.unwrap();
        assert_eq!(reports[0].status, "exhausted");
        assert_eq!(reports[0].attempts, 0);
        assert_eq!(reports[0].observed_at, at(61));
    }

    #[tokio::test]
    async fn paid_usage_after_exhaustion_does_not_inflate_capacity() {
        let db = db().await;
        sample(&db, 0, 0.0).await;
        log(&db, "included", true, 10, 20, 80).await;
        sample(&db, 60, 100.0).await;
        log(&db, "paid", true, 80, 90, 80).await;
        sample(&db, 180, 100.0).await;
        let _guard = db.conn.lock().await;
        let reports = db.capacity_reports("account-a", at(182)).await.unwrap();
        assert_eq!(reports[0].attempts, 1);
        assert_eq!(reports[0].observed_at, at(61));
    }
    #[tokio::test]
    async fn failure_after_the_archived_endpoint_does_not_invalidate_history() {
        let db = db().await;
        sample(&db, 0, 0.0).await;
        log(&db, "good", true, 10, 20, 80).await;
        sample(&db, 60, 20.0).await;
        log(&db, "unknown", false, 80, 90, 0).await;
        let mut reset = quota(0.0);
        reset.limits[0].primary_window.as_mut().unwrap().reset_at = Some(at(36000));
        db.record_capacity_sample(&reset, at(180), at(181), true, at(0))
            .await
            .unwrap();
        let reports = db.capacity_reports("account-a", at(182)).await.unwrap();
        let old = reports.iter().find(|r| r.historical).unwrap();
        assert_eq!(old.status, "ready");
        assert_eq!(old.attempts, 1);
        assert!(old.estimate.is_some());
    }
}
