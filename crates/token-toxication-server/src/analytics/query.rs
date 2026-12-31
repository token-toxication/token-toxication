use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, Utc};
use rusqlite::{Connection, Row, params, params_from_iter, types::Value};

use super::*;

// Only these bounded metadata columns leave SQLite. Neither errors nor request
// summaries are returned. Old/unknown classifications are never inferred.
//
// Each reader below selects only the expressions it consumes. The percentile
// scan in particular avoids parsing request_summary for every successful row.
const SCOPED: &str = r#"
WITH scoped AS (
 SELECT
   (unixepoch(l.created_at) - ?5) / ?6 AS bucket,
   CASE WHEN l.outcome IN ('success','client_disconnect','server_shutdown',
     'replay_missing_item','turn_state','invalid_request','rate_limited','overload',
     'incomplete','authorization','transport','upstream_error','client_error','other')
     THEN l.outcome ELSE 'unknown' END AS result,
   CASE WHEN json_valid(l.request_summary) THEN
     json_extract(l.request_summary, '$.usageComplete') = 1 ELSE 0 END AS usage_ok,
   l.input_tokens, l.output_tokens, l.cached_input_tokens,
   l.attempt_index, l.is_overload_retry
 FROM request_logs l
 WHERE l.created_at >= ?1 AND l.created_at < ?2
   AND (?3 IS NULL OR l.model = ?3)
   AND (?4 IS NULL OR l.provider_account_id = ?4
        OR (?4 = 'unassigned' AND l.provider_account_id IS NULL))
)
"#;

const AGGREGATES: &str = r#"
 COUNT(*),
 COALESCE(SUM(result='success'),0),
 COALESCE(SUM(result NOT IN ('success','client_disconnect','server_shutdown','unknown')),0),
 COALESCE(SUM(result='client_disconnect'),0),
 COALESCE(SUM(result='server_shutdown'),0),
 COALESCE(SUM(result='unknown'),0),
 COALESCE(SUM(input_tokens),0), COALESCE(SUM(output_tokens),0),
 COALESCE(SUM(CASE WHEN usage_ok AND cached_input_tokens BETWEEN 0 AND input_tokens THEN input_tokens ELSE 0 END),0),
 COALESCE(SUM(CASE WHEN usage_ok AND cached_input_tokens BETWEEN 0 AND input_tokens THEN cached_input_tokens ELSE 0 END),0),
 COALESCE(SUM(COALESCE(usage_ok,0) AND cached_input_tokens BETWEEN 0 AND input_tokens),0),
 COALESCE(SUM(COALESCE(usage_ok,0)),0),
 COALESCE(SUM(attempt_index>0),0), COALESCE(SUM(is_overload_retry=1),0)
"#;

const MEASUREMENTS: &str = r#"
WITH scoped AS (
 SELECT (unixepoch(l.created_at) - ?5) / ?6 AS bucket,
   l.ttft_ms, l.latency_ms, l.queue_wait_ms, l.otps
 FROM request_logs l
 WHERE l.created_at >= ?1 AND l.created_at < ?2
   AND (?3 IS NULL OR l.model = ?3)
   AND (?4 IS NULL OR l.provider_account_id = ?4
        OR (?4 = 'unassigned' AND l.provider_account_id IS NULL))
   AND l.outcome = 'success'
)
"#;

const CLASSIFICATIONS: &str = r#"
WITH scoped AS (
 SELECT
   CASE WHEN l.outcome IN ('success','client_disconnect','server_shutdown',
     'replay_missing_item','turn_state','invalid_request','rate_limited','overload',
     'incomplete','authorization','transport','upstream_error','client_error','other')
     THEN l.outcome ELSE 'unknown' END AS result,
   CASE WHEN l.transport IN ('http','http_sse','websocket') THEN l.transport ELSE 'unknown' END AS channel,
   CAST(l.status_code AS TEXT) AS status_code
 FROM request_logs l
 WHERE l.created_at >= ?1 AND l.created_at < ?2
   AND (?3 IS NULL OR l.model = ?3)
   AND (?4 IS NULL OR l.provider_account_id = ?4
        OR (?4 = 'unassigned' AND l.provider_account_id IS NULL))
)
"#;

const RANKINGS: &str = r#"
WITH scoped AS (
 SELECT
   l.model AS model, l.provider_account_id AS provider_account_id,
   a.name AS account_name,
   l.provider_account_id IS NOT NULL AND a.id IS NULL AS deleted,
   CASE WHEN l.outcome IN ('success','client_disconnect','server_shutdown',
     'replay_missing_item','turn_state','invalid_request','rate_limited','overload',
     'incomplete','authorization','transport','upstream_error','client_error','other')
     THEN l.outcome ELSE 'unknown' END AS result,
   l.input_tokens, l.output_tokens
 FROM request_logs l
 LEFT JOIN provider_accounts a ON a.id = l.provider_account_id
 WHERE l.created_at >= ?1 AND l.created_at < ?2
   AND (?3 IS NULL OR l.model = ?3)
   AND (?4 IS NULL OR l.provider_account_id = ?4
        OR (?4 = 'unassigned' AND l.provider_account_id IS NULL))
)
"#;

