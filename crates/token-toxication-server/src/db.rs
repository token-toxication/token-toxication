#[cfg(test)]
#[path = "codex_credits_tests.rs"]
mod codex_credits_tests;
#[path = "quota_capacity_db.rs"]
mod quota_capacity;
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::Arc,
};

use chrono::{DateTime, Duration, NaiveDate, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::{
    auth::{hash_secret, key_preview},
    codex_subscription::{canonicalize_legacy_codex_base_url, is_codex_subscription_auth},
    models::{
        ApiKeyRecord, ApiKeyView, CreateApiKeyRequest, CreateModelCatalogEntryRequest,
        CreateProviderAccountRequest, CreateProviderModelRouteRequest, Dashboard,
        ManagedCatalogModel, ModelCapabilities, ModelCatalogEntry, ModelUpstreamObservation,
        ProviderAccount, ProviderAccountRecord, ProviderModelRoute, RequestLog, RequestSummary,
        RequestTrend, RequestTrendBucket, UpdateApiKeyRequest, UpdateModelCatalogEntryRequest,
        UpdateProviderAccountRequest, UpdateProviderModelRouteRequest, UsageSummary,
    },
    provider_catalog::{default_wire_api_for_provider, normalize_provider_alias},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutableModelCatalogEntry {
    pub id: String,
    pub display_name: String,
    pub family: String,
    pub provider: String,
    pub wire_api: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct ProviderRouteSelection {
    pub account: ProviderAccountRecord,
    pub route_id: String,
    pub public_model_id: String,
    pub upstream_model_id: String,
    pub role: String,
    pub weight: u32,
    pub strip_params: Vec<String>,
}

#[derive(Clone)]
pub struct Db {
    conn: Arc<Mutex<Connection>>,
    pub(crate) analytics: crate::analytics::AnalyticsReader,
}

impl Db {
    pub async fn open(path: &Path) -> Result<Self, rusqlite::Error> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|err| rusqlite::Error::ToSqlConversionFailure(Box::new(err)))?;
        }

        // Named shared memory keeps the analytics reader on the same database in tests.
        let database_path = if path == Path::new(":memory:") {
            format!("file:tt-{}?mode=memory&cache=shared", Uuid::new_v4()).into()
        } else {
            std::path::absolute(path)
                .map_err(|err| rusqlite::Error::ToSqlConversionFailure(Box::new(err)))?
        };
        let mut conn = Connection::open(&database_path)?;
        conn.execute_batch(
            r#"
            PRAGMA journal_mode = WAL;
            PRAGMA foreign_keys = ON;

            CREATE TABLE IF NOT EXISTS api_keys (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                description TEXT NOT NULL DEFAULT '',
                key_hash TEXT NOT NULL UNIQUE,
                key_preview TEXT NOT NULL,
                is_active INTEGER NOT NULL DEFAULT 1,
                permissions TEXT NOT NULL DEFAULT '[]',
                rate_limit_per_minute INTEGER NOT NULL DEFAULT 0,
                concurrency_limit INTEGER NOT NULL DEFAULT 0,
                daily_cost_limit REAL NOT NULL DEFAULT 0,
                expires_at TEXT,
                created_at TEXT NOT NULL,
                last_used_at TEXT
            );

            CREATE TABLE IF NOT EXISTS provider_accounts (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                provider TEXT NOT NULL,
                base_url TEXT NOT NULL,
                auth_mode TEXT NOT NULL,
                wire_api TEXT NOT NULL DEFAULT 'anthropic-messages',
                api_key TEXT NOT NULL,
                is_active INTEGER NOT NULL DEFAULT 1,
                priority INTEGER NOT NULL DEFAULT 0,
                status TEXT NOT NULL DEFAULT 'healthy',
                last_error TEXT,
                created_at TEXT NOT NULL,
                last_used_at TEXT
            );

            CREATE TABLE IF NOT EXISTS request_logs (
                id TEXT PRIMARY KEY,
                api_key_id TEXT NOT NULL,
                provider_account_id TEXT,
                method TEXT NOT NULL,
                path TEXT NOT NULL,
                model TEXT,
                upstream_model TEXT,
                upstream_url TEXT,
                request_summary TEXT,
                status_code INTEGER NOT NULL,
                latency_ms INTEGER NOT NULL,
                input_tokens INTEGER NOT NULL DEFAULT 0,
                cached_input_tokens INTEGER NOT NULL DEFAULT 0,
                output_tokens INTEGER NOT NULL DEFAULT 0,
                otps REAL,
                cost_usd REAL NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                error TEXT
            );

            CREATE TABLE IF NOT EXISTS admin_sessions (
                token_hash TEXT PRIMARY KEY,
                username TEXT NOT NULL,
                expires_at TEXT NOT NULL,
                created_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS model_catalog (
                id TEXT PRIMARY KEY,
                display_name TEXT NOT NULL,
                family TEXT NOT NULL DEFAULT 'other',
                enabled INTEGER NOT NULL DEFAULT 1,
                managed INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS provider_model_routes (
                id TEXT PRIMARY KEY,
                public_model_id TEXT NOT NULL,
                provider_account_id TEXT NOT NULL,
                upstream_model_id TEXT NOT NULL,
                wire_api TEXT NOT NULL,
                role TEXT NOT NULL DEFAULT 'primary',
                enabled INTEGER NOT NULL DEFAULT 1,
                managed INTEGER NOT NULL DEFAULT 0,
                weight INTEGER NOT NULL DEFAULT 100,
                status TEXT NOT NULL DEFAULT 'healthy',
                last_error TEXT,
                last_status_code INTEGER,
                cooldown_until TEXT,
                last_used_at TEXT,
                strip_params TEXT NOT NULL DEFAULT '[]',
                created_at TEXT NOT NULL,
                FOREIGN KEY(public_model_id) REFERENCES model_catalog(id) ON DELETE CASCADE,
                FOREIGN KEY(provider_account_id) REFERENCES provider_accounts(id) ON DELETE CASCADE
            );

            CREATE TABLE IF NOT EXISTS managed_model_sources (
                model_id TEXT NOT NULL,
                provider_account_id TEXT NOT NULL,
                source_kind TEXT NOT NULL,
                upstream_model_id TEXT NOT NULL,
                display_name TEXT NOT NULL,
                family TEXT NOT NULL,
                wire_api TEXT NOT NULL,
                supported_in_api INTEGER NOT NULL DEFAULT 0,
                last_seen_at TEXT NOT NULL,
                PRIMARY KEY(model_id, provider_account_id, source_kind),
                FOREIGN KEY(model_id) REFERENCES model_catalog(id) ON DELETE CASCADE,
                FOREIGN KEY(provider_account_id) REFERENCES provider_accounts(id) ON DELETE CASCADE
            );

            CREATE TABLE IF NOT EXISTS provider_limits (
                id TEXT PRIMARY KEY,
                provider_account_id TEXT NOT NULL,
                scope_kind TEXT NOT NULL,
                scope_key TEXT NOT NULL DEFAULT '',
                kind TEXT NOT NULL,
                reason_code TEXT NOT NULL,
                observed_at TEXT NOT NULL,
                reset_at TEXT,
                next_check_at TEXT NOT NULL,
                revision INTEGER NOT NULL DEFAULT 1,
                FOREIGN KEY(provider_account_id) REFERENCES provider_accounts(id) ON DELETE CASCADE,
                UNIQUE(provider_account_id, scope_kind, scope_key)
            );

            CREATE INDEX IF NOT EXISTS idx_request_logs_created_at ON request_logs(created_at DESC);
            CREATE INDEX IF NOT EXISTS idx_api_keys_hash ON api_keys(key_hash);
            "#,
        )?;
        quota_capacity::migrate(&conn)?;
        ensure_column(
            &conn,
            "provider_accounts",
            "wire_api",
            "TEXT NOT NULL DEFAULT 'anthropic-messages'",
        )?;
        ensure_column(
            &conn,
            "provider_accounts",
            "max_running_requests",
            "INTEGER NOT NULL DEFAULT 0",
        )?;
        ensure_column(
            &conn,
            "provider_accounts",
            "allow_credits",
            "INTEGER NOT NULL DEFAULT 0",
        )?;
        ensure_column(&conn, "provider_accounts", "codex_quota_checked_at", "TEXT")?;
        ensure_column(
            &conn,
            "model_catalog",
            "declared_capabilities",
            "TEXT NOT NULL DEFAULT '{}'",
        )?;
        ensure_column(
            &conn,
            "managed_model_sources",
            "capabilities",
            "TEXT NOT NULL DEFAULT '{}'",
        )?;
        ensure_column(&conn, "managed_model_sources", "visibility", "TEXT")?;
        ensure_column(
            &conn,
            "managed_model_sources",
            "minimal_client_version",
            "TEXT",
        )?;
        ensure_column(
            &conn,
            "request_logs",
            "queue_wait_ms",
            "INTEGER NOT NULL DEFAULT 0",
        )?;
        ensure_column(&conn, "request_logs", "upstream_model", "TEXT")?;
        ensure_column(&conn, "request_logs", "upstream_url", "TEXT")?;
        ensure_column(&conn, "request_logs", "request_summary", "TEXT")?;
        ensure_column(
            &conn,
            "request_logs",
            "cached_input_tokens",
            "INTEGER NOT NULL DEFAULT 0",
        )?;
        ensure_column(&conn, "request_logs", "otps", "REAL")?;
        ensure_column(
            &conn,
            "request_logs",
            "overload_retry_count",
            "INTEGER NOT NULL DEFAULT 0",
        )?;
        ensure_column(
            &conn,
            "request_logs",
            "overload_retry_started",
            "INTEGER NOT NULL DEFAULT 0",
        )?;
        ensure_column(
            &conn,
            "request_logs",
            "overload_retry_exhausted",
            "INTEGER NOT NULL DEFAULT 0",
        )?;
        ensure_column(&conn, "request_logs", "overload_retry_skip_reason", "TEXT")?;
        ensure_column(
            &conn,
            "request_logs",
            "client_retry_advice_injected",
            "INTEGER NOT NULL DEFAULT 0",
        )?;
        ensure_column(
            &conn,
            "request_logs",
            "attempt_index",
            "INTEGER NOT NULL DEFAULT 0",
        )?;
        ensure_column(
            &conn,
            "request_logs",
            "output_started",
            "INTEGER NOT NULL DEFAULT 0",
        )?;
        ensure_column(&conn, "request_logs", "retry_after_ms", "INTEGER")?;
        ensure_column(
            &conn,
            "request_logs",
            "logical_request_id",
            "TEXT NOT NULL DEFAULT ''",
        )?;
        ensure_column(&conn, "request_logs", "ttft_ms", "INTEGER")?;
        ensure_column(&conn, "request_logs", "transport", "TEXT")?;
        ensure_column(&conn, "request_logs", "outcome", "TEXT")?;
        ensure_column(&conn, "request_logs", "is_overload_retry", "INTEGER")?;
        ensure_column(
            &conn,
            "provider_model_routes",
            "status",
            "TEXT NOT NULL DEFAULT 'healthy'",
        )?;
        ensure_column(&conn, "provider_model_routes", "last_error", "TEXT")?;
        ensure_column(
            &conn,
            "provider_model_routes",
            "last_status_code",
            "INTEGER",
        )?;
        ensure_column(&conn, "provider_model_routes", "cooldown_until", "TEXT")?;
        ensure_column(&conn, "provider_model_routes", "last_used_at", "TEXT")?;
        ensure_column(
            &conn,
            "provider_model_routes",
            "weight",
            "INTEGER NOT NULL DEFAULT 100",
        )?;
        ensure_column(
            &conn,
            "provider_model_routes",
            "strip_params",
            "TEXT NOT NULL DEFAULT '[]'",
        )?;
        ensure_column(
            &conn,
            "provider_model_routes",
            "managed",
            "INTEGER NOT NULL DEFAULT 0",
        )?;
        ensure_column(
            &conn,
            "model_catalog",
            "managed",
            "INTEGER NOT NULL DEFAULT 0",
        )?;
        let migrated_codex_accounts = migrate_legacy_codex_accounts(&mut conn)?;
        if migrated_codex_accounts > 0 {
            tracing::info!(
                migrated_codex_accounts,
                "migrated legacy Codex account modes and base URLs"
            );
        }
        migrate_legacy_managed_models(&conn)?;
        conn.execute_batch(
            r#"
            CREATE INDEX IF NOT EXISTS idx_provider_accounts_wire_api
                ON provider_accounts(wire_api, is_active, status);
            CREATE INDEX IF NOT EXISTS idx_model_catalog_enabled
                ON model_catalog(enabled, id);
            CREATE INDEX IF NOT EXISTS idx_provider_model_routes_lookup
                ON provider_model_routes(public_model_id, wire_api, enabled, role);
            CREATE INDEX IF NOT EXISTS idx_provider_model_routes_health
                ON provider_model_routes(enabled, status, cooldown_until);
            CREATE INDEX IF NOT EXISTS idx_provider_limits_account
                ON provider_limits(provider_account_id, scope_kind, scope_key);
            CREATE INDEX IF NOT EXISTS idx_provider_limits_due
                ON provider_limits(next_check_at);
            -- Retain the included-quota observation even while it is bypassed:
            -- revoking permission must take effect without another upstream read.
            -- A failed refresh cannot extend the freshness of credit availability.
            CREATE VIEW IF NOT EXISTS effective_provider_limits AS
                SELECT l.* FROM provider_limits l
                JOIN provider_accounts a ON a.id = l.provider_account_id
                WHERE (julianday(l.next_check_at) > julianday('now')
                       OR (a.auth_mode IN ('codex-manual-refresh', 'codex-device-oauth', 'codex-oauth')
                           AND l.reason_code IN ('codex_usage_limit_reached',
                               'codex_usage_limit_with_credits', 'codex_quota_unavailable')))
                  AND NOT (a.allow_credits = 1
                      AND a.auth_mode IN ('codex-manual-refresh', 'codex-device-oauth', 'codex-oauth')
                      AND l.scope_kind = 'account'
                      AND l.scope_key = 'codex_usage'
                      AND l.reason_code = 'codex_usage_limit_with_credits'
                      AND julianday(l.observed_at) > julianday('now', '-2 minutes'));
            CREATE INDEX IF NOT EXISTS idx_managed_model_sources_account
                ON managed_model_sources(provider_account_id, source_kind, last_seen_at);
            -- Long analytics windows must not re-read request rows or re-parse
            -- the same summary JSON four times. Keep every column read by the
            -- analytics queries, including the normalized usage expression, in
            -- one covering index.
            CREATE INDEX IF NOT EXISTS idx_request_logs_analytics
                ON request_logs(
                    created_at, model, provider_account_id, outcome, transport,
                    status_code, input_tokens, output_tokens, cached_input_tokens,
                    attempt_index, is_overload_retry, ttft_ms, latency_ms,
                    queue_wait_ms, otps,
                    (CASE WHEN json_valid(request_summary) THEN
                        json_extract(request_summary, '$.usageComplete') = 1
                     ELSE 0 END)
                );
            DROP INDEX IF EXISTS idx_provider_model_routes_primary;
            "#,
        )?;

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            analytics: crate::analytics::AnalyticsReader::new(database_path),
        })
    }

    pub async fn create_admin_session(
        &self,
        token: &str,
        username: &str,
        expires_at: DateTime<Utc>,
    ) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().await;
        conn.execute(
            "INSERT INTO admin_sessions (token_hash, username, expires_at, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![hash_secret(token), username, expires_at.to_rfc3339(), Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    pub async fn validate_admin_session(
        &self,
        token: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<String>, rusqlite::Error> {
        let conn = self.conn.lock().await;
        let record = conn
            .query_row(
                "SELECT username, expires_at FROM admin_sessions WHERE token_hash = ?1",
                params![hash_secret(token)],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?;

        let Some((username, expires_at)) = record else {
            return Ok(None);
        };
        let expires_at = parse_time_opt(Some(expires_at.as_str())).unwrap_or(now);
        if expires_at <= now {
            conn.execute(
                "DELETE FROM admin_sessions WHERE token_hash = ?1",
                params![hash_secret(token)],
            )?;
            return Ok(None);
        }
        Ok(Some(username))
    }

    pub async fn delete_admin_session(&self, token: &str) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().await;
        conn.execute(
            "DELETE FROM admin_sessions WHERE token_hash = ?1",
            params![hash_secret(token)],
        )?;
        Ok(())
    }

    pub async fn create_api_key(
        &self,
        input: CreateApiKeyRequest,
        secret: &str,
    ) -> Result<ApiKeyView, rusqlite::Error> {
        let now = Utc::now();
        let key = ApiKeyView {
            id: Uuid::new_v4().to_string(),
            name: input.name,
            description: input.description,
            key_preview: key_preview(secret),
            is_active: true,
            permissions: input.permissions,
            rate_limit_per_minute: input.rate_limit_per_minute,
            concurrency_limit: input.concurrency_limit,
            daily_cost_limit: input.daily_cost_limit,
            expires_at: input.expires_at,
            created_at: now,
            last_used_at: None,
        };

        let conn = self.conn.lock().await;
        conn.execute(
            "INSERT INTO api_keys
             (id, name, description, key_hash, key_preview, is_active, permissions,
              rate_limit_per_minute, concurrency_limit, daily_cost_limit, expires_at, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                &key.id,
                &key.name,
                &key.description,
                hash_secret(secret),
                &key.key_preview,
                bool_to_i64(key.is_active),
                serde_json::to_string(&key.permissions).unwrap_or_else(|_| "[]".into()),
                key.rate_limit_per_minute,
                key.concurrency_limit,
                key.daily_cost_limit,
                key.expires_at.map(|value| value.to_rfc3339()),
                key.created_at.to_rfc3339(),
            ],
        )?;

        Ok(key)
    }

    pub async fn list_api_keys(&self) -> Result<Vec<ApiKeyView>, rusqlite::Error> {
        let conn = self.conn.lock().await;
        let mut stmt = conn.prepare(
            "SELECT id, name, description, key_hash, key_preview, is_active, permissions,
                    rate_limit_per_minute, concurrency_limit, daily_cost_limit, expires_at,
                    created_at, last_used_at
             FROM api_keys
             ORDER BY created_at DESC",
        )?;
        rows_to_api_keys(&mut stmt, params![])
    }

    pub async fn validate_api_key(
        &self,
        secret: &str,
    ) -> Result<Option<ApiKeyRecord>, rusqlite::Error> {
        let hash = hash_secret(secret);
        let conn = self.conn.lock().await;
        let mut stmt = conn.prepare(
            "SELECT id, name, description, key_hash, key_preview, is_active, permissions,
                    rate_limit_per_minute, concurrency_limit, daily_cost_limit, expires_at,
                    created_at, last_used_at
             FROM api_keys WHERE key_hash = ?1",
        )?;
        let record = stmt.query_row(params![hash], api_key_from_row).optional()?;
        let Some(record) = record else {
            return Ok(None);
        };

        if !record.view.is_active {
            return Ok(None);
        }
        if record
            .view
            .expires_at
            .is_some_and(|expires_at| expires_at <= Utc::now())
        {
            return Ok(None);
        }

        conn.execute(
            "UPDATE api_keys SET last_used_at = ?1 WHERE id = ?2",
            params![Utc::now().to_rfc3339(), record.view.id],
        )?;
        Ok(Some(record))
    }

    pub async fn update_api_key(
        &self,
        id: &str,
        input: UpdateApiKeyRequest,
    ) -> Result<ApiKeyView, rusqlite::Error> {
        let current = self
            .get_api_key(id)
            .await?
            .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        let updated = ApiKeyView {
            id: current.id,
            name: input.name.unwrap_or(current.name),
            description: input.description.unwrap_or(current.description),
            key_preview: current.key_preview,
            is_active: input.is_active.unwrap_or(current.is_active),
            permissions: input.permissions.unwrap_or(current.permissions),
            rate_limit_per_minute: input
                .rate_limit_per_minute
                .unwrap_or(current.rate_limit_per_minute),
            concurrency_limit: input.concurrency_limit.unwrap_or(current.concurrency_limit),
            daily_cost_limit: input.daily_cost_limit.unwrap_or(current.daily_cost_limit),
            expires_at: input.expires_at.unwrap_or(current.expires_at),
            created_at: current.created_at,
            last_used_at: current.last_used_at,
        };
        let conn = self.conn.lock().await;
        conn.execute(
            "UPDATE api_keys SET name = ?1, description = ?2, is_active = ?3, permissions = ?4,
             rate_limit_per_minute = ?5, concurrency_limit = ?6, daily_cost_limit = ?7, expires_at = ?8
             WHERE id = ?9",
            params![
                &updated.name,
                &updated.description,
                bool_to_i64(updated.is_active),
                serde_json::to_string(&updated.permissions).unwrap_or_else(|_| "[]".into()),
                updated.rate_limit_per_minute,
                updated.concurrency_limit,
                updated.daily_cost_limit,
                updated.expires_at.map(|value| value.to_rfc3339()),
                &updated.id,
            ],
        )?;
        Ok(updated)
    }

    pub async fn delete_api_key(&self, id: &str) -> Result<bool, rusqlite::Error> {
        let conn = self.conn.lock().await;
        let deleted = conn.execute("DELETE FROM api_keys WHERE id = ?1", params![id])?;
        Ok(deleted > 0)
    }

    pub async fn get_api_key(&self, id: &str) -> Result<Option<ApiKeyView>, rusqlite::Error> {
        let conn = self.conn.lock().await;
        let mut stmt = conn.prepare(
            "SELECT id, name, description, key_hash, key_preview, is_active, permissions,
                    rate_limit_per_minute, concurrency_limit, daily_cost_limit, expires_at,
                    created_at, last_used_at
             FROM api_keys WHERE id = ?1",
        )?;
        stmt.query_row(params![id], api_key_from_row)
            .optional()
            .map(|record| record.map(|record| record.view))
    }

    pub async fn create_provider_account(
        &self,
        input: CreateProviderAccountRequest,
    ) -> Result<ProviderAccount, rusqlite::Error> {
        let now = Utc::now();
        let provider = normalize_provider(&input.provider);
        let auth_mode = normalize_auth_mode(&input.auth_mode);
        let account = ProviderAccount {
            id: Uuid::new_v4().to_string(),
            name: input.name,
            provider,
            base_url: normalize_provider_base_url(&input.base_url, &auth_mode),
            auth_mode,
            wire_api: normalize_wire_api(&input.wire_api, &input.provider),
            is_active: input.is_active,
            allow_credits: false,
            max_running_requests: input.max_running_requests,
            running_requests: 0,
            queued_requests: 0,
            status: "healthy".to_string(),
            last_error: None,
            created_at: now,
            last_used_at: None,
        };

        let conn = self.conn.lock().await;
        conn.execute(
            "INSERT INTO provider_accounts
             (id, name, provider, base_url, auth_mode, wire_api, api_key, is_active,
              status, created_at, max_running_requests)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                &account.id,
                &account.name,
                &account.provider,
                &account.base_url,
                &account.auth_mode,
                &account.wire_api,
                input.api_key,
                bool_to_i64(account.is_active),
                &account.status,
                account.created_at.to_rfc3339(),
                i64::from(account.max_running_requests),
            ],
        )?;
        Ok(account)
    }

    pub async fn list_provider_accounts(&self) -> Result<Vec<ProviderAccount>, rusqlite::Error> {
        let conn = self.conn.lock().await;
        let mut stmt = conn.prepare(
            "SELECT id, name, provider, base_url, auth_mode, wire_api, api_key, is_active,
                    status, last_error, created_at, last_used_at, max_running_requests, allow_credits
             FROM provider_accounts
             ORDER BY created_at DESC",
        )?;
        rows_to_accounts(&mut stmt, params![])
    }

    pub async fn list_model_catalog(&self) -> Result<Vec<ModelCatalogEntry>, rusqlite::Error> {
        let conn = self.conn.lock().await;
        let mut stmt = conn.prepare(
            "SELECT id, display_name, family, enabled, managed, created_at, declared_capabilities
             FROM model_catalog
             ORDER BY id ASC",
        )?;
        let mut entries = stmt
            .query_map([], model_catalog_from_row)?
            .collect::<Result<Vec<_>, _>>()?;
        let mut observations = all_upstream_observations(&conn)?;
        for entry in &mut entries {
            entry.upstream = observations.remove(&entry.id).unwrap_or_default();
        }
        Ok(entries)
    }

    /// Reconcile one provider account's authoritative model catalog.
    ///
    /// Sources are tracked per account so one subscription's disappearance
    /// cannot remove a model still offered by another account. Manual catalog
    /// entries and routes are never overwritten by this operation.
    pub async fn reconcile_managed_catalog(
        &self,
        provider_account_id: &str,
        source_kind: &str,
        models: &[ManagedCatalogModel],
    ) -> Result<(), rusqlite::Error> {
        let now = Utc::now().to_rfc3339();
        let current_ids: HashSet<&str> = models.iter().map(|model| model.id.as_str()).collect();
        let mut conn = self.conn.lock().await;
        let tx = conn.transaction()?;

        for model in models {
            tx.execute(
                "INSERT INTO model_catalog
                    (id, display_name, family, enabled, managed, created_at)
                 VALUES (?1, ?2, ?3, 1, 1, ?4)
                 ON CONFLICT(id) DO UPDATE SET
                    display_name = excluded.display_name,
                    family = excluded.family,
                    enabled = 1
                 WHERE model_catalog.managed = 1",
                params![&model.id, &model.display_name, &model.family, &now],
            )?;
            tx.execute(
                "INSERT INTO managed_model_sources
                    (model_id, provider_account_id, source_kind, upstream_model_id,
                     display_name, family, wire_api, supported_in_api, capabilities,
                     visibility, minimal_client_version, last_seen_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                 ON CONFLICT(model_id, provider_account_id, source_kind) DO UPDATE SET
                    upstream_model_id = excluded.upstream_model_id,
                    display_name = excluded.display_name,
                    family = excluded.family,
                    wire_api = excluded.wire_api,
                    supported_in_api = excluded.supported_in_api,
                    capabilities = excluded.capabilities,
                    visibility = excluded.visibility,
                    minimal_client_version = excluded.minimal_client_version,
                    last_seen_at = excluded.last_seen_at",
                params![
                    &model.id,
                    provider_account_id,
                    source_kind,
                    &model.upstream_model_id,
                    &model.display_name,
                    &model.family,
                    &model.wire_api,
                    bool_to_i64(model.supported_in_api),
                    serde_json::to_string(&model.capabilities).unwrap_or_else(|_| "{}".into()),
                    &model.visibility,
                    &model.minimal_client_version,
                    &now,
                ],
            )?;

            let managed: bool = tx.query_row(
                "SELECT managed FROM model_catalog WHERE id = ?1",
                params![&model.id],
                |row| Ok(row.get::<_, i64>(0)? == 1),
            )?;
            if !managed {
                continue;
            }
            if model.supported_in_api {
                let updated = tx.execute(
                    "UPDATE provider_model_routes
                     SET upstream_model_id = ?1, wire_api = ?2, enabled = 1,
                         status = 'healthy', last_error = NULL, last_status_code = NULL,
                         cooldown_until = NULL
                     WHERE public_model_id = ?3
                       AND provider_account_id = ?4
                       AND managed = 1",
                    params![
                        &model.upstream_model_id,
                        &model.wire_api,
                        &model.id,
                        provider_account_id,
                    ],
                )?;
                if updated == 0 {
                    tx.execute(
                        "INSERT INTO provider_model_routes
                            (id, public_model_id, provider_account_id, upstream_model_id,
                             wire_api, role, enabled, managed, weight, status,
                             strip_params, created_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, 'primary', 1, 1, 100,
                                 'healthy', '[]', ?6)",
                        params![
                            Uuid::new_v4().to_string(),
                            &model.id,
                            provider_account_id,
                            &model.upstream_model_id,
                            &model.wire_api,
                            &now,
                        ],
                    )?;
                }
            } else {
                tx.execute(
                    "DELETE FROM provider_model_routes
                     WHERE public_model_id = ?1
                       AND provider_account_id = ?2
                       AND managed = 1",
                    params![&model.id, provider_account_id],
                )?;
            }
        }

        let stale_ids: Vec<String> = {
            let mut stmt = tx.prepare(
                "SELECT model_id
                 FROM managed_model_sources
                 WHERE provider_account_id = ?1 AND source_kind = ?2",
            )?;
            stmt.query_map(params![provider_account_id, source_kind], |row| {
                row.get::<_, String>(0)
            })?
            .filter_map(Result::ok)
            .filter(|id| !current_ids.contains(id.as_str()))
            .collect()
        };
        for model_id in stale_ids {
            tx.execute(
                "DELETE FROM managed_model_sources
                 WHERE model_id = ?1 AND provider_account_id = ?2 AND source_kind = ?3",
                params![&model_id, provider_account_id, source_kind],
            )?;
            tx.execute(
                "DELETE FROM provider_model_routes
                 WHERE public_model_id = ?1 AND provider_account_id = ?2 AND managed = 1",
                params![&model_id, provider_account_id],
            )?;
        }
        tx.execute(
            "UPDATE model_catalog
             SET enabled = 0
             WHERE managed = 1
               AND NOT EXISTS (
                   SELECT 1 FROM managed_model_sources s WHERE s.model_id = model_catalog.id
               )",
            [],
        )?;
        tx.commit()
    }

    pub async fn create_model_catalog_entry(
        &self,
        input: CreateModelCatalogEntryRequest,
    ) -> Result<ModelCatalogEntry, rusqlite::Error> {
        let now = Utc::now();
        let id = input.id.trim().to_string();
        let display_name = default_display_name(input.display_name, &id);
        let entry = ModelCatalogEntry {
            id,
            display_name,
            family: normalize_family(&input.family),
            enabled: input.enabled,
            managed: false,
            created_at: now,
            declared: input.declared.normalized(),
            upstream: Vec::new(),
        };
        let conn = self.conn.lock().await;
        conn.execute(
            "INSERT INTO model_catalog
                (id, display_name, family, enabled, managed, created_at, declared_capabilities)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                &entry.id,
                &entry.display_name,
                &entry.family,
                bool_to_i64(entry.enabled),
                bool_to_i64(entry.managed),
                entry.created_at.to_rfc3339(),
                serde_json::to_string(&entry.declared).unwrap_or_else(|_| "{}".into()),
            ],
        )?;
        Ok(entry)
    }

    pub async fn update_model_catalog_entry(
        &self,
        id: &str,
        input: UpdateModelCatalogEntryRequest,
    ) -> Result<ModelCatalogEntry, rusqlite::Error> {
        let current = self
            .get_model_catalog_entry(id)
            .await?
            .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        let updated = ModelCatalogEntry {
            id: current.id,
            display_name: input
                .display_name
                .map(|value| default_display_name(value, &current.display_name))
                .unwrap_or(current.display_name),
            family: input
                .family
                .map(|value| normalize_family(&value))
                .unwrap_or(current.family),
            enabled: input.enabled.unwrap_or(current.enabled),
            managed: current.managed,
            created_at: current.created_at,
            declared: input
                .declared
                .map(ModelCapabilities::normalized)
                .unwrap_or(current.declared),
            upstream: current.upstream,
        };
        let conn = self.conn.lock().await;
        conn.execute(
            "UPDATE model_catalog
             SET display_name = ?1, family = ?2, enabled = ?3, declared_capabilities = ?4
             WHERE id = ?5",
            params![
                &updated.display_name,
                &updated.family,
                bool_to_i64(updated.enabled),
                serde_json::to_string(&updated.declared).unwrap_or_else(|_| "{}".into()),
                &updated.id,
            ],
        )?;
        Ok(updated)
    }

    pub async fn get_model_catalog_entry(
        &self,
        id: &str,
    ) -> Result<Option<ModelCatalogEntry>, rusqlite::Error> {
        let conn = self.conn.lock().await;
        let mut stmt = conn.prepare(
            "SELECT id, display_name, family, enabled, managed, created_at, declared_capabilities
             FROM model_catalog
             WHERE id = ?1",
        )?;
        let Some(mut entry) = stmt
            .query_row(params![id], model_catalog_from_row)
            .optional()?
        else {
            return Ok(None);
        };
        entry.upstream = upstream_observations(&conn, &entry.id)?;
        Ok(Some(entry))
    }

    pub async fn list_provider_model_routes(
        &self,
    ) -> Result<Vec<ProviderModelRoute>, rusqlite::Error> {
        let conn = self.conn.lock().await;
        let mut stmt = conn.prepare(
            "SELECT id, public_model_id, provider_account_id, upstream_model_id, wire_api,
                     role, enabled, managed, weight, status, last_error, last_status_code, cooldown_until,
                    last_used_at, strip_params, created_at
             FROM provider_model_routes
             ORDER BY public_model_id ASC,
                      CASE role WHEN 'primary' THEN 0 WHEN 'backup' THEN 1 ELSE 2 END,
                      created_at ASC",
        )?;
        let rows = stmt.query_map([], provider_model_route_from_row)?;
        rows.collect()
    }

    pub async fn create_provider_model_route(
        &self,
        input: CreateProviderModelRouteRequest,
    ) -> Result<ProviderModelRoute, rusqlite::Error> {
        let now = Utc::now();
        let route = ProviderModelRoute {
            id: Uuid::new_v4().to_string(),
            public_model_id: input.public_model_id.trim().to_string(),
            provider_account_id: input.provider_account_id.trim().to_string(),
            upstream_model_id: input.upstream_model_id.trim().to_string(),
            wire_api: normalize_wire_api(&input.wire_api, ""),
            role: normalize_route_role(&input.role),
            enabled: input.enabled,
            managed: false,
            weight: input.weight,
            status: "healthy".to_string(),
            last_error: None,
            last_status_code: None,
            cooldown_until: None,
            last_used_at: None,
            strip_params: normalize_strip_params(input.strip_params),
            created_at: now,
        };
        let conn = self.conn.lock().await;
        conn.execute(
            "INSERT INTO provider_model_routes
             (id, public_model_id, provider_account_id, upstream_model_id, wire_api, role,
              enabled, managed, weight, status, strip_params, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                &route.id,
                &route.public_model_id,
                &route.provider_account_id,
                &route.upstream_model_id,
                &route.wire_api,
                &route.role,
                bool_to_i64(route.enabled),
                bool_to_i64(route.managed),
                route.weight,
                &route.status,
                serde_json::to_string(&route.strip_params).unwrap_or_else(|_| "[]".into()),
                route.created_at.to_rfc3339(),
            ],
        )?;
        Ok(route)
    }

    pub async fn update_provider_model_route(
        &self,
        id: &str,
        input: UpdateProviderModelRouteRequest,
    ) -> Result<ProviderModelRoute, rusqlite::Error> {
        let current = self
            .get_provider_model_route(id)
            .await?
            .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        let route = ProviderModelRoute {
            id: current.id,
            public_model_id: input
                .public_model_id
                .map(|value| value.trim().to_string())
                .unwrap_or(current.public_model_id),
            provider_account_id: input
                .provider_account_id
                .map(|value| value.trim().to_string())
                .unwrap_or(current.provider_account_id),
            upstream_model_id: input
                .upstream_model_id
                .map(|value| value.trim().to_string())
                .unwrap_or(current.upstream_model_id),
            wire_api: input
                .wire_api
                .map(|value| normalize_wire_api(&value, ""))
                .unwrap_or(current.wire_api),
            role: input
                .role
                .map(|value| normalize_route_role(&value))
                .unwrap_or(current.role),
            enabled: input.enabled.unwrap_or(current.enabled),
            managed: current.managed,
            weight: input.weight.unwrap_or(current.weight),
            status: current.status,
            last_error: current.last_error,
            last_status_code: current.last_status_code,
            cooldown_until: current.cooldown_until,
            last_used_at: current.last_used_at,
            strip_params: input
                .strip_params
                .map(normalize_strip_params)
                .unwrap_or(current.strip_params),
            created_at: current.created_at,
        };
        let conn = self.conn.lock().await;
        conn.execute(
            "UPDATE provider_model_routes
             SET public_model_id = ?1, provider_account_id = ?2, upstream_model_id = ?3,
                 wire_api = ?4, role = ?5, enabled = ?6, strip_params = ?7, weight = ?8
             WHERE id = ?9",
            params![
                &route.public_model_id,
                &route.provider_account_id,
                &route.upstream_model_id,
                &route.wire_api,
                &route.role,
                bool_to_i64(route.enabled),
                serde_json::to_string(&route.strip_params).unwrap_or_else(|_| "[]".into()),
                route.weight,
                &route.id,
            ],
        )?;
        Ok(route)
    }

    pub async fn get_provider_model_route(
        &self,
        id: &str,
    ) -> Result<Option<ProviderModelRoute>, rusqlite::Error> {
        let conn = self.conn.lock().await;
        let mut stmt = conn.prepare(
            "SELECT id, public_model_id, provider_account_id, upstream_model_id, wire_api,
                     role, enabled, managed, weight, status, last_error, last_status_code, cooldown_until,
                    last_used_at, strip_params, created_at
             FROM provider_model_routes
             WHERE id = ?1",
        )?;
        stmt.query_row(params![id], provider_model_route_from_row)
            .optional()
    }

    pub async fn delete_provider_model_route(&self, id: &str) -> Result<bool, rusqlite::Error> {
        let conn = self.conn.lock().await;
        let deleted = conn.execute(
            "DELETE FROM provider_model_routes WHERE id = ?1",
            params![id],
        )?;
        Ok(deleted > 0)
    }

    pub async fn list_routable_model_catalog(
        &self,
        wire_apis: &[&str],
    ) -> Result<Vec<RoutableModelCatalogEntry>, rusqlite::Error> {
        let entries = self.list_routable_model_catalog_entries().await?;
        let mut models = Vec::new();
        for model in entries {
            if !wire_apis.contains(&model.wire_api.as_str())
                || models
                    .iter()
                    .any(|existing: &RoutableModelCatalogEntry| existing.id == model.id)
            {
                continue;
            }
            models.push(model);
        }
        Ok(models)
    }

    pub async fn list_routable_model_catalog_by_wire(
        &self,
    ) -> Result<Vec<RoutableModelCatalogEntry>, rusqlite::Error> {
        let entries = self.list_routable_model_catalog_entries().await?;
        let mut models = Vec::new();
        for model in entries {
            if models.iter().any(|existing: &RoutableModelCatalogEntry| {
                existing.id == model.id && existing.wire_api == model.wire_api
            }) {
                continue;
            }
            models.push(model);
        }
        Ok(models)
    }

    async fn list_routable_model_catalog_entries(
        &self,
    ) -> Result<Vec<RoutableModelCatalogEntry>, rusqlite::Error> {
        let conn = self.conn.lock().await;
        let now = Utc::now().to_rfc3339();
        let mut stmt = conn.prepare(
            "SELECT m.id, m.display_name, m.family, a.provider, r.wire_api, m.created_at
             FROM model_catalog m
             JOIN provider_model_routes r ON r.public_model_id = m.id
             JOIN provider_accounts a ON a.id = r.provider_account_id
             WHERE m.enabled = 1
               AND r.enabled = 1
               AND a.is_active = 1
               AND a.status != 'blocked'
               AND r.status != 'blocked'
               AND (r.cooldown_until IS NULL OR r.cooldown_until <= ?1)
               AND NOT EXISTS (
                   SELECT 1 FROM effective_provider_limits l
                   WHERE l.provider_account_id = a.id
                     AND (
                         l.scope_kind = 'account'
                         OR (l.scope_kind = 'model' AND l.scope_key = r.upstream_model_id)
                     )
               )
             ORDER BY m.id ASC,
                      CASE r.role WHEN 'primary' THEN 0 WHEN 'backup' THEN 1 ELSE 2 END,
                      r.created_at ASC",
        )?;
        let rows = stmt.query_map(params![now], |row| {
            Ok(RoutableModelCatalogEntry {
                id: row.get(0)?,
                display_name: row.get(1)?,
                family: row.get(2)?,
                provider: row.get(3)?,
                wire_api: row.get(4)?,
                created_at: parse_time(row.get::<_, String>(5)?.as_str()),
            })
        })?;
        rows.collect()
    }

    pub async fn list_provider_route_candidates(
        &self,
        wire_api: &str,
        model: &str,
    ) -> Result<Vec<ProviderRouteSelection>, rusqlite::Error> {
        let wire_api = normalize_wire_api(wire_api, "");
        let conn = self.conn.lock().await;
        let now = Utc::now().to_rfc3339();
        let mut stmt = conn.prepare(
            "SELECT a.id, a.name, a.provider, a.base_url, a.auth_mode, a.wire_api, a.api_key,
                    a.is_active, a.status, a.last_error, a.created_at, a.last_used_at,
                    r.id, r.public_model_id, r.upstream_model_id, r.role, r.weight, r.strip_params,
                    a.max_running_requests, a.allow_credits
             FROM model_catalog m
             JOIN provider_model_routes r ON r.public_model_id = m.id
             JOIN provider_accounts a ON a.id = r.provider_account_id
             WHERE m.id = ?2
               AND m.enabled = 1
               AND r.wire_api = ?1
               AND r.enabled = 1
               AND a.is_active = 1
               AND a.status != 'blocked'
               AND r.status != 'blocked'
               AND (r.cooldown_until IS NULL OR r.cooldown_until <= ?3)
               AND NOT EXISTS (
                   SELECT 1 FROM effective_provider_limits l
                   WHERE l.provider_account_id = a.id
                     AND (
                         l.scope_kind = 'account'
                         OR (l.scope_kind = 'model' AND l.scope_key = r.upstream_model_id)
                     )
               )
             ORDER BY CASE r.role WHEN 'primary' THEN 0 WHEN 'backup' THEN 1 ELSE 2 END,
                      r.created_at ASC",
        )?;
        let rows = stmt.query_map(params![wire_api, model, now], route_selection_from_row)?;
        rows.collect()
    }

    pub async fn has_limited_provider_route(
        &self,
        wire_api: &str,
        model: &str,
    ) -> Result<bool, rusqlite::Error> {
        let wire_api = normalize_wire_api(wire_api, "");
        let conn = self.conn.lock().await;
        conn.query_row(
            "SELECT EXISTS (
                 SELECT 1
                 FROM model_catalog m
                 JOIN provider_model_routes r ON r.public_model_id = m.id
                 JOIN provider_accounts a ON a.id = r.provider_account_id
                 JOIN effective_provider_limits l ON l.provider_account_id = a.id
                 WHERE m.id = ?2
                   AND m.enabled = 1
                   AND r.wire_api = ?1
                   AND r.enabled = 1
                   AND a.is_active = 1
                   AND a.status != 'blocked'
                   AND r.status != 'blocked'
                   AND (
                       l.scope_kind = 'account'
                       OR (l.scope_kind = 'model' AND l.scope_key = r.upstream_model_id)
                   )
             )",
            params![wire_api, model],
            |row| row.get::<_, bool>(0),
        )
    }

    pub async fn update_provider_account(
        &self,
        id: &str,
        input: UpdateProviderAccountRequest,
    ) -> Result<ProviderAccount, rusqlite::Error> {
        let current = self
            .get_provider_account(id)
            .await?
            .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        // Spending permission is not a credential repair. Keep the ordinary
        // account-edit behavior separate from a policy-only patch.
        if input.is_credits_policy_update() {
            let conn = self.conn.lock().await;
            conn.execute(
                "UPDATE provider_accounts SET allow_credits = ?1
                    AND auth_mode IN ('codex-manual-refresh', 'codex-device-oauth', 'codex-oauth')
                 WHERE id = ?2",
                params![input.allow_credits, id],
            )?;
            if input.allow_credits == Some(true) {
                conn.execute(
                    "UPDATE provider_limits SET next_check_at = MIN(next_check_at, ?1)
                     WHERE provider_account_id = ?2 AND scope_kind = 'account' AND scope_key = 'codex_usage'",
                    params![(Utc::now() + Duration::minutes(1)).to_rfc3339(), id],
                )?;
            }
            refresh_provider_availability(&conn, id)?;
            drop(conn);
            return self
                .get_provider_account(id)
                .await?
                .ok_or(rusqlite::Error::QueryReturnedNoRows);
        }
        let provider = input
            .provider
            .map(|provider| normalize_provider(&provider))
            .unwrap_or(current.provider);
        let wire_api = input
            .wire_api
            .map(|wire_api| normalize_wire_api(&wire_api, &provider))
            .unwrap_or(current.wire_api);
        let auth_mode = input
            .auth_mode
            .as_deref()
            .map(normalize_auth_mode)
            .unwrap_or_else(|| current.auth_mode.clone());
        let base_url = input
            .base_url
            .as_deref()
            .map(|url| normalize_provider_base_url(url, &auth_mode))
            .unwrap_or_else(|| normalize_provider_base_url(&current.base_url, &auth_mode));
        let allow_credits = is_codex_subscription_auth(&auth_mode) && current.allow_credits;
        let account = ProviderAccount {
            id: current.id,
            name: input.name.unwrap_or(current.name),
            provider,
            base_url,
            auth_mode,
            wire_api,
            is_active: input.is_active.unwrap_or(current.is_active),
            allow_credits,
            max_running_requests: input
                .max_running_requests
                .unwrap_or(current.max_running_requests),
            running_requests: 0,
            queued_requests: 0,
            status: current.status,
            last_error: current.last_error,
            created_at: current.created_at,
            last_used_at: current.last_used_at,
        };

        let conn = self.conn.lock().await;
        if let Some(api_key) = input.api_key {
            conn.execute(
                "UPDATE provider_accounts SET name = ?1, provider = ?2, base_url = ?3,
                 auth_mode = ?4, wire_api = ?5, api_key = ?6, is_active = ?7,
                 max_running_requests = ?9,
                 allow_credits = allow_credits AND ?4 IN ('codex-manual-refresh', 'codex-device-oauth', 'codex-oauth'),
                 status = 'healthy', last_error = NULL WHERE id = ?8",
                params![
                    &account.name,
                    &account.provider,
                    &account.base_url,
                    &account.auth_mode,
                    &account.wire_api,
                    api_key,
                    bool_to_i64(account.is_active),
                    &account.id,
                    i64::from(account.max_running_requests),
                ],
            )?;
        } else {
            conn.execute(
                "UPDATE provider_accounts SET name = ?1, provider = ?2, base_url = ?3,
                 auth_mode = ?4, wire_api = ?5, is_active = ?6,
                 max_running_requests = ?8,
                 allow_credits = allow_credits AND ?4 IN ('codex-manual-refresh', 'codex-device-oauth', 'codex-oauth'),
                 status = 'healthy', last_error = NULL WHERE id = ?7",
                params![
                    &account.name,
                    &account.provider,
                    &account.base_url,
                    &account.auth_mode,
                    &account.wire_api,
                    bool_to_i64(account.is_active),
                    &account.id,
                    i64::from(account.max_running_requests),
                ],
            )?;
        }
        if !is_codex_subscription_auth(&account.auth_mode) {
            conn.execute(
                "DELETE FROM provider_limits WHERE provider_account_id = ?1
                AND scope_kind = 'account' AND (scope_key = 'codex_usage'
                    OR (scope_key = '' AND reason_code = 'codex_usage_limit_reached'))",
                [&account.id],
            )?;
            conn.execute(
                "UPDATE provider_accounts SET codex_quota_checked_at = NULL WHERE id = ?1",
                [&account.id],
            )?;
        }
        refresh_provider_availability(&conn, &account.id)?;
        drop(conn);
        self.get_provider_account(&account.id)
            .await?
            .ok_or(rusqlite::Error::QueryReturnedNoRows)
    }

    pub async fn get_provider_account(
        &self,
        id: &str,
    ) -> Result<Option<ProviderAccount>, rusqlite::Error> {
        let conn = self.conn.lock().await;
        let mut stmt = conn.prepare(
            "SELECT id, name, provider, base_url, auth_mode, wire_api, api_key, is_active,
                    status, last_error, created_at, last_used_at, max_running_requests, allow_credits
             FROM provider_accounts WHERE id = ?1",
        )?;
        stmt.query_row(params![id], account_from_row)
            .optional()
            .map(|record| record.map(|record| record.account))
    }

    pub async fn get_provider_account_record(
        &self,
        id: &str,
    ) -> Result<Option<ProviderAccountRecord>, rusqlite::Error> {
        let conn = self.conn.lock().await;
        let mut stmt = conn.prepare(
            "SELECT id, name, provider, base_url, auth_mode, wire_api, api_key, is_active,
                    status, last_error, created_at, last_used_at, max_running_requests, allow_credits
             FROM provider_accounts WHERE id = ?1",
        )?;
        stmt.query_row(params![id], account_from_row).optional()
    }

    pub async fn update_provider_account_secret(
        &self,
        id: &str,
        api_key: &str,
    ) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().await;
        conn.execute(
            "UPDATE provider_accounts SET api_key = ?1 WHERE id = ?2",
            params![api_key, id],
        )?;
        Ok(())
    }

    pub async fn delete_provider_account(&self, id: &str) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().await;
        conn.execute("DELETE FROM provider_accounts WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub async fn mark_provider_result(
        &self,
        id: &str,
        status: &str,
        error: Option<&str>,
    ) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().await;
        if status == "healthy" {
            let now = Utc::now().to_rfc3339();
            conn.execute(
                "DELETE FROM provider_limits
                 WHERE provider_account_id = ?1
                   AND kind = 'rate_limited'
                   AND next_check_at <= ?2",
                params![id, &now],
            )?;
            conn.execute(
                "UPDATE provider_accounts
                 SET status = CASE
                         WHEN EXISTS (
                             SELECT 1 FROM provider_limits l
                             WHERE l.provider_account_id = provider_accounts.id
                               AND l.kind = 'quota_exhausted'
                         ) THEN CASE
                             WHEN EXISTS (
                                 SELECT 1 FROM provider_limits l
                                 WHERE l.provider_account_id = provider_accounts.id
                                   AND l.scope_kind = 'account'
                             ) THEN 'quota_exhausted'
                             ELSE 'partially_limited'
                         END
                         WHEN EXISTS (
                             SELECT 1 FROM provider_limits l
                             WHERE l.provider_account_id = provider_accounts.id
                         ) THEN 'rate_limited'
                         ELSE 'healthy'
                     END,
                     last_error = CASE
                         WHEN EXISTS (
                             SELECT 1 FROM provider_limits l
                             WHERE l.provider_account_id = provider_accounts.id
                         ) THEN last_error
                         ELSE NULL
                     END,
                     last_used_at = ?1
                 WHERE id = ?2",
                params![now, id],
            )?;
        } else {
            conn.execute(
                "UPDATE provider_accounts
                 SET status = ?1, last_error = ?2, last_used_at = ?3
                 WHERE id = ?4",
                params![status, error, Utc::now().to_rfc3339(), id],
            )?;
        }
        Ok(())
    }

    pub async fn record_provider_limit(
        &self,
        account_id: &str,
        upstream_model_id: Option<&str>,
        kind: &str,
        reason_code: &str,
        reset_at: Option<DateTime<Utc>>,
    ) -> Result<(), rusqlite::Error> {
        let now = Utc::now();
        let scope_kind = if upstream_model_id.is_some() {
            "model"
        } else {
            "account"
        };
        let scope_key = upstream_model_id.unwrap_or("");
        let next_check_at = match kind {
            "quota_exhausted" => reset_at
                .unwrap_or_else(|| now + Duration::hours(2))
                .min(now + Duration::hours(2)),
            _ => reset_at.unwrap_or_else(|| now + Duration::minutes(1)),
        };
        let conn = self.conn.lock().await;
        conn.execute(
            "INSERT INTO provider_limits
             (id, provider_account_id, scope_kind, scope_key, kind, reason_code,
              observed_at, reset_at, next_check_at, revision)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 1)
             ON CONFLICT(provider_account_id, scope_kind, scope_key) DO UPDATE SET
                 kind = excluded.kind,
                 reason_code = excluded.reason_code,
                 observed_at = excluded.observed_at,
                 reset_at = excluded.reset_at,
                 next_check_at = excluded.next_check_at,
                 revision = provider_limits.revision + 1",
            params![
                Uuid::new_v4().to_string(),
                account_id,
                scope_kind,
                scope_key,
                kind,
                reason_code,
                now.to_rfc3339(),
                reset_at.map(|value| value.to_rfc3339()),
                next_check_at.to_rfc3339(),
            ],
        )?;
        let status = if kind == "quota_exhausted" {
            if scope_kind == "account" {
                "quota_exhausted"
            } else {
                "partially_limited"
            }
        } else {
            "rate_limited"
        };
        conn.execute(
            "UPDATE provider_accounts
             SET status = ?1, last_error = ?2, last_used_at = ?3
             WHERE id = ?4 AND status != 'blocked'",
            params![status, reason_code, now.to_rfc3339(), account_id],
        )?;
        Ok(())
    }

    pub async fn clear_provider_limits(&self, account_id: &str) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().await;
        conn.execute(
            "DELETE FROM provider_limits WHERE provider_account_id = ?1",
            params![account_id],
        )?;
        refresh_provider_availability(&conn, account_id)?;
        Ok(())
    }

    /// A quota read may update its own observation, never a newer read or a
    /// still-cooling actual upstream rejection. Policy and observed quota remain
    /// separate so disabling credits immediately restores the included limit.
    pub(crate) async fn apply_codex_quota_observation(
        &self,
        account_id: &str,
        started: DateTime<Utc>,
        limit: Option<(&str, Option<DateTime<Utc>>)>,
    ) -> Result<(), rusqlite::Error> {
        let mut conn = self.conn.lock().await;
        let tx = conn.transaction()?;
        let applied = tx.execute(
            "UPDATE provider_accounts SET codex_quota_checked_at = ?1
             WHERE id = ?2 AND (codex_quota_checked_at IS NULL OR codex_quota_checked_at < ?1)",
            params![started.to_rfc3339(), account_id],
        )?;
        if applied == 0 {
            return Ok(());
        }
        let allow_credits: bool = tx.query_row(
            "SELECT allow_credits FROM provider_accounts WHERE id = ?1",
            [account_id],
            |row| row.get(0),
        )?;
        tx.execute(
            "DELETE FROM provider_limits WHERE provider_account_id = ?1
             AND scope_kind = 'account' AND (scope_key = 'codex_usage'
                 OR (scope_key = '' AND reason_code = 'codex_usage_limit_reached'))",
            [account_id],
        )?;
        if let Some((reason, reset_at)) = limit {
            let next_check_at = if allow_credits && reason == "codex_usage_limit_with_credits" {
                Utc::now() + Duration::minutes(1)
            } else {
                reset_at
                    .unwrap_or_else(|| Utc::now() + Duration::hours(2))
                    .min(Utc::now() + Duration::hours(2))
            };
            tx.execute(
                "INSERT INTO provider_limits
                 (id, provider_account_id, scope_kind, scope_key, kind, reason_code,
                  observed_at, reset_at, next_check_at, revision)
                 VALUES (?1, ?2, 'account', 'codex_usage', 'quota_exhausted', ?3, ?4, ?5, ?6, 1)",
                params![
                    Uuid::new_v4().to_string(),
                    account_id,
                    reason,
                    started.to_rfc3339(),
                    reset_at.map(|time| time.to_rfc3339()),
                    next_check_at.to_rfc3339()
                ],
            )?;
        }
        if limit.is_none()
            || (allow_credits
                && limit.is_some_and(|(reason, _)| reason == "codex_usage_limit_with_credits"))
        {
            tx.execute(
                "DELETE FROM provider_limits WHERE provider_account_id = ?1
                 AND NOT (scope_kind = 'account' AND scope_key = 'codex_usage')
                 AND kind = 'quota_exhausted'
                 AND next_check_at <= ?2 AND observed_at < ?2",
                params![account_id, started.to_rfc3339()],
            )?;
        }
        refresh_provider_availability(&tx, account_id)?;
        tx.commit()?;
        tracing::info!(
            account_id,
            allow_credits,
            quota_outcome = limit.map_or("available", |(reason, _)| reason),
            "Codex quota observation applied"
        );
        Ok(())
    }

    pub async fn clear_due_provider_limits(
        &self,
        account_id: &str,
        upstream_model_id: &str,
        now: DateTime<Utc>,
    ) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().await;
        conn.execute(
            "DELETE FROM provider_limits
             WHERE provider_account_id = ?1
               AND next_check_at <= ?2
               AND NOT (scope_kind = 'account' AND scope_key = 'codex_usage')
               AND (
                   scope_kind = 'account'
                   OR (scope_kind = 'model' AND scope_key = ?3)
               )",
            params![account_id, now.to_rfc3339(), upstream_model_id],
        )?;
        refresh_provider_availability(&conn, account_id)?;
        Ok(())
    }

    pub async fn due_codex_limit_account_ids(
        &self,
        now: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<String>, rusqlite::Error> {
        let conn = self.conn.lock().await;
        let mut stmt = conn.prepare(
            "SELECT DISTINCT a.id
             FROM provider_limits l
             JOIN provider_accounts a ON a.id = l.provider_account_id
             WHERE a.is_active = 1
               AND a.status != 'blocked'
               AND a.auth_mode IN ('codex-manual-refresh', 'codex-device-oauth', 'codex-oauth')
               AND l.next_check_at <= ?1
             ORDER BY l.next_check_at ASC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![now.to_rfc3339(), limit as i64], |row| row.get(0))?;
        rows.collect()
    }

    pub async fn reschedule_provider_limits(
        &self,
        account_id: &str,
        next_check_at: DateTime<Utc>,
    ) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().await;
        conn.execute(
            "UPDATE provider_limits
             SET next_check_at = ?1
             WHERE provider_account_id = ?2",
            params![next_check_at.to_rfc3339(), account_id],
        )?;
        Ok(())
    }

    pub async fn mark_route_success(
        &self,
        id: &str,
        status_code: u16,
    ) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().await;
        conn.execute(
            "UPDATE provider_model_routes
             SET status = 'healthy',
                 last_error = NULL,
                 last_status_code = ?1,
                 cooldown_until = NULL,
                 last_used_at = ?2
             WHERE id = ?3",
            params![status_code, Utc::now().to_rfc3339(), id],
        )?;
        Ok(())
    }

    pub async fn mark_route_failure(
        &self,
        id: &str,
        status: &str,
        last_status_code: Option<u16>,
        error: &str,
        cooldown_until: Option<DateTime<Utc>>,
    ) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().await;
        conn.execute(
            "UPDATE provider_model_routes
             SET status = ?1,
                 last_error = ?2,
                 last_status_code = ?3,
                 cooldown_until = ?4,
                 last_used_at = ?5
             WHERE id = ?6",
            params![
                status,
                error,
                last_status_code.map(i64::from),
                cooldown_until.map(|value| value.to_rfc3339()),
                Utc::now().to_rfc3339(),
                id,
            ],
        )?;
        Ok(())
    }

    pub async fn insert_request_log(&self, log: RequestLog) -> Result<(), rusqlite::Error> {
        self.insert_request_log_with_dimensions(log, None, None, None)
            .await
    }

    pub(crate) async fn insert_request_log_with_dimensions(
        &self,
        log: RequestLog,
        transport: Option<&str>,
        outcome: Option<&str>,
        is_overload_retry: Option<bool>,
    ) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().await;
        conn.execute(
            "INSERT INTO request_logs
             (id, api_key_id, provider_account_id, method, path, model, upstream_model,
              upstream_url, request_summary, status_code, latency_ms, input_tokens,
              cached_input_tokens, output_tokens, otps, cost_usd, created_at, error, queue_wait_ms,
               overload_retry_count, overload_retry_started, overload_retry_exhausted, overload_retry_skip_reason,
                client_retry_advice_injected, attempt_index, output_started, retry_after_ms,
                  logical_request_id, ttft_ms, transport, outcome, is_overload_retry)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30, ?31, ?32)",
            params![
                log.id,
                log.api_key_id,
                log.provider_account_id,
                log.method,
                log.path,
                log.model,
                log.upstream_model,
                log.upstream_url,
                log.request_summary
                    .as_ref()
                    .map(serde_json::to_string)
                    .transpose()
                    .unwrap_or_default(),
                log.status_code,
                log.latency_ms,
                log.input_tokens,
                log.cached_input_tokens,
                log.output_tokens,
                log.otps,
                log.cost_usd,
                log.created_at.to_rfc3339(),
                log.error,
                log.queue_wait_ms,
                log.overload_retry_count,
                log.overload_retry_started,
                log.overload_retry_exhausted,
                log.overload_retry_skip_reason,
                log.client_retry_advice_injected,
                log.attempt_index,
                log.output_started,
                log.retry_after_ms,
                log.logical_request_id,
                log.ttft_ms,
                transport,
                outcome,
                is_overload_retry,
            ],
        )?;
        Ok(())
    }

    pub async fn list_request_logs(&self, limit: u32) -> Result<Vec<RequestLog>, rusqlite::Error> {
        let conn = self.conn.lock().await;
        let mut stmt = conn.prepare(
            "SELECT id, api_key_id, provider_account_id, method, path, model, upstream_model,
                    upstream_url, request_summary, status_code, latency_ms, input_tokens,
                     cached_input_tokens, output_tokens, otps, cost_usd, created_at, error, queue_wait_ms,
                     overload_retry_count, overload_retry_started, overload_retry_exhausted, overload_retry_skip_reason,
                     client_retry_advice_injected, attempt_index, output_started, retry_after_ms,
                     logical_request_id, ttft_ms
             FROM request_logs
             ORDER BY created_at DESC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit], request_log_from_row)?;
        rows.collect()
    }

    pub async fn dashboard(&self) -> Result<Dashboard, rusqlite::Error> {
        let conn = self.conn.lock().await;
        let total_api_keys = count(&conn, "SELECT COUNT(*) FROM api_keys")?;
        let active_api_keys = count(&conn, "SELECT COUNT(*) FROM api_keys WHERE is_active = 1")?;
        let total_accounts = count(&conn, "SELECT COUNT(*) FROM provider_accounts")?;
        let healthy_accounts = count(
            &conn,
            "SELECT COUNT(*) FROM provider_accounts WHERE is_active = 1 AND status = 'healthy'",
        )?;
        let today = Utc::now().date_naive();
        let usage = usage_summary(&conn, today)?;
        let request_trend = request_trend(&conn, Utc::now())?;
        drop(conn);

        Ok(Dashboard {
            active_api_keys,
            total_api_keys,
            healthy_accounts,
            total_accounts,
            usage,
            accounts: self.list_provider_accounts().await?,
            recent_requests: self.list_request_logs(10).await?,
            request_trend,
            selection_failures: Vec::new(),
        })
    }
}

