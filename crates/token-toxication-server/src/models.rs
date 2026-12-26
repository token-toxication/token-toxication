use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ApiKeyView {
    pub id: String,
    pub name: String,
    pub description: String,
    pub key_preview: String,
    pub is_active: bool,
    pub permissions: Vec<String>,
    pub rate_limit_per_minute: u32,
    pub concurrency_limit: u32,
    pub daily_cost_limit: f64,
    pub expires_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub last_used_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone)]
pub struct ApiKeyRecord {
    pub view: ApiKeyView,
    pub key_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CreateApiKeyRequest {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub permissions: Vec<String>,
    #[serde(default)]
    pub rate_limit_per_minute: u32,
    #[serde(default)]
    pub concurrency_limit: u32,
    #[serde(default)]
    pub daily_cost_limit: f64,
    pub expires_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CreateApiKeyResponse {
    pub key: ApiKeyView,
    pub secret: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UpdateApiKeyRequest {
    pub name: Option<String>,
    pub description: Option<String>,
    pub is_active: Option<bool>,
    pub permissions: Option<Vec<String>>,
    pub rate_limit_per_minute: Option<u32>,
    pub concurrency_limit: Option<u32>,
    pub daily_cost_limit: Option<f64>,
    pub expires_at: Option<Option<DateTime<Utc>>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProviderAccount {
    pub id: String,
    pub name: String,
    pub provider: String,
    pub base_url: String,
    pub auth_mode: String,
    pub wire_api: String,
    pub is_active: bool,
    /// Permit Codex subscription continuation with available usage credits.
    /// This is a local routing policy, not an upstream billing cap.
    #[serde(default)]
    pub allow_credits: bool,
    /// Maximum concurrently running upstream requests; zero means unlimited.
    pub max_running_requests: u32,
    /// Requests currently holding a slot on this account (runtime only).
    #[serde(default)]
    pub running_requests: u32,
    /// Requests waiting for a slot on this account (runtime only).
    #[serde(default)]
    pub queued_requests: u32,
    pub status: String,
    pub last_error: Option<String>,
    pub created_at: DateTime<Utc>,
    pub last_used_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone)]
pub struct ProviderAccountRecord {
    pub account: ProviderAccount,
    pub api_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CreateProviderAccountRequest {
    pub name: String,
    #[serde(default = "default_provider")]
    pub provider: String,
    pub base_url: String,
    #[serde(default = "default_auth_mode")]
    pub auth_mode: String,
    #[serde(default)]
    pub wire_api: String,
    pub api_key: String,
    #[serde(default = "default_active")]
    pub is_active: bool,
    /// Maximum concurrently running upstream requests; zero means unlimited.
    #[serde(default)]
    pub max_running_requests: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UpdateProviderAccountRequest {
    pub name: Option<String>,
    pub provider: Option<String>,
    pub base_url: Option<String>,
    pub auth_mode: Option<String>,
    pub wire_api: Option<String>,
    pub api_key: Option<String>,
    pub is_active: Option<bool>,
    pub max_running_requests: Option<u32>,
    pub allow_credits: Option<bool>,
}

impl UpdateProviderAccountRequest {
    pub fn is_credits_policy_update(&self) -> bool {
        self.allow_credits.is_some()
            && self.name.is_none()
            && self.provider.is_none()
            && self.base_url.is_none()
            && self.auth_mode.is_none()
            && self.wire_api.is_none()
            && self.api_key.is_none()
            && self.is_active.is_none()
            && self.max_running_requests.is_none()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RequestLog {
    pub id: String,
    #[serde(default)]
    pub logical_request_id: String,
    pub api_key_id: String,
    pub provider_account_id: Option<String>,
    pub method: String,
    pub path: String,
    pub model: Option<String>,
    pub upstream_model: Option<String>,
    pub upstream_url: Option<String>,
    pub request_summary: Option<RequestSummary>,
    pub status_code: u16,
    /// Time from acquiring a running-request slot to completion.
    pub latency_ms: u64,
    #[serde(default)]
    pub ttft_ms: Option<u64>,
    /// Time spent queued for a running-request slot before relaying.
    #[serde(default)]
    pub queue_wait_ms: u64,
    #[serde(default)]
    pub overload_retry_count: u8,
    #[serde(default)]
    pub overload_retry_started: bool,
    #[serde(default)]
    pub overload_retry_exhausted: bool,
    #[serde(default)]
    pub overload_retry_skip_reason: Option<String>,
    #[serde(default)]
    pub client_retry_advice_injected: bool,
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
    /// Average output tokens per second after the first upstream output token.
    /// The time to first token is excluded from this measurement.
    #[serde(default)]
    pub otps: Option<f64>,
    pub cost_usd: f64,
    pub created_at: DateTime<Utc>,
    pub error: Option<String>,
    #[serde(default)]
    pub attempt_index: u8,
    #[serde(default)]
    pub output_started: bool,
    #[serde(default)]
    pub retry_after_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UsageSummary {
    pub requests_today: u64,
    pub tokens_today: u64,
    pub input_tokens_today: u64,
    pub cached_input_tokens_today: u64,
    pub total_requests: u64,
    pub total_tokens: u64,
    pub estimated_cost_today: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RequestTrendBucket {
    pub started_at: DateTime<Utc>,
    pub request_count: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RequestTrend {
    pub window_started_at: DateTime<Utc>,
    pub window_ended_at: DateTime<Utc>,
    pub bucket_duration_seconds: u64,
    pub buckets: Vec<RequestTrendBucket>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct Dashboard {
    pub active_api_keys: u64,
    pub total_api_keys: u64,
    pub healthy_accounts: u64,
    pub total_accounts: u64,
    pub usage: UsageSummary,
    pub accounts: Vec<ProviderAccount>,
    pub recent_requests: Vec<RequestLog>,
    pub request_trend: RequestTrend,
    #[serde(default)]
    pub selection_failures: Vec<SelectionFailureMetric>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoginRequest {
    pub username: String,
    pub password: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoginResponse {
    pub token: String,
    pub username: String,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AdminUser {
    pub username: String,
}

/// Non-secret server settings the admin console reads after sign-in.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ServerInfoResponse {
    /// Prefix every relay API key starts with (`TT_API_KEY_PREFIX`); may be empty.
    pub api_key_prefix: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ApiKeyListResponse {
    pub data: Vec<ApiKeyView>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ApiKeyResponse {
    pub data: ApiKeyView,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProviderAccountListResponse {
    pub data: Vec<ProviderAccount>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProviderAccountResponse {
    pub data: ProviderAccount,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CodexDeviceOAuthStartRequest {
    #[serde(default)]
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CodexDeviceOAuthStartResponse {
    pub flow_id: String,
    pub verification_url: String,
    pub user_code: String,
    pub expires_at: DateTime<Utc>,
    pub poll_interval_seconds: u64,
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CodexDeviceOAuthStatusResponse {
    pub flow_id: String,
    pub status: String,
    pub expires_at: DateTime<Utc>,
    pub next_poll_at: Option<DateTime<Utc>>,
    pub account: Option<ProviderAccount>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AntigravityOAuthStartRequest {
    pub account_id: Option<String>,
    #[serde(default)]
    pub name: String,
    pub redirect_uri: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AntigravityOAuthStartResponse {
    pub authorization_url: String,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct GeminiAccountTier {
    pub id: String,
    pub name: String,
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct GeminiAccountModel {
    pub id: String,
    pub display_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct GeminiAccountModelsResponse {
    pub account_id: String,
    pub project: Option<String>,
    pub endpoint: String,
    pub models: Vec<GeminiAccountModel>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct GeminiAccountQuota {
    pub model_id: String,
    pub remaining_fraction: Option<f64>,
    pub reset_time: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct GeminiAccountQuotaBucket {
    pub bucket_id: String,
    pub display_name: String,
    pub description: Option<String>,
    pub window: Option<String>,
    pub remaining_fraction: Option<f64>,
    pub remaining_amount: Option<f64>,
    pub disabled: Option<bool>,
    pub reset_time: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct GeminiAccountQuotaGroup {
    pub display_name: String,
    pub description: Option<String>,
    pub buckets: Vec<GeminiAccountQuotaBucket>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct GeminiAccountQuotaSummary {
    pub description: Option<String>,
    pub buckets: Vec<GeminiAccountQuotaBucket>,
    pub groups: Vec<GeminiAccountQuotaGroup>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct GeminiAccountQuotaResponse {
    pub account_id: String,
    pub auth_mode: String,
    pub project: Option<String>,
    pub endpoint: String,
    pub quota_source: String,
    pub current_tier: Option<GeminiAccountTier>,
    pub paid_tier: Option<GeminiAccountTier>,
    pub quotas: Vec<GeminiAccountQuota>,
    pub quota_summary: Option<GeminiAccountQuotaSummary>,
    pub quota_summary_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CodexAccountQuotaWindow {
    pub used_percent: Option<f64>,
    pub limit_window_seconds: Option<i64>,
    pub reset_after_seconds: Option<i64>,
    pub reset_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CodexAccountQuotaLimit {
    pub limit_id: String,
    pub display_name: String,
    pub allowed: Option<bool>,
    pub limit_reached: Option<bool>,
    pub primary_window: Option<CodexAccountQuotaWindow>,
    pub secondary_window: Option<CodexAccountQuotaWindow>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CodexAccountCredits {
    pub has_credits: Option<bool>,
    pub unlimited: Option<bool>,
    pub balance: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CodexAccountSpendControlLimit {
    pub source: Option<String>,
    pub limit: Option<String>,
    pub used: Option<String>,
    pub remaining: Option<String>,
    pub used_percent: Option<f64>,
    pub remaining_percent: Option<f64>,
    pub reset_after_seconds: Option<i64>,
    pub reset_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CodexAccountSpendControl {
    pub reached: Option<bool>,
    pub individual_limit: Option<CodexAccountSpendControlLimit>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CodexAccountResetCredits {
    pub available_count: i64,
    pub credits: Option<Vec<CodexAccountResetCredit>>,
}
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CodexAccountResetCredit {
    pub id: String,
    pub reset_type: String,
    pub status: String,
    pub granted_at: i64,
    pub expires_at: Option<i64>,
    pub title: Option<String>,
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CodexAccountQuotaResponse {
    #[serde(default)]
    pub capacity: Vec<crate::quota_capacity::CapacityReport>,
    pub account_id: String,
    pub auth_mode: String,
    pub endpoint: String,
    pub plan_type: Option<String>,
    pub limits: Vec<CodexAccountQuotaLimit>,
    pub credits: Option<CodexAccountCredits>,
    /// Whether this observation permits credits continuation, independently of
    /// the account's opt-in and actual upstream failures.
    #[serde(default)]
    pub credits_usable: bool,
    pub spend_control: Option<CodexAccountSpendControl>,
    pub rate_limit_reached_type: Option<String>,
    pub reset_credits_available_count: Option<i64>,
    pub reset_credits: Option<CodexAccountResetCredits>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProviderPreset {
    pub id: String,
    pub label: String,
    pub name: String,
    pub provider: String,
    pub base_url: String,
    pub auth_mode: String,
    pub wire_api: String,
    pub credential_label: String,
    pub credential_placeholder: String,
    pub credential_help: String,
    pub aliases: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProviderPresetListResponse {
    pub data: Vec<ProviderPreset>,
}

/// Capability metadata declared by a catalog source or entered by an operator.
///
/// These values describe the model; routing does not consume them. Upstream
/// values are observations, declared values are operator input, and neither is
/// a substitute for the other.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct ModelCapabilities {
    pub context_window: Option<i64>,
    pub max_context_window: Option<i64>,
    pub reasoning_levels: Vec<String>,
    pub default_reasoning_level: Option<String>,
    pub input_modalities: Vec<String>,
    pub service_tiers: Vec<String>,
}

impl ModelCapabilities {
    /// Keep operator input bounded and free of empty or duplicate values.
    pub fn normalized(self) -> Self {
        Self {
            context_window: self.context_window.filter(|value| *value > 0),
            max_context_window: self.max_context_window.filter(|value| *value > 0),
            reasoning_levels: normalize_metadata_list(self.reasoning_levels),
            default_reasoning_level: normalize_metadata_string(self.default_reasoning_level),
            input_modalities: normalize_metadata_list(self.input_modalities),
            service_tiers: normalize_metadata_list(self.service_tiers),
        }
    }
}

const MAX_METADATA_STRING_LEN: usize = 64;
const MAX_METADATA_ITEMS: usize = 32;

fn normalize_metadata_string(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty() && value.len() <= MAX_METADATA_STRING_LEN)
}

fn normalize_metadata_list(values: Vec<String>) -> Vec<String> {
    let mut normalized = Vec::new();
    for value in values {
        let Some(value) = normalize_metadata_string(Some(value)) else {
            continue;
        };
        if normalized.iter().any(|item| item == &value) {
            continue;
        }
        normalized.push(value);
        if normalized.len() >= MAX_METADATA_ITEMS {
            break;
        }
    }
    normalized
}

/// One subscription account's observation of a managed model.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ModelUpstreamObservation {
    pub provider_account_id: String,
    pub provider_account_name: String,
    pub upstream_model_id: String,
    pub supported_in_api: bool,
    pub visibility: Option<String>,
    pub minimal_client_version: Option<String>,
    pub observed_at: DateTime<Utc>,
    pub capabilities: ModelCapabilities,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ModelCatalogEntry {
    pub id: String,
    pub display_name: String,
    pub family: String,
    pub enabled: bool,
    /// Whether the relay owns this entry through a provider catalog sync.
    pub managed: bool,
    pub created_at: DateTime<Utc>,
    /// Operator-entered metadata for manual models, or optional overrides.
    pub declared: ModelCapabilities,
    /// Read-only capability observations from managed subscription accounts.
    pub upstream: Vec<ModelUpstreamObservation>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedCatalogModel {
    pub id: String,
    pub display_name: String,
    pub family: String,
    pub upstream_model_id: String,
    pub wire_api: String,
    pub supported_in_api: bool,
    pub capabilities: ModelCapabilities,
    pub visibility: Option<String>,
    pub minimal_client_version: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CreateModelCatalogEntryRequest {
    pub id: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub family: String,
    #[serde(default = "default_active")]
    pub enabled: bool,
    #[serde(default)]
    pub declared: ModelCapabilities,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UpdateModelCatalogEntryRequest {
    pub display_name: Option<String>,
    pub family: Option<String>,
    pub enabled: Option<bool>,
    /// Replaces the operator-entered metadata when present; omitted leaves it unchanged.
    pub declared: Option<ModelCapabilities>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ModelCatalogListResponse {
    pub data: Vec<ModelCatalogEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RoutableModelCatalogEntry {
    pub id: String,
    pub wire_api: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RoutableModelCatalogListResponse {
    pub data: Vec<RoutableModelCatalogEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ModelCatalogEntryResponse {
    pub data: ModelCatalogEntry,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProviderModelRoute {
    pub id: String,
    pub public_model_id: String,
    pub provider_account_id: String,
    pub upstream_model_id: String,
    pub wire_api: String,
    pub role: String,
    pub enabled: bool,
    pub managed: bool,
    pub weight: u32,
    pub status: String,
    pub last_error: Option<String>,
    pub last_status_code: Option<u16>,
    pub cooldown_until: Option<DateTime<Utc>>,
    pub last_used_at: Option<DateTime<Utc>>,
    pub strip_params: Vec<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CreateProviderModelRouteRequest {
    pub public_model_id: String,
    pub provider_account_id: String,
    pub upstream_model_id: String,
    pub wire_api: String,
    #[serde(default = "default_route_role")]
    pub role: String,
    #[serde(default = "default_active")]
    pub enabled: bool,
    #[serde(default = "default_route_weight")]
    pub weight: u32,
    #[serde(default)]
    pub strip_params: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UpdateProviderModelRouteRequest {
    pub public_model_id: Option<String>,
    pub provider_account_id: Option<String>,
    pub upstream_model_id: Option<String>,
    pub wire_api: Option<String>,
    pub role: Option<String>,
    pub enabled: Option<bool>,
    pub weight: Option<u32>,
    pub strip_params: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProviderModelRouteListResponse {
    pub data: Vec<ProviderModelRoute>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProviderModelRouteResponse {
    pub data: ProviderModelRoute,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RequestLogListResponse {
    pub data: Vec<RequestLog>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RequestSummary {
    /// Unknown on historical logs; false is never silently treated as zero use.
    #[serde(default)]
    pub usage_complete: Option<bool>,
    #[serde(default)]
    pub attempt_started_at: Option<DateTime<Utc>>,
    /// Forwarded request tier, not a claim about the tier actually delivered.
    #[serde(default)]
    pub service_tier: Option<String>,
    /// Last service tier reported by this upstream attempt. Missing is not default;
    /// even a reported tier is not proof of the upstream's effective scheduling.
    #[serde(default)]
    pub upstream_service_tier: Option<crate::service_tier::ReportedServiceTier>,
    pub top_level_keys: Vec<String>,
    pub body_bytes: u64,
    pub stream: bool,
    pub stripped_params: Vec<String>,
    #[serde(default)]
    pub responses: Option<ResponsesRequestMetadata>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ResponsesRequestMetadata {
    /// The client's requested store mode, before Codex compatibility normalization.
    pub client_store_mode: String,
    /// The store mode present on the bounded request forwarded upstream.
    pub forwarded_store_mode: String,
    pub input_item_count: u32,
    pub reasoning_item_count: u32,
    pub reasoning_id_count: u32,
    pub reasoning_encrypted_content_count: u32,
    pub item_reference_count: u32,
    pub previous_response_id_present: bool,
    pub turn_state_header_present: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct OpenAiModel {
    pub id: String,
    pub object: String,
    pub created: i64,
    pub owned_by: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct OpenAiModelListResponse {
    pub object: String,
    pub data: Vec<OpenAiModel>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct GeminiModel {
    pub name: String,
    pub display_name: String,
    pub supported_generation_methods: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct GeminiModelListResponse {
    pub models: Vec<GeminiModel>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AnthropicModel {
    pub r#type: String,
    pub id: String,
    pub display_name: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AnthropicModelListResponse {
    pub data: Vec<AnthropicModel>,
    pub has_more: bool,
    pub first_id: Option<String>,
    pub last_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ErrorDetail {
    pub r#type: u16,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ErrorResponse {
    pub error: ErrorDetail,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct HealthResponse {
    pub status: String,
    pub service: String,
    pub version: String,
    pub uptime_seconds: i64,
    pub timestamp: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct MetricsResponse {
    pub active_api_keys: u64,
    pub total_api_keys: u64,
    pub healthy_accounts: u64,
    pub total_accounts: u64,
    pub usage: UsageSummary,
    pub session_affinity: Vec<SessionAffinityMetric>,
    pub route_selections: Vec<RouteSelectionMetric>,
    pub request_outcomes: Vec<RequestOutcomeMetric>,
    pub selection_failures: Vec<SelectionFailureMetric>,
    pub timestamp: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionAffinityMetric {
    pub client: String,
    pub wire_api: String,
    pub status: String,
    pub count: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RouteSelectionMetric {
    pub wire_api: String,
    pub role: String,
    pub affinity: String,
    pub count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RequestOutcomeMetric {
    pub transport: String,
    pub status_code: u16,
    pub outcome: String,
    pub retry_count: u8,
    pub count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SelectionFailureMetric {
    pub wire_api: String,
    pub model: String,
    pub status_code: u16,
    pub reason: String,
    pub count: u64,
}

pub fn default_provider() -> String {
    "anthropic".to_string()
}

pub fn default_auth_mode() -> String {
    "x-api-key".to_string()
}

pub fn default_active() -> bool {
    true
}

pub fn default_route_role() -> String {
    "primary".to_string()
}

pub fn default_route_weight() -> u32 {
    100
}

pub fn default_profile_visibility() -> String {
    "list".to_string()
}

pub fn default_profile_priority() -> i32 {
    100
}

pub fn default_input_modalities() -> Vec<String> {
    vec!["text".to_string()]
}

#[cfg(test)]
mod capability_tests {
    use super::*;

    #[test]
    fn declared_capabilities_are_bounded_and_deduplicated() {
        let capabilities = ModelCapabilities {
            context_window: Some(0),
            max_context_window: Some(872_000),
            reasoning_levels: vec![
                " low ".to_string(),
                "low".to_string(),
                String::new(),
                "x".repeat(MAX_METADATA_STRING_LEN + 1),
            ],
            default_reasoning_level: Some("   ".to_string()),
            input_modalities: vec!["text".to_string(), "text".to_string()],
            service_tiers: vec!["priority".to_string()],
        }
        .normalized();

        assert_eq!(capabilities.context_window, None);
        assert_eq!(capabilities.max_context_window, Some(872_000));
        assert_eq!(capabilities.reasoning_levels, vec!["low"]);
        assert_eq!(capabilities.default_reasoning_level, None);
        assert_eq!(capabilities.input_modalities, vec!["text"]);
        assert_eq!(capabilities.service_tiers, vec!["priority"]);
    }
}

/// One on-demand, server-side check. Reference sites are independent of provider configuration.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ConnectivityResponse {
    pub references: Vec<ConnectivityCheck>,
    pub providers: Vec<ConnectivityCheck>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ConnectivityCheck {
    /// Origin only, never a configured path, user information, or query string.
    pub origin: String,
    pub outcome: ConnectivityOutcome,
    pub elapsed_ms: u64,
    pub status: Option<u16>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ConnectivityOutcome {
    Responded,
    Dns,
    Tls,
    Timeout,
    ConnectionFailed,
}