fn stats(row: &Row<'_>) -> rusqlite::Result<AnalyticsStats> {
    Ok(AnalyticsStats {
        attempts: row.get(1)?,
        success: row.get(2)?,
        failures: row.get(3)?,
        client_disconnect: row.get(4)?,
        server_shutdown: row.get(5)?,
        unknown: row.get(6)?,
        input_tokens: row.get(7)?,
        output_tokens: row.get(8)?,
        classified_input_tokens: row.get(9)?,
        cached_input_tokens: row.get(10)?,
        cache_samples: row.get(11)?,
        complete_usage_samples: row.get(12)?,
        retry_attempts: row.get(13)?,
        overload_retries: row.get(14)?,
        ..Default::default()
    })
}

pub(super) fn history(
    conn: &mut Connection,
    query: &AnalyticsQuery,
    now: DateTime<Utc>,
) -> rusqlite::Result<AnalyticsHistory> {
    let (seconds, count) = query.range.dimensions();
    let current = now.timestamp().div_euclid(seconds) * seconds;
    let start =
        DateTime::from_timestamp(current - (count - 1) * seconds, 0).expect("analytics window");
    let binds = vec![
        Value::Text(start.to_rfc3339()),
        Value::Text(now.to_rfc3339()),
        query.model.clone().map_or(Value::Null, Value::Text),
        query.account_id.clone().map_or(Value::Null, Value::Text),
        Value::Integer(start.timestamp()),
        Value::Integer(seconds),
    ];
    // One consistent WAL snapshot across counts, percentiles and rankings.
    let tx = conn.transaction()?;
    let mut history = AnalyticsHistory {
        range: query.range,
        model: query.model.clone(),
        account_id: query.account_id.clone(),
        rank_by: query.rank_by,
        window_started_at: start,
        window_ended_at: now,
        generated_at: now,
        bucket_duration_seconds: seconds as u64,
        summary: Default::default(),
        buckets: (0..count)
            .map(|index| AnalyticsBucket {
                started_at: DateTime::from_timestamp(start.timestamp() + index * seconds, 0)
                    .expect("bucket time"),
                partial: index == count - 1,
                stats: Default::default(),
            })
            .collect(),
        outcomes: vec![],
        transports: vec![],
        statuses: vec![],
        models: vec![],
        accounts: vec![],
    };
    // Every aggregate is additive, so one bucket scan also produces the summary.
    let sql = format!("{SCOPED} SELECT bucket, {AGGREGATES} FROM scoped GROUP BY bucket");
    let mut stmt = tx.prepare(&sql)?;
    for row in stmt.query_map(params_from_iter(&binds), |row| {
        Ok((row.get::<_, i64>(0)?, stats(row)?))
    })? {
        let (index, bucket_stats) = row?;
        add_stats(&mut history.summary, &bucket_stats);
        *stats_at(&mut history, index)? = bucket_stats;
    }
    drop(stmt);

    if history.summary.success > 0 {
        collect_measurements(&tx, &binds, &mut history, count)?;
    }
    collect_classifications(&tx, &binds, &mut history)?;
    collect_rankings(&tx, &binds, &mut history)?;
    tx.commit()?;
    Ok(history)
}

fn add_stats(total: &mut AnalyticsStats, bucket: &AnalyticsStats) {
    total.attempts += bucket.attempts;
    total.success += bucket.success;
    total.failures += bucket.failures;
    total.client_disconnect += bucket.client_disconnect;
    total.server_shutdown += bucket.server_shutdown;
    total.unknown += bucket.unknown;
    total.input_tokens += bucket.input_tokens;
    total.output_tokens += bucket.output_tokens;
    total.classified_input_tokens += bucket.classified_input_tokens;
    total.cached_input_tokens += bucket.cached_input_tokens;
    total.cache_samples += bucket.cache_samples;
    total.complete_usage_samples += bucket.complete_usage_samples;
    total.retry_attempts += bucket.retry_attempts;
    total.overload_retries += bucket.overload_retries;
}