fn rows_to_api_keys<P>(
    stmt: &mut rusqlite::Statement<'_>,
    params: P,
) -> Result<Vec<ApiKeyView>, rusqlite::Error>
where
    P: rusqlite::Params,
{
    let rows = stmt.query_map(params, api_key_from_row)?;
    rows.map(|row| row.map(|record| record.view)).collect()
}

fn ensure_column(
    conn: &Connection,
    table_name: &str,
    column_name: &str,
    column_definition: &str,
) -> Result<(), rusqlite::Error> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table_name})"))?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let existing: String = row.get(1)?;
        if existing == column_name {
            return Ok(());
        }
    }
    conn.execute(
        &format!("ALTER TABLE {table_name} ADD COLUMN {column_name} {column_definition}"),
        [],
    )?;
    Ok(())
}

fn migrate_legacy_codex_accounts(conn: &mut Connection) -> Result<usize, rusqlite::Error> {
    let transaction = conn.transaction()?;
    let candidates = {
        let mut statement = transaction.prepare(
            "SELECT id, base_url FROM provider_accounts
             WHERE auth_mode IN ('codex-oauth', 'codex-manual-refresh')",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    let mut migrated = 0;
    for (id, base_url) in candidates {
        let canonical_base_url = canonicalize_legacy_codex_base_url(&base_url);
        migrated += transaction.execute(
            "UPDATE provider_accounts
             SET auth_mode = 'codex-manual-refresh', base_url = COALESCE(?1, base_url)
             WHERE id = ?2
               AND (auth_mode != 'codex-manual-refresh'
                    OR (?1 IS NOT NULL AND base_url != ?1))",
            params![canonical_base_url, id],
        )?;
    }
    transaction.commit()?;
    Ok(migrated)
}

fn clamp_u32(value: i64) -> u32 {
    u32::try_from(value.max(0)).unwrap_or(u32::MAX)
}

fn rows_to_accounts<P>(
    stmt: &mut rusqlite::Statement<'_>,
    params: P,
) -> Result<Vec<ProviderAccount>, rusqlite::Error>
where
    P: rusqlite::Params,
{
    let rows = stmt.query_map(params, account_from_row)?;
    rows.map(|row| row.map(|record| record.account)).collect()
}

fn refresh_provider_availability(
    conn: &Connection,
    account_id: &str,
) -> Result<(), rusqlite::Error> {
    conn.execute(
        "UPDATE provider_accounts
         SET status = CASE
                 WHEN status = 'blocked' THEN status
                 WHEN EXISTS (
                     SELECT 1 FROM provider_limits l
                     WHERE l.provider_account_id = provider_accounts.id
                       AND l.kind = 'quota_exhausted'
                       AND l.scope_kind = 'account'
                 ) THEN 'quota_exhausted'
                 WHEN EXISTS (
                     SELECT 1 FROM provider_limits l
                     WHERE l.provider_account_id = provider_accounts.id
                       AND l.kind = 'quota_exhausted'
                 ) THEN 'partially_limited'
                 WHEN EXISTS (
                     SELECT 1 FROM provider_limits l
                     WHERE l.provider_account_id = provider_accounts.id
                 ) THEN 'rate_limited'
                 ELSE 'healthy'
             END,
             last_error = CASE
                 WHEN status = 'blocked' THEN last_error
                 WHEN EXISTS (
                     SELECT 1 FROM provider_limits l
                     WHERE l.provider_account_id = provider_accounts.id
                 ) THEN last_error
                 ELSE NULL
             END
         WHERE id = ?1",
        params![account_id],
    )?;
    Ok(())
}

fn api_key_from_row(row: &rusqlite::Row<'_>) -> Result<ApiKeyRecord, rusqlite::Error> {
    let permissions: String = row.get(6)?;
    Ok(ApiKeyRecord {
        view: ApiKeyView {
            id: row.get(0)?,
            name: row.get(1)?,
            description: row.get(2)?,
            key_preview: row.get(4)?,
            is_active: row.get::<_, i64>(5)? == 1,
            permissions: serde_json::from_str(&permissions).unwrap_or_default(),
            rate_limit_per_minute: row.get::<_, i64>(7)? as u32,
            concurrency_limit: row.get::<_, i64>(8)? as u32,
            daily_cost_limit: row.get(9)?,
            expires_at: parse_time_opt(row.get::<_, Option<String>>(10)?.as_deref()),
            created_at: parse_time(row.get::<_, String>(11)?.as_str()),
            last_used_at: parse_time_opt(row.get::<_, Option<String>>(12)?.as_deref()),
        },
        key_hash: row.get(3)?,
    })
}

fn account_from_row(row: &rusqlite::Row<'_>) -> Result<ProviderAccountRecord, rusqlite::Error> {
    Ok(ProviderAccountRecord {
        account: ProviderAccount {
            id: row.get(0)?,
            name: row.get(1)?,
            provider: row.get(2)?,
            base_url: row.get(3)?,
            auth_mode: row.get(4)?,
            wire_api: row.get(5)?,
            is_active: row.get::<_, i64>(7)? == 1,
            allow_credits: row.get::<_, i64>("allow_credits")? == 1,
            // Read by name: account rows and route-selection rows place it differently.
            max_running_requests: clamp_u32(row.get::<_, i64>("max_running_requests")?),
            running_requests: 0,
            queued_requests: 0,
            status: row.get(8)?,
            last_error: row.get(9)?,
            created_at: parse_time(row.get::<_, String>(10)?.as_str()),
            last_used_at: parse_time_opt(row.get::<_, Option<String>>(11)?.as_deref()),
        },
        api_key: row.get(6)?,
    })
}

fn model_catalog_from_row(row: &rusqlite::Row<'_>) -> Result<ModelCatalogEntry, rusqlite::Error> {
    Ok(ModelCatalogEntry {
        id: row.get(0)?,
        display_name: row.get(1)?,
        family: row.get(2)?,
        enabled: row.get::<_, i64>(3)? == 1,
        managed: row.get::<_, i64>(4)? == 1,
        created_at: parse_time(row.get::<_, String>(5)?.as_str()),
        declared: parse_capabilities(&row.get::<_, String>(6)?),
        upstream: Vec::new(),
    })
}

fn parse_capabilities(value: &str) -> ModelCapabilities {
    serde_json::from_str(value).unwrap_or_default()
}

fn upstream_observation_from_row(
    row: &rusqlite::Row<'_>,
) -> Result<(String, ModelUpstreamObservation), rusqlite::Error> {
    let model_id = row.get(0)?;
    Ok((
        model_id,
        ModelUpstreamObservation {
            provider_account_id: row.get(1)?,
            provider_account_name: row.get(2)?,
            upstream_model_id: row.get(3)?,
            supported_in_api: row.get::<_, i64>(4)? == 1,
            visibility: row.get(5)?,
            minimal_client_version: row.get(6)?,
            capabilities: parse_capabilities(&row.get::<_, String>(7)?),
            observed_at: parse_time(row.get::<_, String>(8)?.as_str()),
        },
    ))
}

fn all_upstream_observations(
    conn: &Connection,
) -> Result<HashMap<String, Vec<ModelUpstreamObservation>>, rusqlite::Error> {
    let mut stmt = conn.prepare(
        "SELECT s.model_id, s.provider_account_id, a.name, s.upstream_model_id,
                s.supported_in_api, s.visibility, s.minimal_client_version,
                s.capabilities, s.last_seen_at
         FROM managed_model_sources s
         JOIN provider_accounts a ON a.id = s.provider_account_id
         ORDER BY s.model_id ASC, a.name ASC",
    )?;
    let rows = stmt.query_map([], upstream_observation_from_row)?;
    let mut grouped: HashMap<String, Vec<ModelUpstreamObservation>> = HashMap::new();
    for row in rows {
        let (model_id, observation) = row?;
        grouped.entry(model_id).or_default().push(observation);
    }
    Ok(grouped)
}

fn upstream_observations(
    conn: &Connection,
    model_id: &str,
) -> Result<Vec<ModelUpstreamObservation>, rusqlite::Error> {
    let mut stmt = conn.prepare(
        "SELECT s.model_id, s.provider_account_id, a.name, s.upstream_model_id,
                s.supported_in_api, s.visibility, s.minimal_client_version,
                s.capabilities, s.last_seen_at
         FROM managed_model_sources s
         JOIN provider_accounts a ON a.id = s.provider_account_id
         WHERE s.model_id = ?1
         ORDER BY a.name ASC",
    )?;
    let rows = stmt.query_map(params![model_id], upstream_observation_from_row)?;
    rows.map(|row| row.map(|(_, observation)| observation))
        .collect()
}

/// Migrate legacy Codex subscription models that predate provider-catalog
/// sources. Most legacy entries are identified by their Codex route. The
/// GPT-5.6 subscription entries are also migrated by their stable model IDs
/// because older installations exposed them before a route was created; those
/// rows otherwise remain permanently manual and can never be reconciled.
fn migrate_legacy_managed_models(conn: &Connection) -> Result<(), rusqlite::Error> {
    conn.execute(
        "UPDATE model_catalog
         SET managed = 1, enabled = 1
         WHERE managed = 0
           AND (
               EXISTS (
                   SELECT 1
                   FROM provider_model_routes r
                   JOIN provider_accounts a ON a.id = r.provider_account_id
                   WHERE r.public_model_id = model_catalog.id
                     AND (
                         a.auth_mode = 'codex-oauth'
                         OR a.auth_mode = 'codex-manual-refresh'
                         OR a.auth_mode = 'codex-device-oauth'
                     )
               )
               OR (
                   model_catalog.id IN ('gpt-5.6-sol', 'gpt-5.6-terra', 'gpt-5.6-luna')
                   AND NOT EXISTS (
                       SELECT 1 FROM provider_model_routes r
                       WHERE r.public_model_id = model_catalog.id
                   )
                   AND EXISTS (
                       SELECT 1 FROM provider_accounts a
                       WHERE a.auth_mode = 'codex-oauth'
                          OR a.auth_mode = 'codex-manual-refresh'
                          OR a.auth_mode = 'codex-device-oauth'
                   )
               )
           )",
        [],
    )?;
    conn.execute(
        "UPDATE provider_model_routes
         SET managed = 1
         WHERE managed = 0
           AND EXISTS (
               SELECT 1
               FROM model_catalog m
               JOIN provider_accounts a ON a.id = provider_model_routes.provider_account_id
               WHERE m.id = provider_model_routes.public_model_id
                 AND m.managed = 1
                 AND (
                     a.auth_mode = 'codex-oauth'
                     OR a.auth_mode = 'codex-manual-refresh'
                     OR a.auth_mode = 'codex-device-oauth'
                 )
           )",
        [],
    )?;
    Ok(())
}

fn provider_model_route_from_row(
    row: &rusqlite::Row<'_>,
) -> Result<ProviderModelRoute, rusqlite::Error> {
    let strip_params: String = row.get(14)?;
    Ok(ProviderModelRoute {
        id: row.get(0)?,
        public_model_id: row.get(1)?,
        provider_account_id: row.get(2)?,
        upstream_model_id: row.get(3)?,
        wire_api: row.get(4)?,
        role: row.get(5)?,
        enabled: row.get::<_, i64>(6)? == 1,
        managed: row.get::<_, i64>(7)? == 1,
        weight: row.get::<_, i64>(8)? as u32,
        status: row.get(9)?,
        last_error: row.get(10)?,
        last_status_code: row.get::<_, Option<i64>>(11)?.map(|value| value as u16),
        cooldown_until: parse_time_opt(row.get::<_, Option<String>>(12)?.as_deref()),
        last_used_at: parse_time_opt(row.get::<_, Option<String>>(13)?.as_deref()),
        strip_params: serde_json::from_str(&strip_params).unwrap_or_default(),
        created_at: parse_time(row.get::<_, String>(15)?.as_str()),
    })
}

fn route_selection_from_row(
    row: &rusqlite::Row<'_>,
) -> Result<ProviderRouteSelection, rusqlite::Error> {
    let strip_params: String = row.get(17)?;
    Ok(ProviderRouteSelection {
        account: account_from_row(row)?,
        route_id: row.get(12)?,
        public_model_id: row.get(13)?,
        upstream_model_id: row.get(14)?,
        role: row.get(15)?,
        weight: row.get::<_, i64>(16)? as u32,
        strip_params: serde_json::from_str(&strip_params).unwrap_or_default(),
    })
}

fn request_log_from_row(row: &rusqlite::Row<'_>) -> Result<RequestLog, rusqlite::Error> {
    let request_summary: Option<String> = row.get(8)?;
    let latency_ms = row.get::<_, i64>(10)? as u64;
    let output_tokens = row.get::<_, i64>(13)? as u64;
    let otps = row.get::<_, Option<f64>>(14)?;
    Ok(RequestLog {
        id: row.get(0)?,
        api_key_id: row.get(1)?,
        provider_account_id: row.get(2)?,
        method: row.get(3)?,
        path: row.get(4)?,
        model: row.get(5)?,
        upstream_model: row.get(6)?,
        upstream_url: row.get(7)?,
        request_summary: request_summary
            .as_deref()
            .and_then(|value| serde_json::from_str::<RequestSummary>(value).ok()),
        status_code: row.get::<_, i64>(9)? as u16,
        latency_ms,
        input_tokens: row.get::<_, i64>(11)? as u64,
        cached_input_tokens: row.get::<_, i64>(12)? as u64,
        output_tokens,
        otps,
        cost_usd: row.get(15)?,
        created_at: parse_time(row.get::<_, String>(16)?.as_str()),
        error: row.get(17)?,
        queue_wait_ms: row.get::<_, i64>(18)? as u64,
        overload_retry_count: row.get::<_, i64>(19)? as u8,
        overload_retry_started: row.get::<_, i64>(20)? != 0,
        overload_retry_exhausted: row.get::<_, i64>(21)? != 0,
        overload_retry_skip_reason: row.get(22)?,
        client_retry_advice_injected: row.get::<_, i64>(23)? != 0,
        attempt_index: row.get::<_, i64>(24)? as u8,
        output_started: row.get::<_, i64>(25)? != 0,
        retry_after_ms: row.get::<_, Option<i64>>(26)?.map(|value| value as u64),
        logical_request_id: row.get(27)?,
        ttft_ms: row.get::<_, Option<i64>>(28)?.map(|value| value as u64),
    })
}

fn count(conn: &Connection, sql: &str) -> Result<u64, rusqlite::Error> {
    conn.query_row(sql, [], |row| row.get::<_, i64>(0))
        .map(|value| value as u64)
}

fn usage_summary(conn: &Connection, today: NaiveDate) -> Result<UsageSummary, rusqlite::Error> {
    let prefix = today.to_string();
    let (
        requests_today,
        tokens_today,
        input_tokens_today,
        cached_input_tokens_today,
        estimated_cost_today,
    ) = conn.query_row(
        "SELECT COUNT(*),
                COALESCE(SUM(input_tokens + output_tokens), 0),
                COALESCE(SUM(input_tokens), 0),
                COALESCE(SUM(cached_input_tokens), 0),
                COALESCE(SUM(cost_usd), 0)
         FROM request_logs
         WHERE created_at LIKE ?1 || '%'",
        params![prefix],
        |row| {
            Ok((
                row.get::<_, i64>(0)? as u64,
                row.get::<_, i64>(1)? as u64,
                row.get::<_, i64>(2)? as u64,
                row.get::<_, i64>(3)? as u64,
                row.get::<_, f64>(4)?,
            ))
        },
    )?;
    let (total_requests, total_tokens) = conn.query_row(
        "SELECT COUNT(*), COALESCE(SUM(input_tokens + output_tokens), 0) FROM request_logs",
        [],
        |row| Ok((row.get::<_, i64>(0)? as u64, row.get::<_, i64>(1)? as u64)),
    )?;

    Ok(UsageSummary {
        requests_today,
        tokens_today,
        input_tokens_today,
        cached_input_tokens_today,
        total_requests,
        total_tokens,
        estimated_cost_today,
    })
}

const REQUEST_TREND_BUCKET_COUNT: i64 = 12;
const REQUEST_TREND_BUCKET_SECONDS: i64 = 5 * 60;

fn request_trend(conn: &Connection, now: DateTime<Utc>) -> Result<RequestTrend, rusqlite::Error> {
    let current_bucket_started_at =
        now.timestamp().div_euclid(REQUEST_TREND_BUCKET_SECONDS) * REQUEST_TREND_BUCKET_SECONDS;
    let window_started_at =
        current_bucket_started_at - (REQUEST_TREND_BUCKET_COUNT - 1) * REQUEST_TREND_BUCKET_SECONDS;
    let window_ended_at = current_bucket_started_at + REQUEST_TREND_BUCKET_SECONDS;
    let window_started_at_text = DateTime::from_timestamp(window_started_at, 0)
        .expect("request trend start is in range")
        .to_rfc3339();
    let window_ended_at_text = DateTime::from_timestamp(window_ended_at, 0)
        .expect("request trend end is in range")
        .to_rfc3339();
    let mut buckets = (0..REQUEST_TREND_BUCKET_COUNT)
        .map(|index| RequestTrendBucket {
            started_at: DateTime::from_timestamp(
                window_started_at + index * REQUEST_TREND_BUCKET_SECONDS,
                0,
            )
            .expect("request trend timestamp is in range"),
            request_count: 0,
        })
        .collect::<Vec<_>>();

    let mut stmt = conn.prepare(
        "SELECT (unixepoch(created_at) - ?1) / ?2 AS bucket_index, COUNT(*)
         FROM request_logs
         WHERE created_at >= ?3 AND created_at < ?4
         GROUP BY bucket_index
         ORDER BY bucket_index",
    )?;
    let rows = stmt.query_map(
        params![
            window_started_at,
            REQUEST_TREND_BUCKET_SECONDS,
            window_started_at_text,
            window_ended_at_text
        ],
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
    )?;
    for row in rows {
        let (index, count) = row?;
        if let Some(bucket) = usize::try_from(index)
            .ok()
            .and_then(|index| buckets.get_mut(index))
        {
            bucket.request_count = count as u64;
        }
    }

    Ok(RequestTrend {
        window_started_at: DateTime::from_timestamp(window_started_at, 0)
            .expect("request trend start is in range"),
        window_ended_at: DateTime::from_timestamp(window_ended_at, 0)
            .expect("request trend end is in range"),
        bucket_duration_seconds: REQUEST_TREND_BUCKET_SECONDS as u64,
        buckets,
    })
}

fn parse_time(value: &str) -> DateTime<Utc> {
    parse_time_opt(Some(value)).unwrap_or_else(Utc::now)
}

fn parse_time_opt(value: Option<&str>) -> Option<DateTime<Utc>> {
    value
        .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
        .map(|value| value.with_timezone(&Utc))
}

fn bool_to_i64(value: bool) -> i64 {
    i64::from(value)
}

fn normalize_provider(value: &str) -> String {
    normalize_provider_alias(value)
}

fn normalize_auth_mode(value: &str) -> String {
    match value.trim().to_lowercase().as_str() {
        "bearer" | "authorization" => "bearer".to_string(),
        "x-goog-api-key" | "google-api-key" | "goog-api-key" | "gemini-api-key" => {
            "x-goog-api-key".to_string()
        }
        "codex" | "codex-oauth" | "codex-manual-refresh" | "chatgpt" | "chatgpt-oauth" => {
            "codex-manual-refresh".to_string()
        }
        "codex-device-oauth" => "codex-device-oauth".to_string(),
        "antigravity" | "antigravity-oauth" | "google-antigravity" => {
            "antigravity-oauth".to_string()
        }
        _ => "x-api-key".to_string(),
    }
}

fn normalize_wire_api(value: &str, provider: &str) -> String {
    match value.trim().to_lowercase().as_str() {
        "anthropic" | "anthropic-messages" | "messages" | "claude" => {
            "anthropic-messages".to_string()
        }
        "openai" | "openai-chat" | "chat" | "chat-completions" => "openai-chat".to_string(),
        "openai-responses" | "responses" | "codex" => "openai-responses".to_string(),
        "gemini" | "gemini-generate-content" | "generate-content" | "generatecontent" => {
            "gemini-generate-content".to_string()
        }
        "" => default_wire_api_for_provider(provider)
            .unwrap_or("anthropic-messages")
            .to_string(),
        _ => "anthropic-messages".to_string(),
    }
}

fn normalize_base_url(value: &str) -> String {
    value.trim().trim_end_matches('/').to_string()
}

fn normalize_provider_base_url(value: &str, auth_mode: &str) -> String {
    let base_url = normalize_base_url(value);
    if is_codex_subscription_auth(auth_mode) {
        canonicalize_legacy_codex_base_url(&base_url).unwrap_or(base_url)
    } else {
        base_url
    }
}

fn normalize_family(value: &str) -> String {
    match value.trim().to_lowercase().as_str() {
        "" => "other".to_string(),
        "anthropic" | "claude" => "anthropic".to_string(),
        "openai" | "gpt" | "codex" | "codex-subscription" | "chatgpt" => "openai".to_string(),
        "google" | "google-ai" | "google-ai-studio" | "gemini" | "gemini-code-assist"
        | "cloudcode" => "gemini".to_string(),
        "z.ai" | "zai" | "zhipu" | "zhipuai" => "glm".to_string(),
        other => other.to_string(),
    }
}

fn normalize_route_role(value: &str) -> String {
    match value.trim().to_lowercase().as_str() {
        "backup" | "secondary" | "fallback" => "backup".to_string(),
        _ => "primary".to_string(),
    }
}

fn normalize_strip_params(values: Vec<String>) -> Vec<String> {
    normalize_string_list(values)
}

/// Trim, drop empty entries, and drop duplicates while keeping first-seen order.
fn normalize_string_list(values: Vec<String>) -> Vec<String> {
    let mut params = Vec::new();
    for value in values {
        let value = value.trim();
        if value.is_empty() || params.iter().any(|existing| existing == value) {
            continue;
        }
        params.push(value.to_string());
    }
    params
}

fn default_display_name(value: String, fallback: &str) -> String {
    let value = value.trim();
    if value.is_empty() {
        fallback.to_string()
    } else {
        value.to_string()
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn analytics_reads_do_not_wait_for_the_relay_connection_mutex() {
        let db = super::Db::open(std::path::Path::new(":memory:"))
            .await
            .unwrap();
        let _guard = db.conn.lock().await;
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            db.analytics.history(Default::default()),
        )
        .await;
        assert!(result.unwrap().is_ok());
    }

    use super::*;
    use serde_json::json;

    #[test]
    fn migrates_existing_codex_routes_to_managed_catalog_entries() {
        let conn = Connection::open_in_memory().expect("open in-memory database");
        conn.execute_batch(
            "
            CREATE TABLE model_catalog (
                id TEXT PRIMARY KEY,
                enabled INTEGER NOT NULL DEFAULT 0,
                managed INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE provider_accounts (
                id TEXT PRIMARY KEY,
                auth_mode TEXT NOT NULL
            );
            CREATE TABLE provider_model_routes (
                public_model_id TEXT NOT NULL,
                provider_account_id TEXT NOT NULL,
                upstream_model_id TEXT NOT NULL,
                wire_api TEXT NOT NULL,
                managed INTEGER NOT NULL DEFAULT 0
            );
            INSERT INTO model_catalog (id) VALUES ('gpt-6.1-sol');
            INSERT INTO model_catalog (id) VALUES ('gpt-5.6-luna');
            INSERT INTO model_catalog (id) VALUES ('gpt-custom-alias');
            INSERT INTO model_catalog (id) VALUES ('custom-codex-alias');
            INSERT INTO model_catalog (id) VALUES ('deepseek-v4-pro');
            INSERT INTO provider_accounts (id, auth_mode) VALUES ('codex', 'codex-device-oauth');
            INSERT INTO provider_accounts (id, auth_mode) VALUES ('openai', 'bearer');
            INSERT INTO provider_model_routes
                (public_model_id, provider_account_id, upstream_model_id, wire_api)
                VALUES ('gpt-6.1-sol', 'codex', 'gpt-6.1-sol', 'openai-responses');
            INSERT INTO provider_model_routes
                (public_model_id, provider_account_id, upstream_model_id, wire_api)
                VALUES ('gpt-custom-alias', 'openai', 'gpt-custom-alias', 'openai-responses');
            INSERT INTO provider_model_routes
                (public_model_id, provider_account_id, upstream_model_id, wire_api)
                VALUES ('custom-codex-alias', 'codex', 'gpt-6.1-sol', 'openai-responses');
            INSERT INTO provider_model_routes
                (public_model_id, provider_account_id, upstream_model_id, wire_api)
                VALUES ('deepseek-v4-pro', 'openai', 'deepseek-v4-pro', 'openai-chat');
            ",
        )
        .expect("seed legacy catalog");

        migrate_legacy_managed_models(&conn).expect("migrate legacy managed models");

        let managed: Vec<(String, i64, i64)> = conn
            .prepare("SELECT id, managed, enabled FROM model_catalog ORDER BY id")
            .expect("prepare catalog query")
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .expect("query catalog")
            .collect::<Result<_, _>>()
            .expect("collect catalog");
        assert_eq!(
            managed,
            vec![
                ("custom-codex-alias".to_string(), 1, 1),
                ("deepseek-v4-pro".to_string(), 0, 0),
                ("gpt-5.6-luna".to_string(), 1, 1),
                ("gpt-6.1-sol".to_string(), 1, 1),
                ("gpt-custom-alias".to_string(), 0, 0),
            ]
        );
    }

    #[tokio::test]
    async fn reconciles_managed_models_and_removes_stale_account_routes() {
        let path =
            std::env::temp_dir().join(format!("token-toxication-{}.sqlite3", Uuid::new_v4()));
        let db = Db::open(&path).await.expect("open test database");
        let account = db
            .create_provider_account(CreateProviderAccountRequest {
                name: "Codex".to_string(),
                provider: "codex-subscription".to_string(),
                base_url: "https://chatgpt.com/backend-api".to_string(),
                auth_mode: "codex-device-oauth".to_string(),
                wire_api: "openai-responses".to_string(),
                api_key: "refresh-token".to_string(),
                is_active: true,
                max_running_requests: 0,
            })
            .await
            .expect("create Codex account");
        let model = ManagedCatalogModel {
            id: "gpt-managed".to_string(),
            display_name: "GPT Managed".to_string(),
            family: "openai".to_string(),
            upstream_model_id: "gpt-managed".to_string(),
            wire_api: "openai-responses".to_string(),
            supported_in_api: true,
            capabilities: ModelCapabilities {
                context_window: Some(500_000),
                max_context_window: Some(872_000),
                reasoning_levels: vec!["low".into(), "max".into()],
                default_reasoning_level: Some("low".into()),
                input_modalities: vec!["text".into(), "image".into()],
                service_tiers: vec!["priority".into()],
            },
            visibility: Some("list".into()),
            minimal_client_version: Some("0.166.0".into()),
        };

        db.reconcile_managed_catalog(&account.id, "provider_catalog", &[model])
            .await
            .expect("reconcile managed catalog");
        let entry = db
            .get_model_catalog_entry("gpt-managed")
            .await
            .expect("read managed model")
            .expect("managed model exists");
        assert!(entry.managed);
        assert!(entry.enabled);
        assert_eq!(entry.upstream.len(), 1);
        assert_eq!(entry.upstream[0].capabilities.context_window, Some(500_000));
        assert_eq!(
            entry.upstream[0].capabilities.max_context_window,
            Some(872_000)
        );
        assert_eq!(
            entry.upstream[0].minimal_client_version.as_deref(),
            Some("0.166.0")
        );
        assert_eq!(db.list_provider_model_routes().await.unwrap().len(), 1);

        let manual = db
            .create_model_catalog_entry(
                serde_json::from_value(json!({
                    "id": "manual-model",
                    "declared": {
                        "contextWindow": 128000,
                        "reasoningLevels": ["low", "high"],
                        "inputModalities": ["text"]
                    }
                }))
                .unwrap(),
            )
            .await
            .expect("create manual model");
        assert_eq!(manual.declared.context_window, Some(128_000));
        assert_eq!(manual.declared.reasoning_levels, vec!["low", "high"]);
        assert!(manual.upstream.is_empty());
        let updated = db
            .update_model_catalog_entry(
                "manual-model",
                serde_json::from_value(json!({
                    "declared": {"maxContextWindow": 256000}
                }))
                .unwrap(),
            )
            .await
            .expect("update manual metadata");
        assert_eq!(updated.declared.max_context_window, Some(256_000));
        assert_eq!(updated.declared.context_window, None);
        assert!(updated.upstream.is_empty());

        db.reconcile_managed_catalog(&account.id, "provider_catalog", &[])
            .await
            .expect("remove stale managed catalog");
        let entry = db
            .get_model_catalog_entry("gpt-managed")
            .await
            .expect("read stale managed model")
            .expect("managed model is retained for history");
        assert!(entry.managed);
        assert!(!entry.enabled);
        assert!(db.list_provider_model_routes().await.unwrap().is_empty());

        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn usage_summary_tracks_cached_input_tokens_today() {
        let path =
            std::env::temp_dir().join(format!("token-toxication-{}.sqlite3", Uuid::new_v4()));
        let db = Db::open(&path).await.expect("open test database");

        {
            let conn = db.conn.lock().await;
            let empty = usage_summary(
                &conn,
                NaiveDate::from_ymd_opt(2026, 7, 19).expect("valid date"),
            )
            .expect("build empty usage summary");
            assert_eq!(empty.requests_today, 0);
            assert_eq!(empty.tokens_today, 0);
            assert_eq!(empty.input_tokens_today, 0);
            assert_eq!(empty.cached_input_tokens_today, 0);
        }

        for (id, timestamp, input_tokens, cached_input_tokens, output_tokens) in [
            ("today", "2026-07-19T04:00:00Z", 100, 60, 20),
            ("yesterday", "2026-07-18T04:00:00Z", 40, 40, 10),
        ] {
            db.insert_request_log(RequestLog {
                id: id.to_string(),
                logical_request_id: id.to_string(),
                api_key_id: "test-key".to_string(),
                provider_account_id: None,
                method: "POST".to_string(),
                path: "/openai/v1/responses".to_string(),
                model: Some("test-model".to_string()),
                upstream_model: None,
                upstream_url: None,
                request_summary: None,
                status_code: 200,
                latency_ms: 10,
                ttft_ms: None,
                queue_wait_ms: 0,
                overload_retry_count: 0,
                overload_retry_started: false,
                overload_retry_exhausted: false,
                overload_retry_skip_reason: None,
                client_retry_advice_injected: false,
                input_tokens,
                cached_input_tokens,
                output_tokens,
                otps: Some(100.0),
                cost_usd: 0.0,
                created_at: DateTime::parse_from_rfc3339(timestamp)
                    .expect("parse request timestamp")
                    .with_timezone(&Utc),
                error: None,
                attempt_index: 0,
                output_started: false,
                retry_after_ms: None,
            })
            .await
            .expect("insert request log");
        }

        let conn = db.conn.lock().await;
        let summary = usage_summary(
            &conn,
            NaiveDate::from_ymd_opt(2026, 7, 19).expect("valid date"),
        )
        .expect("build usage summary");
        drop(conn);

        assert_eq!(summary.requests_today, 1);
        assert_eq!(summary.tokens_today, 120);
        assert_eq!(summary.input_tokens_today, 100);
        assert_eq!(summary.cached_input_tokens_today, 60);
        assert_eq!(summary.total_requests, 2);
        assert_eq!(summary.total_tokens, 170);

        drop(db);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn startup_adds_cached_tokens_to_legacy_request_logs() {
        let path =
            std::env::temp_dir().join(format!("token-toxication-{}.sqlite3", Uuid::new_v4()));
        let conn = Connection::open(&path).expect("open legacy database");
        conn.execute_batch(
            r#"
            CREATE TABLE request_logs (
                id TEXT PRIMARY KEY,
                api_key_id TEXT NOT NULL,
                provider_account_id TEXT,
                method TEXT NOT NULL,
                path TEXT NOT NULL,
                model TEXT,
                upstream_model TEXT,
                upstream_url TEXT,
                request_summary TEXT,
                status_code INTEGER NOT NULL,
                latency_ms INTEGER NOT NULL,
                input_tokens INTEGER NOT NULL DEFAULT 0,
                output_tokens INTEGER NOT NULL DEFAULT 0,
                cost_usd REAL NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                error TEXT
            );
            INSERT INTO request_logs (
                id, api_key_id, method, path, status_code, latency_ms,
                input_tokens, output_tokens, created_at
            ) VALUES (
                'legacy-request', 'legacy-key', 'POST', '/openai/v1/responses',
                200, 10, 12, 4, '2026-07-19T04:00:00+00:00'
            );
            "#,
        )
        .expect("seed legacy request log");
        drop(conn);

        let db = Db::open(&path).await.expect("migrate legacy database");
        let logs = db.list_request_logs(1).await.expect("read migrated log");

        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].input_tokens, 12);
        assert_eq!(logs[0].cached_input_tokens, 0);
        assert_eq!(logs[0].output_tokens, 4);
        assert_eq!(logs[0].otps, None);

        drop(db);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn startup_creates_the_analytics_covering_index() {
        let db = super::Db::open(std::path::Path::new(":memory:"))
            .await
            .unwrap();
        let conn = db.conn.lock().await;
        let sql: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master
                 WHERE type = 'index' AND name = 'idx_request_logs_analytics'",
                [],
                |row| row.get(0),
            )
            .expect("analytics covering index");
        assert!(sql.contains("created_at"), "{sql}");
        assert!(sql.contains("json_valid(request_summary)"), "{sql}");
        assert!(sql.contains("usageComplete"), "{sql}");
    }

    #[tokio::test]
    async fn request_trend_counts_real_five_minute_intervals() {
        let path =
            std::env::temp_dir().join(format!("token-toxication-{}.sqlite3", Uuid::new_v4()));
        let db = Db::open(&path).await.expect("open test database");
        let now = DateTime::parse_from_rfc3339("2026-07-15T02:02:00Z")
            .expect("parse now")
            .with_timezone(&Utc);

        for (index, timestamp) in [
            "2026-07-15T01:04:59Z",
            "2026-07-15T01:05:00Z",
            "2026-07-15T01:09:59Z",
            "2026-07-15T01:10:00Z",
            "2026-07-15T01:35:00Z",
            "2026-07-15T02:00:00Z",
            "2026-07-15T02:02:00Z",
            "2026-07-15T02:05:00Z",
        ]
        .into_iter()
        .enumerate()
        {
            db.insert_request_log(RequestLog {
                id: format!("request-{index}"),
                logical_request_id: format!("request-{index}"),
                api_key_id: "test-key".to_string(),
                provider_account_id: None,
                method: "POST".to_string(),
                path: "/openai/v1/responses".to_string(),
                model: Some("test-model".to_string()),
                upstream_model: None,
                upstream_url: None,
                request_summary: None,
                status_code: 200,
                latency_ms: 10,
                ttft_ms: None,
                queue_wait_ms: 0,
                overload_retry_count: 0,
                overload_retry_started: false,
                overload_retry_exhausted: false,
                overload_retry_skip_reason: None,
                client_retry_advice_injected: false,
                input_tokens: 1,
                cached_input_tokens: 0,
                output_tokens: 1,
                otps: Some(100.0),
                cost_usd: 0.0,
                created_at: DateTime::parse_from_rfc3339(timestamp)
                    .expect("parse request timestamp")
                    .with_timezone(&Utc),
                error: None,
                attempt_index: 0,
                output_started: false,
                retry_after_ms: None,
            })
            .await
            .expect("insert request log");
        }

        let conn = db.conn.lock().await;
        let trend = request_trend(&conn, now).expect("build request trend");
        drop(conn);

        assert_eq!(trend.bucket_duration_seconds, 300);
        assert_eq!(trend.buckets.len(), 12);
        assert_eq!(
            trend.window_started_at.to_rfc3339(),
            "2026-07-15T01:05:00+00:00"
        );
        assert_eq!(
            trend.window_ended_at.to_rfc3339(),
            "2026-07-15T02:05:00+00:00"
        );
        assert_eq!(trend.buckets[0].request_count, 2);
        assert_eq!(trend.buckets[1].request_count, 1);
        assert_eq!(trend.buckets[6].request_count, 1);
        assert_eq!(trend.buckets[11].request_count, 2);
        assert_eq!(
            trend
                .buckets
                .iter()
                .map(|bucket| bucket.request_count)
                .sum::<u64>(),
            6
        );

        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn primary_route_wins_and_rewrites_upstream_model() {
        let path =
            std::env::temp_dir().join(format!("token-toxication-{}.sqlite3", Uuid::new_v4()));
        let db = Db::open(&path).await.expect("open test database");

        let backup = db
            .create_provider_account(CreateProviderAccountRequest {
                name: "Backup".to_string(),
                provider: "openai-compatible".to_string(),
                base_url: "https://backup.example.com/".to_string(),
                auth_mode: "bearer".to_string(),
                wire_api: "openai-chat".to_string(),
                api_key: "backup-key".to_string(),
                is_active: true,
                max_running_requests: 0,
            })
            .await
            .expect("create backup account");
        let primary = db
            .create_provider_account(CreateProviderAccountRequest {
                name: "Primary".to_string(),
                provider: "minimax".to_string(),
                base_url: "https://minimax.example.com/".to_string(),
                auth_mode: "bearer".to_string(),
                wire_api: "openai-chat".to_string(),
                api_key: "primary-key".to_string(),
                is_active: true,
                max_running_requests: 0,
            })
            .await
            .expect("create primary account");
        db.create_model_catalog_entry(CreateModelCatalogEntryRequest {
            id: "MiniMax-M3".to_string(),
            display_name: String::new(),
            family: "minimax".to_string(),
            enabled: true,
            declared: Default::default(),
        })
        .await
        .expect("create catalog model");
        db.create_provider_model_route(CreateProviderModelRouteRequest {
            public_model_id: "MiniMax-M3".to_string(),
            provider_account_id: backup.id,
            upstream_model_id: "backup-minimax-m3".to_string(),
            wire_api: "openai-chat".to_string(),
            role: "backup".to_string(),
            enabled: true,
            weight: 100,
            strip_params: Vec::new(),
        })
        .await
        .expect("create backup route");
        db.create_provider_model_route(CreateProviderModelRouteRequest {
            public_model_id: "MiniMax-M3".to_string(),
            provider_account_id: primary.id,
            upstream_model_id: "MiniMax-M3".to_string(),
            wire_api: "openai-chat".to_string(),
            role: "primary".to_string(),
            enabled: true,
            weight: 100,
            strip_params: Vec::new(),
        })
        .await
        .expect("create primary route");

        let selected = db
            .list_provider_route_candidates("openai-chat", "MiniMax-M3")
            .await
            .expect("list candidates")
            .into_iter()
            .next()
            .expect("selected provider");

        assert_eq!(selected.account.account.provider, "minimax");
        assert_eq!(
            selected.account.account.base_url,
            "https://minimax.example.com"
        );
        assert_eq!(selected.public_model_id, "MiniMax-M3");
        assert_eq!(selected.upstream_model_id, "MiniMax-M3");
        assert!(
            db.list_provider_route_candidates("openai-chat", "minimax-m3")
                .await
                .expect("list lowercase candidates")
                .is_empty()
        );

        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn multiple_primary_routes_persist_weights_and_update_in_place() {
        let path =
            std::env::temp_dir().join(format!("token-toxication-{}.sqlite3", Uuid::new_v4()));
        let db = Db::open(&path).await.expect("open test database");
        let first = db
            .create_provider_account(CreateProviderAccountRequest {
                name: "First".to_string(),
                provider: "openai".to_string(),
                base_url: "https://first.example.com".to_string(),
                auth_mode: "bearer".to_string(),
                wire_api: "openai-responses".to_string(),
                api_key: "first-key".to_string(),
                is_active: true,
                max_running_requests: 0,
            })
            .await
            .expect("create first account");
        let second = db
            .create_provider_account(CreateProviderAccountRequest {
                name: "Second".to_string(),
                provider: "openai".to_string(),
                base_url: "https://second.example.com".to_string(),
                auth_mode: "bearer".to_string(),
                wire_api: "openai-responses".to_string(),
                api_key: "second-key".to_string(),
                is_active: true,
                max_running_requests: 0,
            })
            .await
            .expect("create second account");
        db.create_model_catalog_entry(CreateModelCatalogEntryRequest {
            id: "gpt-test".to_string(),
            display_name: String::new(),
            family: "openai".to_string(),
            enabled: true,
            declared: Default::default(),
        })
        .await
        .expect("create model");

        let first_route = db
            .create_provider_model_route(CreateProviderModelRouteRequest {
                public_model_id: "gpt-test".to_string(),
                provider_account_id: first.id,
                upstream_model_id: "gpt-test".to_string(),
                wire_api: "openai-responses".to_string(),
                role: "primary".to_string(),
                enabled: true,
                weight: 100,
                strip_params: Vec::new(),
            })
            .await
            .expect("create first primary");
        db.create_provider_model_route(CreateProviderModelRouteRequest {
            public_model_id: "gpt-test".to_string(),
            provider_account_id: second.id,
            upstream_model_id: "gpt-test".to_string(),
            wire_api: "openai-responses".to_string(),
            role: "primary".to_string(),
            enabled: true,
            weight: 300,
            strip_params: Vec::new(),
        })
        .await
        .expect("create second primary");

        let candidates = db
            .list_provider_route_candidates("openai-responses", "gpt-test")
            .await
            .expect("list candidates");
        assert_eq!(candidates.len(), 2);
        assert_eq!(
            candidates.iter().map(|route| route.weight).sum::<u32>(),
            400
        );

        let updated = db
            .update_provider_model_route(
                &first_route.id,
                UpdateProviderModelRouteRequest {
                    public_model_id: None,
                    provider_account_id: None,
                    upstream_model_id: None,
                    wire_api: None,
                    role: None,
                    enabled: None,
                    weight: Some(250),
                    strip_params: None,
                },
            )
            .await
            .expect("update weight");
        assert_eq!(updated.id, first_route.id);
        assert_eq!(updated.weight, 250);

        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn backup_route_is_selected_after_primary_is_blocked() {
        let path =
            std::env::temp_dir().join(format!("token-toxication-{}.sqlite3", Uuid::new_v4()));
        let db = Db::open(&path).await.expect("open test database");

        let primary = db
            .create_provider_account(CreateProviderAccountRequest {
                name: "Primary".to_string(),
                provider: "deepseek".to_string(),
                base_url: "https://primary.example.com/".to_string(),
                auth_mode: "bearer".to_string(),
                wire_api: "openai-chat".to_string(),
                api_key: "primary-key".to_string(),
                is_active: true,
                max_running_requests: 0,
            })
            .await
            .expect("create primary account");
        let backup = db
            .create_provider_account(CreateProviderAccountRequest {
                name: "Backup".to_string(),
                provider: "deepseek".to_string(),
                base_url: "https://backup.example.com/".to_string(),
                auth_mode: "bearer".to_string(),
                wire_api: "openai-chat".to_string(),
                api_key: "backup-key".to_string(),
                is_active: true,
                max_running_requests: 0,
            })
            .await
            .expect("create backup account");
        db.create_model_catalog_entry(CreateModelCatalogEntryRequest {
            id: "deepseek-v4-pro".to_string(),
            display_name: String::new(),
            family: "deepseek".to_string(),
            enabled: true,
            declared: Default::default(),
        })
        .await
        .expect("create catalog model");
        db.create_provider_model_route(CreateProviderModelRouteRequest {
            public_model_id: "deepseek-v4-pro".to_string(),
            provider_account_id: primary.id.clone(),
            upstream_model_id: "deepseek-v4-pro".to_string(),
            wire_api: "openai-chat".to_string(),
            role: "primary".to_string(),
            enabled: true,
            weight: 100,
            strip_params: Vec::new(),
        })
        .await
        .expect("create primary route");
        db.create_provider_model_route(CreateProviderModelRouteRequest {
            public_model_id: "deepseek-v4-pro".to_string(),
            provider_account_id: backup.id,
            upstream_model_id: "deepseek-v4-pro-backup".to_string(),
            wire_api: "openai-chat".to_string(),
            role: "backup".to_string(),
            enabled: true,
            weight: 100,
            strip_params: Vec::new(),
        })
        .await
        .expect("create backup route");

        db.mark_provider_result(&primary.id, "blocked", Some("401"))
            .await
            .expect("mark primary blocked");

        let selected = db
            .list_provider_route_candidates("openai-chat", "deepseek-v4-pro")
            .await
            .expect("list candidates")
            .into_iter()
            .next()
            .expect("selected provider");

        assert_eq!(selected.account.account.name, "Backup");
        assert_eq!(selected.upstream_model_id, "deepseek-v4-pro-backup");

        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn backup_route_is_selected_after_primary_route_cools_down() {
        let path =
            std::env::temp_dir().join(format!("token-toxication-{}.sqlite3", Uuid::new_v4()));
        let db = Db::open(&path).await.expect("open test database");

        let primary = db
            .create_provider_account(CreateProviderAccountRequest {
                name: "Primary".to_string(),
                provider: "deepseek".to_string(),
                base_url: "https://primary.example.com/".to_string(),
                auth_mode: "bearer".to_string(),
                wire_api: "openai-chat".to_string(),
                api_key: "primary-key".to_string(),
                is_active: true,
                max_running_requests: 0,
            })
            .await
            .expect("create primary account");
        let backup = db
            .create_provider_account(CreateProviderAccountRequest {
                name: "Backup".to_string(),
                provider: "deepseek".to_string(),
                base_url: "https://backup.example.com/".to_string(),
                auth_mode: "bearer".to_string(),
                wire_api: "openai-chat".to_string(),
                api_key: "backup-key".to_string(),
                is_active: true,
                max_running_requests: 0,
            })
            .await
            .expect("create backup account");
        db.create_model_catalog_entry(CreateModelCatalogEntryRequest {
            id: "deepseek-v4-flash".to_string(),
            display_name: String::new(),
            family: "deepseek".to_string(),
            enabled: true,
            declared: Default::default(),
        })
        .await
        .expect("create catalog model");
        let primary_route = db
            .create_provider_model_route(CreateProviderModelRouteRequest {
                public_model_id: "deepseek-v4-flash".to_string(),
                provider_account_id: primary.id.clone(),
                upstream_model_id: "deepseek-v4-flash".to_string(),
                wire_api: "openai-chat".to_string(),
                role: "primary".to_string(),
                enabled: true,
                weight: 100,
                strip_params: vec!["temperature".to_string()],
            })
            .await
            .expect("create primary route");
        db.create_provider_model_route(CreateProviderModelRouteRequest {
            public_model_id: "deepseek-v4-flash".to_string(),
            provider_account_id: backup.id,
            upstream_model_id: "deepseek-v4-flash-backup".to_string(),
            wire_api: "openai-chat".to_string(),
            role: "backup".to_string(),
            enabled: true,
            weight: 100,
            strip_params: Vec::new(),
        })
        .await
        .expect("create backup route");

        let selected = db
            .list_provider_route_candidates("openai-chat", "deepseek-v4-flash")
            .await
            .expect("list primary candidates")
            .into_iter()
            .next()
            .expect("primary selected");
        assert_eq!(selected.route_id, primary_route.id);
        assert_eq!(selected.strip_params, vec!["temperature"]);

        db.mark_route_failure(
            &primary_route.id,
            "cooling_down",
            Some(429),
            "upstream returned 429",
            Some(Utc::now() + chrono::Duration::seconds(60)),
        )
        .await
        .expect("mark route cooling down");

        let selected = db
            .list_provider_route_candidates("openai-chat", "deepseek-v4-flash")
            .await
            .expect("list backup candidates")
            .into_iter()
            .next()
            .expect("backup selected");

        assert_eq!(selected.account.account.name, "Backup");
        assert_eq!(selected.upstream_model_id, "deepseek-v4-flash-backup");

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn openai_compatible_provider_aliases_default_to_chat() {
        for provider in [
            "deepseek",
            "qwen",
            "dashscope",
            "kimi",
            "kimi-for-coding",
            "moonshot",
            "moonshotai",
            "moonshotai-cn",
            "Z. AI",
            "zai-coding-plan",
            "Zhipu. AI",
            "zhipuai-coding-plan",
            "glm",
        ] {
            assert_eq!(normalize_wire_api("", provider), "openai-chat");
        }
        assert_eq!(normalize_provider("kimi"), "kimi-for-coding");
        assert_eq!(normalize_provider("moonshot"), "moonshotai");
        assert_eq!(normalize_provider("Z. AI"), "zai");
        assert_eq!(normalize_provider("Zhipu. AI"), "zhipuai");
    }

    #[test]
    fn minimax_provider_aliases_default_to_anthropic_messages() {
        for provider in [
            "minimax",
            "MiniMax Token Plan",
            "minimax-coding-plan",
            "minimax-cn",
            "MiniMax CN Token Plan",
            "minimax-cn-coding-plan",
        ] {
            assert_eq!(normalize_wire_api("", provider), "anthropic-messages");
        }
        assert_eq!(
            normalize_provider("MiniMax Token Plan"),
            "minimax-coding-plan"
        );
        assert_eq!(
            normalize_provider("MiniMax CN Token Plan"),
            "minimax-cn-coding-plan"
        );
    }

    #[test]
    fn codex_subscription_aliases_default_to_responses() {
        assert_eq!(normalize_provider("codex"), "codex-subscription");
        assert_eq!(normalize_auth_mode("chatgpt-oauth"), "codex-manual-refresh");
        assert_eq!(
            normalize_auth_mode("codex-device-oauth"),
            "codex-device-oauth"
        );
        assert_eq!(
            normalize_wire_api("", "codex-subscription"),
            "openai-responses"
        );
    }

    #[tokio::test]
    async fn codex_account_writes_canonicalize_legacy_base_urls() {
        let path =
            std::env::temp_dir().join(format!("token-toxication-{}.sqlite3", Uuid::new_v4()));
        let db = Db::open(&path).await.expect("open test database");
        let account = db
            .create_provider_account(CreateProviderAccountRequest {
                name: "Codex".to_string(),
                provider: "codex-subscription".to_string(),
                base_url: "https://relay.example/backend-api/codex/".to_string(),
                auth_mode: "codex-oauth".to_string(),
                wire_api: "openai-responses".to_string(),
                api_key: "refresh-token".to_string(),
                is_active: true,
                max_running_requests: 0,
            })
            .await
            .expect("create Codex account");
        assert_eq!(account.base_url, "https://relay.example/backend-api");
        db.mark_provider_result(&account.id, "blocked", Some("expired credential"))
            .await
            .expect("block Codex account");

        let account = db
            .update_provider_account(
                &account.id,
                UpdateProviderAccountRequest {
                    name: None,
                    provider: None,
                    base_url: Some(
                        "https://relay.example/tenant/backend-api/codex/responses".to_string(),
                    ),
                    auth_mode: None,
                    wire_api: None,
                    api_key: None,
                    is_active: None,
                    max_running_requests: None,
                    allow_credits: None,
                },
            )
            .await
            .expect("update Codex account");
        assert_eq!(account.base_url, "https://relay.example/tenant/backend-api");
        assert_eq!(account.status, "healthy");
        assert!(account.last_error.is_none());

        drop(db);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn startup_migrates_only_legacy_codex_account_base_urls() {
        let path =
            std::env::temp_dir().join(format!("token-toxication-{}.sqlite3", Uuid::new_v4()));
        let db = Db::open(&path).await.expect("open test database");
        let legacy_codex = db
            .create_provider_account(CreateProviderAccountRequest {
                name: "Legacy Codex".to_string(),
                provider: "codex-subscription".to_string(),
                base_url: "https://relay.example/backend-api".to_string(),
                auth_mode: "codex-oauth".to_string(),
                wire_api: "openai-responses".to_string(),
                api_key: "refresh-token-1".to_string(),
                is_active: true,
                max_running_requests: 0,
            })
            .await
            .expect("create first Codex account");
        let legacy_responses = db
            .create_provider_account(CreateProviderAccountRequest {
                name: "Legacy Responses".to_string(),
                provider: "codex-subscription".to_string(),
                base_url: "https://relay.example/tenant/backend-api".to_string(),
                auth_mode: "codex-oauth".to_string(),
                wire_api: "openai-responses".to_string(),
                api_key: "refresh-token-2".to_string(),
                is_active: true,
                max_running_requests: 0,
            })
            .await
            .expect("create second Codex account");
        let bearer = db
            .create_provider_account(CreateProviderAccountRequest {
                name: "Bearer".to_string(),
                provider: "openai".to_string(),
                base_url: "https://relay.example/backend-api/codex".to_string(),
                auth_mode: "bearer".to_string(),
                wire_api: "openai-responses".to_string(),
                api_key: "api-key".to_string(),
                is_active: true,
                max_running_requests: 0,
            })
            .await
            .expect("create bearer account");
        {
            let conn = db.conn.lock().await;
            conn.execute(
                "UPDATE provider_accounts SET base_url = ?1 WHERE id = ?2",
                rusqlite::params!["https://relay.example/backend-api/codex", legacy_codex.id],
            )
            .expect("seed legacy Codex URL");
            conn.execute(
                "UPDATE provider_accounts SET base_url = ?1 WHERE id = ?2",
                rusqlite::params![
                    "https://relay.example/tenant/backend-api/codex/responses",
                    legacy_responses.id
                ],
            )
            .expect("seed legacy responses URL");
        }
        drop(db);

        let db = Db::open(&path).await.expect("reopen migrated database");
        assert_eq!(
            db.get_provider_account(&legacy_codex.id)
                .await
                .expect("load first Codex account")
                .expect("first Codex account")
                .base_url,
            "https://relay.example/backend-api"
        );
        assert_eq!(
            db.get_provider_account(&legacy_codex.id)
                .await
                .expect("load first Codex account mode")
                .expect("first Codex account mode")
                .auth_mode,
            "codex-manual-refresh"
        );
        assert_eq!(
            db.get_provider_account(&legacy_responses.id)
                .await
                .expect("load second Codex account")
                .expect("second Codex account")
                .base_url,
            "https://relay.example/tenant/backend-api"
        );
        assert_eq!(
            db.get_provider_account(&bearer.id)
                .await
                .expect("load bearer account")
                .expect("bearer account")
                .base_url,
            "https://relay.example/backend-api/codex"
        );

        drop(db);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn gemini_aliases_default_to_generate_content() {
        for provider in ["gemini", "google", "Google AI", "google-ai-studio"] {
            assert_eq!(normalize_wire_api("", provider), "gemini-generate-content");
        }
        assert_eq!(normalize_provider("Google AI"), "gemini");
        assert_eq!(normalize_auth_mode("google-api-key"), "x-goog-api-key");
        assert_eq!(
            normalize_auth_mode("google-antigravity"),
            "antigravity-oauth"
        );
        assert_eq!(
            normalize_wire_api("generateContent", "gemini"),
            "gemini-generate-content"
        );
    }

    #[tokio::test]
    async fn delete_api_key_reports_missing_rows() {
        let path =
            std::env::temp_dir().join(format!("token-toxication-{}.sqlite3", Uuid::new_v4()));
        let db = Db::open(&path).await.expect("open test database");
        let key = db
            .create_api_key(
                CreateApiKeyRequest {
                    name: "Client".to_string(),
                    description: String::new(),
                    permissions: Vec::new(),
                    rate_limit_per_minute: 0,
                    concurrency_limit: 0,
                    daily_cost_limit: 0.0,
                    expires_at: None,
                },
                "tokentoxication-test-secret",
            )
            .await
            .expect("create api key");

        assert!(db.delete_api_key(&key.id).await.expect("delete api key"));
        assert!(
            db.get_api_key(&key.id)
                .await
                .expect("get api key")
                .is_none()
        );
        assert!(
            !db.delete_api_key(&key.id)
                .await
                .expect("delete missing api key")
        );

        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn model_catalog_lists_enabled_routable_models_for_wire_api() {
        let path =
            std::env::temp_dir().join(format!("token-toxication-{}.sqlite3", Uuid::new_v4()));
        let db = Db::open(&path).await.expect("open test database");

        let deepseek = db
            .create_provider_account(CreateProviderAccountRequest {
                name: "DeepSeek".to_string(),
                provider: "deepseek".to_string(),
                base_url: "https://api.deepseek.com".to_string(),
                auth_mode: "bearer".to_string(),
                wire_api: "openai-chat".to_string(),
                api_key: "deepseek-key".to_string(),
                is_active: true,
                max_running_requests: 0,
            })
            .await
            .expect("create deepseek account");
        let duplicate = db
            .create_provider_account(CreateProviderAccountRequest {
                name: "Duplicate".to_string(),
                provider: "openai".to_string(),
                base_url: "https://api.openai.com".to_string(),
                auth_mode: "bearer".to_string(),
                wire_api: "openai-responses".to_string(),
                api_key: "openai-key".to_string(),
                is_active: true,
                max_running_requests: 0,
            })
            .await
            .expect("create duplicate account");
        let inactive = db
            .create_provider_account(CreateProviderAccountRequest {
                name: "Inactive".to_string(),
                provider: "openai".to_string(),
                base_url: "https://api.openai.com".to_string(),
                auth_mode: "bearer".to_string(),
                wire_api: "openai-responses".to_string(),
                api_key: "openai-key".to_string(),
                is_active: false,
                max_running_requests: 0,
            })
            .await
            .expect("create inactive account");
        db.create_model_catalog_entry(CreateModelCatalogEntryRequest {
            id: "deepseek-v4-pro".to_string(),
            display_name: "DeepSeek V4 Pro".to_string(),
            family: "deepseek".to_string(),
            enabled: true,
            declared: Default::default(),
        })
        .await
        .expect("create deepseek model");
        db.create_model_catalog_entry(CreateModelCatalogEntryRequest {
            id: "gpt-5.5".to_string(),
            display_name: String::new(),
            family: "openai".to_string(),
            enabled: true,
            declared: Default::default(),
        })
        .await
        .expect("create inactive model");
        db.create_model_catalog_entry(CreateModelCatalogEntryRequest {
            id: "unrouted-model".to_string(),
            display_name: String::new(),
            family: "deepseek".to_string(),
            enabled: true,
            declared: Default::default(),
        })
        .await
        .expect("create unrouted model");
        db.create_provider_model_route(CreateProviderModelRouteRequest {
            public_model_id: "deepseek-v4-pro".to_string(),
            provider_account_id: deepseek.id.clone(),
            upstream_model_id: "deepseek-v4-pro".to_string(),
            wire_api: "openai-chat".to_string(),
            role: "primary".to_string(),
            enabled: true,
            weight: 100,
            strip_params: Vec::new(),
        })
        .await
        .expect("create primary route");
        db.create_provider_model_route(CreateProviderModelRouteRequest {
            public_model_id: "deepseek-v4-pro".to_string(),
            provider_account_id: deepseek.id.clone(),
            upstream_model_id: "deepseek-v4-pro-backup".to_string(),
            wire_api: "openai-chat".to_string(),
            role: "backup".to_string(),
            enabled: true,
            weight: 100,
            strip_params: Vec::new(),
        })
        .await
        .expect("create duplicate chat route");
        db.create_provider_model_route(CreateProviderModelRouteRequest {
            public_model_id: "deepseek-v4-pro".to_string(),
            provider_account_id: duplicate.id,
            upstream_model_id: "deepseek-v4-pro".to_string(),
            wire_api: "openai-responses".to_string(),
            role: "backup".to_string(),
            enabled: true,
            weight: 100,
            strip_params: Vec::new(),
        })
        .await
        .expect("create duplicate route");
        db.create_provider_model_route(CreateProviderModelRouteRequest {
            public_model_id: "gpt-5.5".to_string(),
            provider_account_id: inactive.id,
            upstream_model_id: "gpt-5.5".to_string(),
            wire_api: "openai-responses".to_string(),
            role: "primary".to_string(),
            enabled: true,
            weight: 100,
            strip_params: Vec::new(),
        })
        .await
        .expect("create inactive route");

        let mut blocked_route_id = None;
        let mut cooling_route_id = None;
        for (id, model_enabled, route_enabled) in [
            ("disabled-model", false, true),
            ("disabled-route", true, false),
            ("blocked-route", true, true),
            ("cooling-route", true, true),
        ] {
            db.create_model_catalog_entry(CreateModelCatalogEntryRequest {
                id: id.to_string(),
                display_name: String::new(),
                family: "deepseek".to_string(),
                enabled: model_enabled,
                declared: Default::default(),
            })
            .await
            .expect("create ineligible model");
            let route = db
                .create_provider_model_route(CreateProviderModelRouteRequest {
                    public_model_id: id.to_string(),
                    provider_account_id: deepseek.id.clone(),
                    upstream_model_id: id.to_string(),
                    wire_api: "openai-chat".to_string(),
                    role: "primary".to_string(),
                    enabled: route_enabled,
                    weight: 100,
                    strip_params: Vec::new(),
                })
                .await
                .expect("create ineligible route");
            match id {
                "blocked-route" => blocked_route_id = Some(route.id),
                "cooling-route" => cooling_route_id = Some(route.id),
                _ => {}
            }
        }
        db.mark_route_failure(
            blocked_route_id.as_deref().expect("blocked route id"),
            "blocked",
            Some(401),
            "invalid credential",
            None,
        )
        .await
        .expect("block route");
        db.mark_route_failure(
            cooling_route_id.as_deref().expect("cooling route id"),
            "cooling",
            Some(429),
            "rate limited",
            Some(Utc::now() + chrono::Duration::minutes(1)),
        )
        .await
        .expect("cool route");

        let models = db
            .list_routable_model_catalog(&["openai-chat", "openai-responses"])
            .await
            .expect("list model catalog");

        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "deepseek-v4-pro");
        assert_eq!(models[0].display_name, "DeepSeek V4 Pro");
        assert_eq!(models[0].provider, "deepseek");
        assert_eq!(models[0].wire_api, "openai-chat");

        let models_by_wire = db
            .list_routable_model_catalog_by_wire()
            .await
            .expect("list model catalog by wire");
        assert_eq!(
            models_by_wire
                .iter()
                .map(|model| (model.id.as_str(), model.wire_api.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("deepseek-v4-pro", "openai-chat"),
                ("deepseek-v4-pro", "openai-responses"),
            ]
        );

        let _ = std::fs::remove_file(path);
    }
}