/// Exact nearest-rank selection is linear-time and much cheaper than sorting
/// eight copies of every value with SQLite window functions. Samples are kept
/// once, grouped by bucket; each metric is merged into the summary separately
/// so the request peak stays bounded. Over-limit queries fail rather than
/// silently sampling.
fn collect_measurements(
    conn: &Connection,
    binds: &[Value],
    history: &mut AnalyticsHistory,
    count: i64,
) -> rusqlite::Result<()> {
    const MAX_MEASURED_ATTEMPTS: usize = 2_000_000;
    let mut measurements: Vec<[Vec<f64>; 4]> = (0..count)
        .map(|_| std::array::from_fn(|_| Vec::new()))
        .collect();
    let sql =
        format!("{MEASUREMENTS} SELECT bucket,ttft_ms,latency_ms,queue_wait_ms,otps FROM scoped");
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(&binds[..6]), |row| {
        Ok((
            row.get::<_, i64>(0)?,
            [
                row.get::<_, Option<f64>>(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ],
        ))
    })?;
    for (observed, row) in rows.enumerate() {
        if observed >= MAX_MEASURED_ATTEMPTS {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let (index, values) = row?;
        let bucket = usize::try_from(index)
            .ok()
            .and_then(|index| measurements.get_mut(index))
            .ok_or(rusqlite::Error::InvalidQuery)?;
        for (metric, value) in values.into_iter().enumerate() {
            if let Some(value) = value
                .filter(|value| value.is_finite() && *value >= 0.0 && (metric != 3 || *value > 0.0))
            {
                bucket[metric].push(value);
            }
        }
    }
    drop(stmt);

    for (index, samples) in measurements.iter_mut().enumerate() {
        let stats = stats_at(history, index as i64)?;
        let [ttft, latency, queue, otps] = samples.each_mut().map(|values| percentiles(values));
        stats.ttft = ttft;
        stats.latency = latency;
        stats.queue = queue;
        stats.otps = otps;
    }
    for metric in 0..4 {
        let total = measurements
            .iter()
            .map(|bucket| bucket[metric].len())
            .sum::<usize>();
        let mut merged = Vec::with_capacity(total);
        for bucket in &mut measurements {
            merged.append(&mut bucket[metric]);
        }
        let percentiles = percentiles(&mut merged);
        match metric {
            0 => history.summary.ttft = percentiles,
            1 => history.summary.latency = percentiles,
            2 => history.summary.queue = percentiles,
            _ => history.summary.otps = percentiles,
        }
    }
    Ok(())
}

fn collect_classifications(
    conn: &Connection,
    binds: &[Value],
    history: &mut AnalyticsHistory,
) -> rusqlite::Result<()> {
    let sql = format!(
        "{CLASSIFICATIONS} SELECT result,channel,status_code,COUNT(*) FROM scoped GROUP BY result,channel,status_code"
    );
    let mut outcomes = BTreeMap::new();
    let mut transports = BTreeMap::new();
    let mut statuses = BTreeMap::new();
    let mut stmt = conn.prepare(&sql)?;
    for row in stmt.query_map(params_from_iter(&binds[..4]), |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, u64>(3)?,
        ))
    })? {
        let (result, channel, status, count) = row?;
        *outcomes.entry(result).or_default() += count;
        *transports.entry(channel).or_default() += count;
        *statuses.entry(status).or_default() += count;
    }
    history.outcomes = sorted_counts(outcomes);
    history.transports = sorted_counts(transports);
    history.statuses = sorted_counts(statuses);
    Ok(())
}

fn collect_rankings(
    conn: &Connection,
    binds: &[Value],
    history: &mut AnalyticsHistory,
) -> rusqlite::Result<()> {
    let sql = format!(
        r#"{RANKINGS} SELECT model,provider_account_id,account_name,deleted,COUNT(*),
      SUM(result NOT IN ('success','client_disconnect','server_shutdown','unknown')),
      SUM(input_tokens+output_tokens)
      FROM scoped GROUP BY model,provider_account_id"#
    );
    let mut models: HashMap<Option<String>, AnalyticsGroup> = HashMap::new();
    let mut accounts: HashMap<Option<String>, AnalyticsGroup> = HashMap::new();
    let mut stmt = conn.prepare(&sql)?;
    for row in stmt.query_map(params_from_iter(&binds[..4]), |row| {
        Ok((
            row.get::<_, Option<String>>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, bool>(3)?,
            row.get::<_, u64>(4)?,
            row.get::<_, u64>(5)?,
            row.get::<_, u64>(6)?,
        ))
    })? {
        let (model, account_id, account_name, deleted, attempts, failures, tokens) = row?;
        let model_group = models
            .entry(model.clone())
            .or_insert_with(|| AnalyticsGroup {
                id: model.clone(),
                name: model,
                deleted: false,
                other: false,
                attempts: 0,
                failures: 0,
                tokens: 0,
            });
        model_group.attempts += attempts;
        model_group.failures += failures;
        model_group.tokens += tokens;
        let account_group = accounts
            .entry(account_id.clone())
            .or_insert_with(|| AnalyticsGroup {
                id: account_id,
                name: account_name,
                deleted,
                other: false,
                attempts: 0,
                failures: 0,
                tokens: 0,
            });
        account_group.attempts += attempts;
        account_group.failures += failures;
        account_group.tokens += tokens;
    }
    let rank = history.rank_by;
    let models = finish_ranking(models, rank, &history.summary);
    let accounts = finish_ranking(accounts, rank, &history.summary);
    history.models = models;
    history.accounts = accounts;
    Ok(())
}

fn finish_ranking(
    groups: HashMap<Option<String>, AnalyticsGroup>,
    rank: AnalyticsRankBy,
    summary: &AnalyticsStats,
) -> Vec<AnalyticsGroup> {
    let mut groups: Vec<_> = groups.into_values().collect();
    groups.sort_by(|a, b| {
        let left = match rank {
            AnalyticsRankBy::Attempts => a.attempts,
            AnalyticsRankBy::Tokens => a.tokens,
            AnalyticsRankBy::Failures => a.failures,
        };
        let right = match rank {
            AnalyticsRankBy::Attempts => b.attempts,
            AnalyticsRankBy::Tokens => b.tokens,
            AnalyticsRankBy::Failures => b.failures,
        };
        right.cmp(&left).then_with(|| a.id.cmp(&b.id))
    });
    groups.truncate(10);
    let remainder = AnalyticsGroup {
        id: None,
        name: None,
        deleted: false,
        other: true,
        attempts: summary.attempts - groups.iter().map(|g| g.attempts).sum::<u64>(),
        failures: summary.failures - groups.iter().map(|g| g.failures).sum::<u64>(),
        tokens: summary.input_tokens + summary.output_tokens
            - groups.iter().map(|g| g.tokens).sum::<u64>(),
    };
    if remainder.attempts > 0 {
        groups.push(remainder);
    }
    groups
}

fn sorted_counts(counts: BTreeMap<String, u64>) -> Vec<AnalyticsCount> {
    let mut counts: Vec<_> = counts
        .into_iter()
        .map(|(name, count)| AnalyticsCount { name, count })
        .collect();
    counts.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.name.cmp(&b.name)));
    counts
}

fn percentiles(values: &mut [f64]) -> AnalyticsPercentiles {
    let n = values.len();
    if n == 0 {
        return Default::default();
    }
    let p50 = *values.select_nth_unstable_by((n - 1) / 2, f64::total_cmp).1;
    let p95 = *values
        .select_nth_unstable_by((n * 95).div_ceil(100) - 1, f64::total_cmp)
        .1;
    AnalyticsPercentiles {
        samples: n as u64,
        p50: Some(p50),
        p95: Some(p95),
    }
}

fn stats_at(history: &mut AnalyticsHistory, index: i64) -> rusqlite::Result<&mut AnalyticsStats> {
    if index == -1 {
        return Ok(&mut history.summary);
    }
    history
        .buckets
        .get_mut(index as usize)
        .map(|bucket| &mut bucket.stats)
        .ok_or(rusqlite::Error::InvalidQuery)
}

pub(super) fn options(
    conn: &Connection,
    query: &AnalyticsOptionsQuery,
    now: DateTime<Utc>,
) -> rusqlite::Result<AnalyticsOptions> {
    let (seconds, count) = query.range.dimensions();
    let start = DateTime::from_timestamp(
        now.timestamp().div_euclid(seconds) * seconds - (count - 1) * seconds,
        0,
    )
    .expect("options window");
    let (id, name, deleted, join) = match query.dimension {
        AnalyticsDimension::Model => ("l.model", "l.model", "0", ""),
        AnalyticsDimension::Account => (
            "l.provider_account_id",
            "a.name",
            "l.provider_account_id IS NOT NULL AND a.id IS NULL",
            "LEFT JOIN provider_accounts a ON a.id=l.provider_account_id",
        ),
    };
    let sql = format!(
        r#"SELECT {id}, {name}, {deleted} FROM request_logs l {join}
        WHERE l.created_at>=?1 AND l.created_at<?2
          AND (?3='' OR instr(lower(COALESCE({id},'')||' '||COALESCE({name},'')),lower(?3))>0)
        GROUP BY {id} ORDER BY {id} LIMIT 51 OFFSET ?4"#
    );
    let mut data = conn
        .prepare(&sql)?
        .query_map(
            params![
                start.to_rfc3339(),
                now.to_rfc3339(),
                query.search,
                query.page * 50
            ],
            |row| {
                Ok(AnalyticsGroup {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    deleted: row.get(2)?,
                    other: false,
                    attempts: 0,
                    failures: 0,
                    tokens: 0,
                })
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let has_more = data.len() > 50;
    data.truncate(50);
    Ok(AnalyticsOptions { data, has_more })
}

#[cfg(test)]
mod tests;
