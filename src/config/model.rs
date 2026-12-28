//! Model configuration data structures
//!
//! Supports multiple Providers, multiple models, alias mapping

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

/// Canonical Provider type — re-exported from `api::ProviderKind` for config-layer consumers.
pub use crate::api::ProviderKind;
pub use ProviderKind as KnownProvider;

/// Provenance of one model entry inside its provider segment.
///
/// `Auto` — written by the provider `/v1/models` sync flow. Legacy entries
/// without a `source` key deserialize to `Auto` (serde default), so pre-existing
/// configs keep their old "may be reconciled away" semantics.
/// `Manual` — the user added the id through the「添加模型」entry point; an
/// explicit refresh never removes it (it may live outside the official catalog).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ModelSource {
    #[default]
    Auto,
    Manual,
}

impl ModelSource {
    /// Stable wire/TOML representation (`"auto"` / `"manual"`).
    pub fn as_str(&self) -> &'static str {
        match self {
            ModelSource::Auto => "auto",
            ModelSource::Manual => "manual",
        }
    }
}

/// Model entry
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelEntry {
    pub id: String,
    /** None 使用服务商默认协议；显式值按模型覆盖。 */
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<super::provider::TransportKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub responses: Option<super::provider::ResponseOptions>,
    #[serde(default)]
    pub alias: Vec<String>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    #[serde(default)]
    pub context_window: Option<usize>,
    #[serde(default = "default_true")]
    pub supports_streaming: bool,
    #[serde(default)]
    pub supports_vision: bool,
    #[serde(default)]
    pub supports_audio: bool,
    #[serde(default)]
    pub supports_image_generation: bool,
    /// 模型是否接受**视频输入**（输入模态；与 `supports_vision` 的图片输入独立）。
    /// `None` = 未知（既未采集到、也未手填）——投影时回落 builtin `ModelDef`，
    /// 再回落 `false`。用 `Option` 而非 `bool`：`false` 是「明确不支持」，与
    /// 「不知道」必须区分，否则同步链路会把未知当成否定写死。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_video: Option<bool>,
    /// 是否支持工具调用（function calling）。`None` = 未知 → 回落 builtin，
    /// 仍无则按 `true` 处理（保持既有「无条件下发 tools」的行为，见 llm.rs 投影）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_tool_calling: Option<bool>,
    /// 推理是否**强制开启、不可关闭**（上游语义 `reasoningMode: required`）。
    /// `None` = 未知 → 回落 builtin，再回落 `false`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_required: Option<bool>,
    /// Reasoning-effort levels this model accepts (e.g. ["low","high","max"]),
    /// discovered from the provider's /models metadata at configure time.
    /// Empty = no configurable effort (frontend hides the selector).
    #[serde(default)]
    pub reasoning_efforts: Vec<String>,
    /// Provider-declared default effort (e.g. Kimi k3 = "high"). None = no
    /// declared default; UI shows the provider-default state.
    #[serde(default)]
    pub default_effort: Option<String>,
    /// Explicit per-million cost (USD) — providers.toml 手写值，信任链最高层。
    /// None = 未手写（list_models 回退 OpenRouter 聚合库定价）。
    #[serde(default)]
    pub cost_per_million_in: Option<f64>,
    /// Explicit per-million completion cost (USD). None = 未手写。
    #[serde(default)]
    pub cost_per_million_out: Option<f64>,
    /// Entry provenance — see [`ModelSource`]. `#[serde(default)]` keeps configs
    /// written before this field existed deserializing as `auto`.
    #[serde(default)]
    pub source: ModelSource,
    /// 窗口来源戳：`"user"` = 用户手动校准（`set_model_context_window`），
    /// `"auto"`/None = 权威同步或校准补值。`"user"` 屏蔽 sync 覆写——手填
    /// 窗口是用户意图，不该被官方 /models 聚合值顶掉（对齐
    /// `supports_vision_source` 既有契约，见 toml_ops apply_capabilities）。
    #[serde(default)]
    pub context_window_source: Option<String>,
    /// provider 上报的模型**自然最大输出**（上游事实，不是用户意图）：由
    /// `/models` 元数据采集链路写入（Anthropic `max_tokens`、Google
    /// `outputTokenLimit`、OpenRouter `top_provider.max_completion_tokens`）。
    /// `None` = 未采集到（或该 provider 不暴露）。
    ///
    /// 与用户手写的 `max_tokens` 分属两层：`max_tokens` 是**用户配置意图**
    /// （可小于自然上限），本字段是**上游事实**。`get_max_output_tokens`
    /// 先读 `max_tokens`、未配置才回落到本字段——见该方法的文档契约。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    /// `max_output_tokens` 的来源戳：`"api"` = 探测链路采集，
    /// `"user"` = 用户手写（此后同步/校准链路不得覆写）。
    /// 与 `context_window_source` 同一契约（见 toml_ops apply_capabilities）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens_source: Option<String>,
}

fn default_true() -> bool {
    true
}

/// Resolved output budget for one model, preserving whether the value is a
/// user-configured request intent (`max_tokens`) or an auto-discovered model
/// capability (`max_output_tokens`).
///
/// Transports must treat these differently: the former may be sent as the
/// per-request output budget (still clamped to the context window), while the
/// latter is only a capability ceiling and must not consume most of the window
/// on every request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputBudget {
    pub cap: u32,
    /// `true` = `ModelEntry.max_tokens` (explicit user intent);
    /// `false` = `ModelEntry.max_output_tokens` (auto-discovered capability).
    pub user_explicit: bool,
}

/** 原子修改模型路由；保留模型能力、OAuth 配置以及其他服务商的同名模型。 */
pub fn set_model_transport(
    path: &std::path::Path,
    provider: &str,
    model: &str,
    transport: Option<super::provider::TransportKind>,
) -> std::result::Result<(), String> {
    let _guard = super::lock_provider_config();
    let mut doc: toml::Value = std::fs::read_to_string(path)
        .map_err(|_| "Could not read provider configuration")?
        .parse()
        .map_err(|_| "Invalid provider configuration")?;
    super::normalize_provider_document(&mut doc);
    let entry = doc
        .get_mut("providers")
        .and_then(toml::Value::as_array_mut)
        .and_then(|ps| {
            ps.iter_mut()
                .find(|p| p.get("name").and_then(toml::Value::as_str) == Some(provider))
        })
        .and_then(|p| p.get_mut("models"))
        .and_then(toml::Value::as_array_mut)
        .and_then(|ms| {
            ms.iter_mut()
                .find(|m| m.get("id").and_then(toml::Value::as_str) == Some(model))
        })
        .and_then(toml::Value::as_table_mut)
        .ok_or("Provider/model not found")?;
    if let Some(transport) = transport {
        entry.insert(
            "transport".into(),
            toml::Value::try_from(transport).map_err(|_| "Invalid transport")?,
        );
    } else {
        entry.remove("transport");
    }
    super::write_provider_config(
        path,
        &toml::to_string_pretty(&doc).map_err(|_| "Could not encode providers")?,
    )
    .map_err(|_| "Could not save model transport".into())
}

/// Single Provider configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderConfig {
    pub name: String,
    pub provider_type: ProviderKind,
    pub api_key: String,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub auth_header: String,
    #[serde(default)]
    pub auth_prefix: String,
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
    #[serde(default)]
    pub models: Vec<ModelEntry>,
    /// Reasoning depth for models that expose effort control (e.g. DeepSeek v4:
    /// `"low" | "high" | "max"`). None = provider default (transport sends no
    /// `reasoning_effort` parameter). Optional — absent in existing configs.
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    /// 段级自定义请求头（TOML 落盘为嵌套表 `[providers.<段>.extra_headers]`），
    /// 中转站/网关要求的附加标头（如 `X-Gateway`）逐字注入每个请求。
    /// BTreeMap 保证落盘键序稳定；旧配置无此键 → serde default 空 map。
    #[serde(default)]
    pub extra_headers: BTreeMap<String, String>,
    /// 可选 OAuth2 授权配置（Authorization Code + PKCE + 本地回调）。
    /// TOML 落盘为嵌套表 `[providers.<段>.oauth]`；令牌字段与 api_key 同一套
    /// DPAPI 加密口径（from_toml 透明解密）。None = 该段走静态 api_key 鉴权。
    #[serde(default)]
    pub oauth: Option<ProviderOAuth>,
}

fn default_timeout() -> u64 {
    300
}

/** 通用 OAuth 授权参数与凭据引用。额外授权参数支持一次性 nonce；OIDC 验签由
 * oauth_flow 执行。凭据既可保存为配置内密文，也可引用独立账号文件；读取和刷新
 * 经 credentials::TokenSource 处理，协议路由不依赖认证来源。
 */
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ProviderOAuth {
    /** 独立凭据文件中的账号引用；普通 OAuth 可继续在配置中保存加密令牌。 */
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_ref: Option<String>,
    #[serde(default)]
    pub credential_file: String,
    #[serde(default)]
    pub extra_authorize_params: BTreeMap<String, String>,
    #[serde(default)]
    pub extra_token_params: BTreeMap<String, String>,
    #[serde(default)]
    pub verify_id_token: bool,
    #[serde(default)]
    pub jwks_url: String,
    #[serde(default)]
    pub issuer: String,
    #[serde(default)]
    pub dynamic_client_registration: bool,
    #[serde(default)]
    pub required_scopes: Vec<String>,
    pub authorize_url: String,
    pub token_url: String,
    pub client_id: String,
    /// 空格分隔的 scope 列表；空 = 授权请求不带 scope 参数。
    #[serde(default)]
    pub scopes: String,
    /// PKCE 开关（RFC 7636）；缺省 true（TOML 省略该键 = 开启）。
    #[serde(default = "default_true")]
    pub use_pkce: bool,
    /// 本地回调端口；None = 自动选择空闲端口。
    #[serde(default)]
    pub redirect_port: Option<u16>,
    /// access token（落盘 `enc:` DPAPI，内存为明文）。
    #[serde(default)]
    pub access_token: String,
    /// refresh token（落盘 `enc:` DPAPI，内存为明文）。
    #[serde(default)]
    pub refresh_token: String,
    /// access token 过期时刻（unix 秒）；None = 未知（视为需刷新）。
    #[serde(default)]
    pub expires_at: Option<i64>,
}

impl ProviderOAuth {
    pub fn has_credentials(&self) -> bool {
        self.account_ref.as_ref().is_some_and(|id| !id.is_empty()) || !self.access_token.is_empty()
    }
    /// 每个授权配置项是否齐备（发起授权登录的前置条件）。
    /// 令牌字段不参与判定——它们是登录产物，不是配置。
    pub fn config_complete(&self) -> bool {
        !self.authorize_url.trim().is_empty()
            && !self.token_url.trim().is_empty()
            && !self.client_id.trim().is_empty()
    }

    /// 是否已登录（持有 access token）。
    pub fn is_logged_in(&self) -> bool {
        !self.access_token.is_empty()
    }
}

/// 敏感字段三态解密（api_key 与 OAuth 令牌共用，禁止复制粘贴出第二份）。
///
/// `enc:` 前缀 → DPAPI 解密（失败则清空 + 告警，视为未配置）；非密文（旧明文
/// 配置 / 空串）原样保留。`label` 仅用于告警定位字段，不携带任何敏感值。
pub(crate) fn decrypt_credential_three_state(field: &mut String, provider: &str, label: &str) {
    let encrypted = field.starts_with("enc:");
    match crate::cookies::decrypt_secret(field) {
        Some(dec) => *field = dec,
        None if encrypted => {
            tracing::warn!(
                "[config] provider '{}' 的 {} 无法解密，视为未配置（请重新配置）",
                provider,
                label
            );
            field.clear();
        }
        None => {}
    }
}

fn default_jev_base_url() -> String {
    "https://api.typesafe.ai".to_string()
}

fn default_jev_model() -> String {
    "jev-latest".to_string()
}

fn default_jev_timeout_ms() -> u64 {
    10_000
}

fn default_jev_max_retries() -> u32 {
    2
}

fn default_jev_fallback() -> bool {
    true
}

/// TypeSafe System One configuration.
///
/// Jev is a bounded decision layer, not an LLM provider, so it deliberately
/// lives outside `providers` and `agent_models`. Backend serialization keeps
/// the key so whole-registry rewrites do not silently erase it; UI callers only
/// receive the key-free [`JevConfigStatus`] projection.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JevConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub api_key: String,
    #[serde(default = "default_jev_base_url")]
    pub base_url: String,
    #[serde(default = "default_jev_model")]
    pub model: String,
    #[serde(default = "default_jev_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default = "default_jev_max_retries")]
    pub max_retries: u32,
    #[serde(default = "default_jev_fallback")]
    pub fallback_to_primary_model: bool,
}

impl Default for JevConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            api_key: String::new(),
            base_url: default_jev_base_url(),
            model: default_jev_model(),
            timeout_ms: default_jev_timeout_ms(),
            max_retries: default_jev_max_retries(),
            fallback_to_primary_model: default_jev_fallback(),
        }
    }
}

/// Safe projection for UI/application state. It intentionally cannot expose
/// the API key, even if a caller serializes the whole value.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct JevConfigStatus {
    pub enabled: bool,
    pub has_key: bool,
    pub base_url: String,
    pub model: String,
    pub timeout_ms: u64,
    pub max_retries: u32,
    pub fallback_to_primary_model: bool,
}

impl JevConfig {
    pub fn status(&self) -> JevConfigStatus {
        JevConfigStatus {
            enabled: self.enabled,
            has_key: !self.api_key.trim().is_empty(),
            base_url: self.base_url.clone(),
            model: self.model.clone(),
            timeout_ms: self.timeout_ms,
            max_retries: self.max_retries,
            fallback_to_primary_model: self.fallback_to_primary_model,
        }
    }
}

fn default_laya_base_url() -> String {
    "http://127.0.0.1:8000".to_string()
}

fn default_laya_timeout_ms() -> u64 {
    10_000
}

fn default_laya_max_retries() -> u32 {
    2
}

fn default_laya_fallback() -> bool {
    true
}

/// Self-hosted Laya decision layer — an alternative to the hosted Jev endpoint.
///
/// Laya (github.com/NandhaKishorM/laya) is a non-autoregressive decision engine
/// whose `laya-serve` command speaks the same `POST /v1/systemone` wire protocol
/// as TypeSafe's Jev. It is a *different* model with its own payload extensions,
/// so it carries its own config block and its own client rather than reusing
/// Jev's. Exactly one decision backend is active at a time; see
/// [`DecisionBackend`].
///
/// Unlike Jev, a self-hosted Laya commonly needs no API key: `laya-serve`
/// requires a bearer token only when `LAYA_API_KEY` is set on the server.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LayaConfig {
    /// Master switch. Laya runs no model unless the user starts `laya-serve`, so
    /// this defaults to off and nothing is contacted until it is turned on.
    #[serde(default)]
    pub enabled: bool,
    /// Optional bearer token, sent only when non-empty.
    #[serde(default)]
    pub api_key: String,
    #[serde(default = "default_laya_base_url")]
    pub base_url: String,
    /// Checkpoint to request: `english` / `multilingual` / `typed-decisions`.
    /// Empty lets Laya's router auto-select by script and language.
    #[serde(default)]
    pub model: String,
    #[serde(default = "default_laya_timeout_ms")]
    pub timeout_ms: u64,
    /// Retries for transient failures, matching the Jev policy.
    #[serde(default = "default_laya_max_retries")]
    pub max_retries: u32,
    /// Fall back to the primary model when the Laya call fails.
    #[serde(default = "default_laya_fallback")]
    pub fallback_to_primary_model: bool,
}

impl Default for LayaConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            api_key: String::new(),
            base_url: default_laya_base_url(),
            model: String::new(),
            timeout_ms: default_laya_timeout_ms(),
            max_retries: default_laya_max_retries(),
            fallback_to_primary_model: default_laya_fallback(),
        }
    }
}

/// Safe projection for UI/application state. It intentionally cannot expose
/// the API key, even if a caller serializes the whole value.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LayaConfigStatus {
    pub enabled: bool,
    pub has_key: bool,
    pub base_url: String,
    pub model: String,
    pub timeout_ms: u64,
    pub max_retries: u32,
    pub fallback_to_primary_model: bool,
}

impl LayaConfig {
    pub fn status(&self) -> LayaConfigStatus {
        LayaConfigStatus {
            enabled: self.enabled,
            has_key: !self.api_key.trim().is_empty(),
            base_url: self.base_url.clone(),
            model: self.model.clone(),
            timeout_ms: self.timeout_ms,
            max_retries: self.max_retries,
            fallback_to_primary_model: self.fallback_to_primary_model,
        }
    }

    /// Whether this backend is usable as configured. A self-hosted Laya needs a
    /// base URL but no key, so this deliberately does not require one.
    pub fn is_ready(&self) -> bool {
        self.enabled && !self.base_url.trim().is_empty()
    }
}

/// Which decision backend the enhanced-mode desktop loop should use.
///
/// Jev and Laya are separate models that happen to share a wire protocol; only
/// one drives a given run. Jev wins a tie because existing installations have it
/// configured, and silently switching a working setup would be a surprise.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionBackend {
    Jev,
    Laya,
}

impl ModelRegistry {
    /// The decision backend to use, or `None` when neither is configured.
    ///
    /// Jev requires an API key (it is a hosted service); Laya requires a base
    /// URL but no key. Returning `None` leaves the caller on the primary model.
    pub fn decision_backend(&self) -> Option<DecisionBackend> {
        if !self.jev.api_key.trim().is_empty() {
            return Some(DecisionBackend::Jev);
        }
        if self.laya.is_ready() {
            return Some(DecisionBackend::Laya);
        }
        None
    }
}

/// 按能力独立配置模型（不配则使用 model）
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Capabilities {
    /// 图像理解模型
    #[serde(default)]
    pub vision: String,
    /// 图像理解模型所属服务商（旧配置为空时按模型 ID 兼容解析）
    #[serde(default)]
    pub vision_provider: String,
    /// 语音转文字模型（空 = 使用本地 SenseVoice ONNX）
    #[serde(default)]
    pub stt: String,
    /// 语音转文字模型所属服务商（旧配置为空时按模型 ID 兼容解析）
    #[serde(default)]
    pub stt_provider: String,
    /// 文字转语音模型
    #[serde(default)]
    pub tts: String,
    /// 文字转语音模型所属服务商（旧配置为空时按模型 ID 兼容解析）
    #[serde(default)]
    pub tts_provider: String,
    /// 语音克隆模型（走云端克隆 API，空 = 不支持）
    #[serde(default)]
    pub voice: String,
    /// 语音克隆模型所属服务商（旧配置为空时按模型 ID 兼容解析）
    #[serde(default)]
    pub voice_provider: String,
    /// 图片生成模型（空 = 不支持）
    #[serde(default)]
    pub image_generation: String,
    /// 图片生成模型所属服务商（旧配置为空时按模型 ID 兼容解析）
    #[serde(default)]
    pub image_generation_provider: String,
    /// 视频生成模型（空 = 未绑定，生成工具直接报错，不静默发现）
    #[serde(default)]
    pub video_generation: String,
    /// 视频生成模型所属服务商（旧配置为空时按模型 ID 兼容解析）
    #[serde(default)]
    pub video_generation_provider: String,
    /// 网页搜索源（空 = 未启用，走内置免费五源聚合）。
    ///
    /// 与其它能力字段的关键差别：这里绑定的**不是模型**，而是服务商段名
    /// （`provider_type = "deepseek"` 的段）—— DeepSeek Search 是服务商级
    /// HTTP API（`POST /v1/tools/search`），不经过任何模型。
    /// 字段取名 `provider` 语义会与 `{kind}_provider` 的「模型归属」混淆，
    /// 故作 `web_search_source`：值即段名。
    ///
    /// 语义（用户勾选后优先使用）：
    /// - 非空 → `web_search` 首先调用该段对应的官方搜索 API；
    /// - 仅在该 API 报错（429/402 欠费/401/网络）时才降级到免费五源聚合；
    /// - 空 → 完全等价于旧行为，schema 里也不出现该选项。
    #[serde(default)]
    pub web_search_source: String,
    /// ChatAgent 默认最大推理轮数（不配则 15）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_agent_max_iterations: Option<u32>,
}

/// Model registry — manages all Providers and models
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ModelRegistry {
    /// 主模型（前端切换入口，所有文本任务默认值）
    #[serde(default, alias = "default_model")]
    pub model: String,
    /// All Provider configurations
    #[serde(default)]
    pub providers: Vec<ProviderConfig>,
    /// 按能力独立配置模型
    #[serde(default)]
    pub capabilities: Capabilities,
    /// Optional Jev structured decision layer (independent of LLM providers).
    #[serde(default)]
    pub jev: JevConfig,
    /// Optional self-hosted Laya decision layer (alternative to `jev`).
    #[serde(default)]
    pub laya: LayaConfig,
    /// Model alias mapping: alias -> (provider_name, model_id)
    #[serde(skip)]
    alias_map: HashMap<String, (String, String)>,
    /// 主模型 provider 绑定（`[agent_models].leader_provider`，与 `model` 成对）。
    ///
    /// **实例身份的唯一权威**：同 id 模型跨 custom-xxx 段是常态，provider 段名
    /// 才是「用户选了哪个接入实例」的答案。缺失时不猜——由
    /// [`Self::resolve_main_binding`] 按「候选唯一推断 / 多候选报错」处置。
    /// serde 不参与：from_toml 手工解析（与 `model` 的 leader 覆盖同源），
    /// 序列化路径不经此结构体。
    #[serde(skip)]
    pub leader_provider: Option<String>,
    /// 配置文件来源路径（from_toml 记录；其它构造路径为 None）。
    /// transport 构造链（factory）据此定位段配置，完成 OAuth 令牌的
    /// 过期刷新与注入（见 `config::oauth::ensure_fresh_oauth_token`）。
    #[serde(skip)]
    pub source_path: Option<std::path::PathBuf>,
}

impl ModelRegistry {
    /// Load from TOML config file
    pub fn from_toml(path: &str) -> crate::Result<Self> {
        let content = std::fs::read_to_string(path)
            .map_err(|e| crate::NuphusError::Config(format!("read config failed: {e}")))?;
        let mut doc: toml::Value = content
            .parse()
            .map_err(|e| crate::NuphusError::Config(format!("parse config failed: {e}")))?;
        // 归一化：provider_type 是协议维度（custom/local/官方 id），实例身份只由 name 承载。
        // 早期写入路径曾把实例名（custom-xxx）写进 provider_type，而 ProviderKind 无该变体，
        // 会让整份 providers.toml 反序列化失败（配置全丢）。此处就地折回 custom，保证
        // 老配置仍可加载；实例名仍完整保留在 name 上，路由不受影响。
        if let Some(providers) = doc.get_mut("providers").and_then(|p| p.as_array_mut()) {
            for provider in providers.iter_mut() {
                let needs_fold = provider
                    .get("provider_type")
                    .and_then(|t| t.as_str())
                    .map(|t| t.starts_with("custom-"))
                    .unwrap_or(false);
                if needs_fold {
                    if let Some(map) = provider.as_table_mut() {
                        map.insert(
                            "provider_type".to_string(),
                            toml::Value::String("custom".to_string()),
                        );
                    }
                }
            }
        }
        super::normalize_provider_document(&mut doc);
        let mut registry: Self = serde::Deserialize::deserialize(doc.clone())
            .map_err(|e| crate::NuphusError::Config(format!("parse config failed: {e}")))?;
        registry.source_path = Some(std::path::PathBuf::from(path));
        // 敏感字段透明解密（api_key + OAuth 令牌共用一套三态口径）：
        // 落盘为 `enc:v1:`（DPAPI）时还原明文；旧明文配置原样兼容。
        // 旧版 `enc:`（无版本号）密文一并迁移解密；密文但解密失败视为未配置（触发重新导入）。
        // 环境变量来源（from_env）不经此路径，无需解密。
        for p in &mut registry.providers {
            decrypt_credential_three_state(&mut p.api_key, &p.name, "api_key");
            if let Some(oauth) = p.oauth.as_mut() {
                decrypt_credential_three_state(
                    &mut oauth.access_token,
                    &p.name,
                    "oauth.access_token",
                );
                decrypt_credential_three_state(
                    &mut oauth.refresh_token,
                    &p.name,
                    "oauth.refresh_token",
                );
            }
        }
        decrypt_credential_three_state(&mut registry.jev.api_key, "Jev", "api_key");
        // 模型真值 = [agent_models].leader（主模型，mode 绑定单一数据源）。
        // providers.toml 顶层 model 字段已退役：不构成覆盖层。leader 可用时以 leader
        // 为准（覆盖 serde 读入的顶层旧值）；leader 空（旧文件未迁移绑定）→ 保留顶层
        // 历史值作一次性兼容兜底，不写回、不参与任何优先级比较。
        if let Some(leader) = doc
            .get("agent_models")
            .and_then(|a| a.get("leader"))
            .and_then(|v| v.as_str())
        {
            let avail = !leader.is_empty()
                && registry
                    .providers
                    .iter()
                    .any(|p| p.models.iter().any(|m| m.id == leader));
            if avail {
                registry.model = leader.to_string();
            }
        }
        // provider 绑定与 model 成对读入（同一 [agent_models] 段）。实例身份
        // 权威：同 id 跨段时禁止无据段名猜测，model 与 provider 必须成对。
        registry.leader_provider = doc
            .get("agent_models")
            .and_then(|a| a.get("leader_provider"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());
        registry.build_alias_map();
        Ok(registry)
    }

    /// Auto-build from environment variables (compatible with existing behavior)
    pub fn from_env() -> crate::Result<Self> {
        let mut providers = Vec::new();

        // Try DeepSeek
        if let Ok(api_key) = std::env::var("DEEPSEEK_API_KEY") {
            providers.push(ProviderConfig {
                name: "deepseek".to_string(),
                provider_type: KnownProvider::DeepSeek,
                api_key,
                base_url: std::env::var("DEEPSEEK_BASE_URL")
                    .unwrap_or_else(|_| "https://api.deepseek.com".to_string()),
                auth_header: "authorization".to_string(),
                auth_prefix: "Bearer ".to_string(),
                timeout_secs: 300,
                models: vec![ModelEntry {
                    transport: None,
                    responses: None,
                    id: std::env::var("DEEPSEEK_MODEL")
                        .unwrap_or_else(|_| "deepseek-flash".to_string()),
                    alias: vec!["deepseek".to_string()],
                    max_tokens: None,
                    context_window: None,
                    supports_streaming: true,
                    supports_vision: false,
                    supports_audio: false,
                    supports_image_generation: false,
                    reasoning_efforts: Vec::new(),
                    default_effort: None,
                    cost_per_million_in: None,
                    cost_per_million_out: None,
                    source: ModelSource::Auto,
                    context_window_source: None,
                    max_output_tokens: None,
                    max_output_tokens_source: None,
                    supports_video: None,
                    supports_tool_calling: None,
                    reasoning_required: None,
                }],
                reasoning_effort: None,
                extra_headers: BTreeMap::new(),
                oauth: None,
            });
        }

        // Try Kimi
        if let Ok(api_key) = std::env::var("KIMI_API_KEY") {
            providers.push(ProviderConfig {
                name: "kimi".to_string(),
                provider_type: KnownProvider::Kimi,
                api_key,
                base_url: std::env::var("KIMI_BASE_URL")
                    .unwrap_or_else(|_| "https://api.kimi.com/coding/v1".to_string()),
                auth_header: "x-api-key".to_string(),
                auth_prefix: "".to_string(),
                timeout_secs: 300,
                models: vec![ModelEntry {
                    transport: None,
                    responses: None,
                    id: std::env::var("KIMI_MODEL")
                        .unwrap_or_else(|_| "kimi-for-coding".to_string()),
                    alias: vec!["kimi".to_string()],
                    max_tokens: None,
                    context_window: None,
                    supports_streaming: true,
                    supports_vision: false,
                    supports_audio: false,
                    supports_image_generation: false,
                    reasoning_efforts: Vec::new(),
                    default_effort: None,
                    cost_per_million_in: None,
                    cost_per_million_out: None,
                    source: ModelSource::Auto,
                    context_window_source: None,
                    max_output_tokens: None,
                    max_output_tokens_source: None,
                    supports_video: None,
                    supports_tool_calling: None,
                    reasoning_required: None,
                }],
                reasoning_effort: None,
                extra_headers: BTreeMap::new(),
                oauth: None,
            });
        }

        // Try MiniMax (fallback)
        if let Ok(api_key) = std::env::var("MINIMAX_API_KEY") {
            providers.push(ProviderConfig {
                name: "minimax".to_string(),
                provider_type: KnownProvider::MiniMax,
                api_key,
                base_url: std::env::var("MINIMAX_BASE_URL")
                    .unwrap_or_else(|_| "https://api.minimaxi.com/v1".to_string()),
                auth_header: "authorization".to_string(),
                auth_prefix: "Bearer ".to_string(),
                timeout_secs: 300,
                models: vec![ModelEntry {
                    transport: None,
                    responses: None,
                    id: std::env::var("MINIMAX_MODEL")
                        .unwrap_or_else(|_| "MiniMax-M2.7".to_string()),
                    alias: vec!["minimax".to_string()],
                    max_tokens: None,
                    context_window: None,
                    supports_streaming: true,
                    supports_vision: false,
                    supports_audio: false,
                    supports_image_generation: false,
                    reasoning_efforts: Vec::new(),
                    default_effort: None,
                    cost_per_million_in: None,
                    cost_per_million_out: None,
                    source: ModelSource::Auto,
                    context_window_source: None,
                    max_output_tokens: None,
                    max_output_tokens_source: None,
                    supports_video: None,
                    supports_tool_calling: None,
                    reasoning_required: None,
                }],
                reasoning_effort: None,
                extra_headers: BTreeMap::new(),
                oauth: None,
            });
        }

        // Try Qwen (通义千问)
        if let Ok(api_key) = std::env::var("QWEN_API_KEY") {
            providers.push(ProviderConfig {
                name: "qwen".to_string(),
                provider_type: KnownProvider::Qwen,
                api_key,
                base_url: std::env::var("QWEN_BASE_URL").unwrap_or_else(|_| {
                    "https://dashscope.aliyuncs.com/compatible-mode/v1".to_string()
                }),
                auth_header: "authorization".to_string(),
                auth_prefix: "Bearer ".to_string(),
                timeout_secs: 300,
                models: vec![ModelEntry {
                    transport: None,
                    responses: None,
                    id: std::env::var("QWEN_MODEL").unwrap_or_else(|_| "qwen-plus".to_string()),
                    alias: vec!["qwen".to_string()],
                    max_tokens: None,
                    context_window: None,
                    supports_streaming: true,
                    supports_vision: false,
                    supports_audio: false,
                    supports_image_generation: false,
                    reasoning_efforts: Vec::new(),
                    default_effort: None,
                    cost_per_million_in: None,
                    cost_per_million_out: None,
                    source: ModelSource::Auto,
                    context_window_source: None,
                    max_output_tokens: None,
                    max_output_tokens_source: None,
                    supports_video: None,
                    supports_tool_calling: None,
                    reasoning_required: None,
                }],
                reasoning_effort: None,
                extra_headers: BTreeMap::new(),
                oauth: None,
            });
        }

        // Try Zhipu (智谱)
        if let Ok(api_key) = std::env::var("ZHIPU_API_KEY") {
            providers.push(ProviderConfig {
                name: "zhipu".to_string(),
                provider_type: KnownProvider::Zhipu,
                api_key,
                base_url: std::env::var("ZHIPU_BASE_URL")
                    .unwrap_or_else(|_| "https://open.bigmodel.cn/api/paas/v4".to_string()),
                auth_header: "authorization".to_string(),
                auth_prefix: "Bearer ".to_string(),
                timeout_secs: 300,
                models: vec![ModelEntry {
                    transport: None,
                    responses: None,
                    id: std::env::var("ZHIPU_MODEL").unwrap_or_else(|_| "glm-4-flash".to_string()),
                    alias: vec!["zhipu".to_string()],
                    max_tokens: None,
                    context_window: None,
                    supports_streaming: true,
                    supports_vision: false,
                    supports_audio: false,
                    supports_image_generation: false,
                    reasoning_efforts: Vec::new(),
                    default_effort: None,
                    cost_per_million_in: None,
                    cost_per_million_out: None,
                    source: ModelSource::Auto,
                    context_window_source: None,
                    max_output_tokens: None,
                    max_output_tokens_source: None,
                    supports_video: None,
                    supports_tool_calling: None,
                    reasoning_required: None,
                }],
                reasoning_effort: None,
                extra_headers: BTreeMap::new(),
                oauth: None,
            });
        }

        // Try ByteDance (豆包)
        if let Ok(api_key) = std::env::var("BYTEDANCE_API_KEY") {
            providers.push(ProviderConfig {
                name: "bytedance".to_string(),
                provider_type: KnownProvider::ByteDance,
                api_key,
                base_url: std::env::var("BYTEDANCE_BASE_URL")
                    .unwrap_or_else(|_| "https://ark.cn-beijing.volces.com/api/v3".to_string()),
                auth_header: "authorization".to_string(),
                auth_prefix: "Bearer ".to_string(),
                timeout_secs: 300,
                models: vec![ModelEntry {
                    transport: None,
                    responses: None,
                    id: std::env::var("BYTEDANCE_MODEL")
                        .unwrap_or_else(|_| "doubao-1-5-pro-32k".to_string()),
                    alias: vec!["bytedance".to_string()],
                    max_tokens: None,
                    context_window: None,
                    supports_streaming: true,
                    supports_vision: false,
                    supports_audio: false,
                    supports_image_generation: false,
                    reasoning_efforts: Vec::new(),
                    default_effort: None,
                    cost_per_million_in: None,
                    cost_per_million_out: None,
                    source: ModelSource::Auto,
                    context_window_source: None,
                    max_output_tokens: None,
                    max_output_tokens_source: None,
                    supports_video: None,
                    supports_tool_calling: None,
                    reasoning_required: None,
                }],
                reasoning_effort: None,
                extra_headers: BTreeMap::new(),
                oauth: None,
            });
        }

        if providers.is_empty() {
            return Err(crate::NuphusError::Config(
                "no API key found in environment".to_string(),
            ));
        }

        let default_model = providers[0].models[0].id.clone();
        let mut registry = Self {
            model: default_model,
            providers,
            capabilities: Capabilities::default(),
            jev: JevConfig::default(),
            laya: LayaConfig::default(),
            alias_map: Default::default(),
            leader_provider: None,
            // env 来源没有配置文件：OAuth 令牌注入路径据此跳过（无盘可刷新）
            source_path: None,
        };
        registry.build_alias_map();
        Ok(registry)
    }

    /// Find model configuration (legacy first-match semantics).
    ///
    /// Returns the first segment-order hit (status quo). When the same model id
    /// exists in more than one provider the ambiguity is logged as a warning
    /// instead of silently preferring the first — config/UI layers must use
    /// [`Self::find_model_candidates`] to disambiguate (see §4.6 of the
    /// model-routing refactor design). Callers keep their existing behaviour.
    pub fn find_model(&self, model_id: &str) -> Option<(&ProviderConfig, &ModelEntry)> {
        // Check alias first (alias map is de-duplicated: last insert wins).
        if let Some((provider_name, real_id)) = self.alias_map.get(model_id) {
            let provider = self.providers.iter().find(|p| &p.name == provider_name)?;
            let model = provider.models.iter().find(|m| &m.id == real_id)?;
            return Some((provider, model));
        }
        // Then check direct match across all providers — collect every hit so
        // ambiguity can be surfaced, but keep returning the segment-order first
        // (compatible with existing behaviour).
        let mut first: Option<(&ProviderConfig, &ModelEntry)> = None;
        let mut matched: Vec<(&ProviderConfig, &ModelEntry)> = Vec::new();
        for provider in &self.providers {
            if let Some(model) = provider.models.iter().find(|m| m.id == model_id) {
                if first.is_none() {
                    first = Some((provider, model));
                }
                matched.push((provider, model));
            }
        }
        if matched.len() > 1 {
            tracing::warn!(
                "[config] model '{}' 存在跨 provider 重名（{} 个候选：{}），按段序返回首个（{}）；\
                 配置写入/UI 选择请用 find_model_candidates 消歧",
                model_id,
                matched.len(),
                matched
                    .iter()
                    .map(|(p, _)| p.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
                first.map(|(p, _)| p.name.as_str()).unwrap_or(""),
            );
        }
        first
    }

    /// Find a model by its complete provider name and model id.
    pub fn find_model_for_provider(
        &self,
        provider_name: &str,
        model_id: &str,
    ) -> Option<(&ProviderConfig, &ModelEntry)> {
        let provider = self.providers.iter().find(|p| p.name == provider_name)?;
        let model = provider.models.iter().find(|m| m.id == model_id)?;
        Some((provider, model))
    }

    /// Find every provider+model pair matching `model_id` (alias-aware).
    ///
    /// - Alias hit: expands to the canonical model id, then returns every
    ///   provider that publishes that id (the alias owner plus any same-id
    ///   duplicates across segments).
    /// - Otherwise returns all providers whose model list contains the id.
    ///
    /// Returns an empty vec when nothing matches. UI model pickers / config
    /// probes use this to present provider-tagged candidates instead of an
    /// implicit first hit (zhipu vs opencode-go same-name case).
    pub fn find_model_candidates(&self, model_id: &str) -> Vec<(&ProviderConfig, &ModelEntry)> {
        // Alias expansion: alias_map stores (provider_name, canonical model id).
        let lookup_id: &str = match self.alias_map.get(model_id) {
            Some((_provider_name, real_id)) => real_id.as_str(),
            None => model_id,
        };
        self.providers
            .iter()
            .filter_map(|provider| {
                provider
                    .models
                    .iter()
                    .find(|m| m.id == lookup_id)
                    .map(|model| (provider, model))
            })
            .collect()
    }

    /// Resolve a model's context window from the registry (provider-aware).
    ///
    /// **Provider-exact only.** A missing binding (`None`/`""`) or a segment
    /// that declares no value → `None` (caller decides). The former
    /// candidate-scan rule was removed: a same-name model under a sibling
    /// custom-xxx segment supplying its window is a silent mis-route, not a
    /// fallback — custom-xxx multi-instance same ids are the norm, not noise.
    ///
    /// Callers that know the routing binding must pass it (see §4.6,
    /// `provider` of `LlamaConfig`/`AgentConfig`).
    pub fn resolve_context_window(
        &self,
        provider_name: Option<&str>,
        model_id: &str,
    ) -> Option<usize> {
        let provider_name = provider_name.filter(|p| !p.is_empty())?;
        let (_, model) = self.find_model_for_provider(provider_name, model_id)?;
        model.context_window
    }

    /// 主模型绑定解析（provider + model 成对）——**运行时唯一权威入口**。
    ///
    /// 权威源 = `[agent_models]` 的 (leader, leader_provider) 成对表
    /// （`from_toml` 已读入 `model` / `leader_provider`）。语义与桌面
    /// `effective_model_binding` 逐条对齐（lib/desktop 两端不得分叉）：
    /// - 成对绑定有效（该段确实发布此 model）→ 直接采用
    /// - 绑定缺失/陈旧（段不发布该 model 了）+ 候选唯一 → 唯一段
    ///   （安全推断：候选唯一时别无选择，非猜测）
    /// - 多候选且无有效绑定 → **Err**。同 id 跨 custom-xxx 段是多实例常态，
    ///   取段序首段等于把用户选错实例，必须显式失败
    pub fn resolve_main_binding(&self) -> crate::Result<(String, String)> {
        if self.model.is_empty() {
            return Err(crate::NuphusError::Config("no model configured".into()));
        }
        if let Some(provider) = self.leader_provider.as_deref().filter(|p| !p.is_empty()) {
            // 绑定有效性校验：段存在但已不发布此 model（用户删过条目）视为陈旧，
            // 不静默沿用——按「无绑定」处置。
            if self
                .find_model_for_provider(provider, &self.model)
                .is_some()
            {
                return Ok((provider.to_string(), self.model.clone()));
            }
        }
        let candidates = self.find_model_candidates(&self.model);
        match candidates.len() {
            1 => Ok((candidates[0].0.name.clone(), self.model.clone())),
            0 => Err(crate::NuphusError::llm(format!(
                "model '{}' not found",
                self.model
            ))),
            n => Err(crate::NuphusError::llm(format!(
                "model '{}' has multiple providers ({} candidates); provider binding is required",
                self.model, n
            ))),
        }
    }

    /// Resolve the model entry backing a capability by model id
    /// (provider-aware — the single disambiguation entry point for capability
    /// probes).
    ///
    /// `find_model` is the legacy first-segment-order interface and must not be
    /// used for capability decisions: a same-named model published by several
    /// providers silently resolves to whichever segment happens to come first
    /// (root cause of cross-provider cross-routing). Capability probes go
    /// through here instead.
    ///
    /// Rules:
    /// 1. `provider` given and that provider publishes `model_id` → that exact
    ///    entry. Callers holding a routing binding (agent `provider` field,
    ///    `run.provider`, `capabilities.*_provider`) must pass it.
    /// 2. **The former candidate scan is gone** (二元组化 P2-a, twin of
    ///    `resolve_context_window`): no binding or a valueless segment hit →
    ///    `None`. A sibling same-id entry under another custom-xxx segment
    ///    must never supply the capability.
    ///
    /// `None` means "could not resolve": unknown model id, or the bound
    /// provider does not publish it. Callers must keep the two apart from
    /// "model exists but is unverified" by giving unknown models a known
    /// fallback before calling (see `config::resolve_capability`).
    pub fn resolve_capability<F>(
        &self,
        provider: Option<&str>,
        model_id: &str,
        predicate: F,
    ) -> Option<&ModelEntry>
    where
        F: Fn(&ModelEntry) -> bool,
    {
        let provider = provider.filter(|p| !p.is_empty())?;
        let (_, model) = self.find_model_for_provider(provider, model_id)?;
        predicate(model).then_some(model)
    }

    /// List all available models
    pub fn list_models(&self) -> Vec<(String, String)> {
        let mut result = Vec::new();
        for provider in &self.providers {
            for model in &provider.models {
                result.push((provider.name.clone(), model.id.clone()));
            }
        }
        result
    }

    fn build_alias_map(&mut self) {
        self.alias_map.clear();
        for provider in &self.providers {
            for model in &provider.models {
                for alias in &model.alias {
                    self.alias_map
                        .insert(alias.clone(), (provider.name.clone(), model.id.clone()));
                }
            }
        }
    }

    /// Create a single-provider registry from in-memory config
    /// (used by send_message_cmd when startup-loaded LLM config is available).
    pub fn from_single(
        model: String,
        provider_name: String,
        api_key: String,
        base_url: String,
        reasoning_effort: Option<String>,
    ) -> Self {
        let provider_type = ProviderKind::from_id(&provider_name).unwrap_or(ProviderKind::Custom);
        let mut registry = Self {
            model: model.clone(),
            providers: vec![ProviderConfig {
                name: provider_name,
                provider_type,
                api_key,
                base_url,
                auth_header: "authorization".to_string(),
                auth_prefix: "Bearer ".to_string(),
                timeout_secs: 300,
                models: vec![ModelEntry {
                    transport: None,
                    responses: None,
                    id: model,
                    alias: vec![],
                    max_tokens: None,
                    context_window: None,
                    supports_streaming: true,
                    supports_vision: false,
                    supports_audio: false,
                    supports_image_generation: false,
                    reasoning_efforts: Vec::new(),
                    default_effort: None,
                    cost_per_million_in: None,
                    cost_per_million_out: None,
                    source: ModelSource::Auto,
                    context_window_source: None,
                    max_output_tokens: None,
                    max_output_tokens_source: None,
                    supports_video: None,
                    supports_tool_calling: None,
                    reasoning_required: None,
                }],
                reasoning_effort,
                extra_headers: BTreeMap::new(),
                oauth: None,
            }],
            capabilities: Capabilities::default(),
            jev: JevConfig::default(),
            laya: LayaConfig::default(),
            alias_map: HashMap::new(),
            leader_provider: None,
            // from_single 无文件来源（内存构造）：OAuth 刷新链路自然跳过。
            source_path: None,
        };
        registry.build_alias_map();
        registry
    }

    /// Resolve the effective max output token budget for a model.
    ///
    /// 解析链（先意图、后事实，**永不猜**）：
    /// 1. 用户手写 `max_tokens` —— 用户在 providers.toml 显式配置的输出预算
    ///    （可小于模型自然上限，语义是"我要多少"）。
    /// 2. `max_output_tokens` —— provider `/models` 上报的**模型自然最大输出**
    ///    （机器采集的上游事实：Anthropic `ModelInfo.max_tokens`、Google
    ///    `outputTokenLimit`、OpenRouter `top_provider.max_completion_tokens`）。
    /// 3. 都没有 → `None`：调用方必须**省略**该字段，让服务端官方默认生效
    ///    （正确的"不做限制"语义）。
    ///
    /// ⚠️ 两层都拿不到时 Do NOT fall back to builtin metadata: builtin
    /// `ModelDef.max_output_tokens` values (8192 for most providers) are
    /// conservative assumptions that truncated long thinking streams for
    /// reasoning models (see transport). 采集值是上游事实，不是猜值——两者
    /// 不可混为一谈。
    ///
    /// Provider-aware (`resolve_capability` semantics): with a known binding the
    /// provider-exact entry wins; no binding (or a valueless segment hit) →
    /// `None` — 二元组化 P2-a 起 sibling 候选扫描已删，`max_tokens` 与
    /// context window 同等只认段限定。See [`Self::resolve_capability`].
    pub fn get_max_output_tokens(&self, provider: Option<&str>, model_id: &str) -> Option<u32> {
        self.get_output_budget(provider, model_id).map(|b| b.cap)
    }

    /// Resolve the output budget together with its origin (`max_tokens` user
    /// intent vs auto-discovered `max_output_tokens` capability). See
    /// [`OutputBudget`] and [`Self::get_max_output_tokens`].
    pub fn get_output_budget(
        &self,
        provider: Option<&str>,
        model_id: &str,
    ) -> Option<OutputBudget> {
        self.resolve_capability(provider, model_id, |m| {
            m.max_tokens.is_some() || m.max_output_tokens.is_some()
        })
        .and_then(|m| {
            m.max_tokens
                .map(|cap| OutputBudget {
                    cap,
                    user_explicit: true,
                })
                .or_else(|| {
                    m.max_output_tokens.map(|cap| OutputBudget {
                        cap,
                        user_explicit: false,
                    })
                })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_registry_gets_safe_jev_defaults() {
        let registry: ModelRegistry = toml::from_str(
            r#"
[[providers]]
name = "custom"
provider_type = "custom"
api_key = ""

[[providers.models]]
id = "m"
"#,
        )
        .unwrap();

        assert!(!registry.jev.enabled);
        assert!(registry.jev.api_key.is_empty());
        assert_eq!(registry.jev.base_url, "https://api.typesafe.ai");
        assert_eq!(registry.jev.model, "jev-latest");
        assert_eq!(registry.jev.timeout_ms, 10_000);
        assert_eq!(registry.jev.max_retries, 2);
        assert!(registry.jev.fallback_to_primary_model);
    }

    /// 内存构造路径（from_single）必须补齐 `laya` 字段，且取值与 `jev`
    /// 同源——都取 `*_default()`。此处锁定「无配置文件 → 两后端均为默认值」
    /// 的行为，防止将来新增内存构造点时再漏字段而改变决策后端选择。
    #[test]
    fn from_single_memory_construction_includes_laya_default() {
        let registry = ModelRegistry::from_single(
            "m1".to_string(),
            "custom".to_string(),
            "k".to_string(),
            "http://127.0.0.1:1".to_string(),
            None,
        );

        // 无配置文件来源：两个可选决策后端都落在默认值上。
        assert_eq!(
            registry.laya.base_url,
            LayaConfig::default().base_url,
            "from_single 必须补齐 laya，取值须与 LayaConfig::default() 一致"
        );
        assert_eq!(registry.laya.model, LayaConfig::default().model);
        assert_eq!(registry.laya.timeout_ms, LayaConfig::default().timeout_ms);
        assert_eq!(registry.laya.max_retries, LayaConfig::default().max_retries);
        assert_eq!(registry.laya.api_key, LayaConfig::default().api_key);
        assert_eq!(
            registry.laya.fallback_to_primary_model,
            LayaConfig::default().fallback_to_primary_model
        );
        assert!(registry.source_path.is_none(), "内存构造无盘来源");

        // 与 jev 对称：两条内存构造路径的后端默认值语义保持一致。
        assert!(!registry.jev.enabled);
        assert!(!registry.laya.enabled);
    }

    #[test]
    fn jev_status_never_serializes_the_key() {
        let config = JevConfig {
            api_key: "jev-test-placeholder".into(),
            ..JevConfig::default()
        };
        let value = serde_json::to_value(config.status()).unwrap();
        assert_eq!(value["has_key"], true);
        assert!(value.get("confidence_floor").is_none());
        assert!(value.get("api_key").is_none());
        assert!(!value.to_string().contains("jev-test-placeholder"));
    }

    #[test]
    fn legacy_confidence_floor_is_ignored() {
        let registry: ModelRegistry = toml::from_str(
            r#"
[jev]
confidence_floor = 0.85
"#,
        )
        .unwrap();

        let value = serde_json::to_value(registry.jev.status()).unwrap();
        assert!(value.get("confidence_floor").is_none());
    }

    /// 兼容：早期写入路径可能把实例名写进 provider_type（应为协议类型 custom）。
    /// 该值无对应 ProviderKind 变体，若不归一化整份 providers.toml 会反序列化失败。
    #[test]
    fn from_toml_folds_custom_instance_provider_type_back_to_custom() {
        let path = std::env::temp_dir().join(format!(
            "nuphus_registry_custom_inst_{}.toml",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::write(
            &path,
            r#"
[[providers]]
name = "custom-team-a"
provider_type = "custom-team-a"
api_key = ""
base_url = "https://gw.example/v1"

[[providers.models]]
id = "gpt-4o"
"#,
        )
        .unwrap();

        let registry = ModelRegistry::from_toml(path.to_str().unwrap()).unwrap();
        let custom = registry
            .providers
            .iter()
            .find(|p| p.name == "custom-team-a")
            .expect("instance segment must survive loading");
        assert_eq!(
            custom.provider_type,
            KnownProvider::Custom,
            "provider_type 必须折回协议类型 custom"
        );
        assert_eq!(custom.name, "custom-team-a", "实例名由 name 承载，不得丢失");
        assert!(
            registry
                .find_model_for_provider("custom-team-a", "gpt-4o")
                .is_some(),
            "折回后仍可按实例名精确解析模型"
        );

        std::fs::remove_file(&path).ok();
    }

    /// 主模型绑定解析（成对权威，不猜）——同 id 跨 custom-xxx 段常态的四态验证。
    #[test]
    fn resolve_main_binding_pair_authority_never_guesses() {
        fn write_registry(tag: &str, body: &str) -> std::path::PathBuf {
            let path = std::env::temp_dir().join(format!(
                "nuphus_binding_main_{}_{}.toml",
                tag,
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            ));
            std::fs::write(&path, body).unwrap();
            path
        }

        // ① 成对绑定有效 → 精确段，即便 step-5-preview 同时在两段发布
        let path = write_registry(
            "pair",
            r#"
[[providers]]
name = "custom-stepfun"
provider_type = "custom"
api_key = ""
base_url = "https://api.stepfun.com/v1"

[[providers.models]]
id = "step-5-preview"
context_window = 1024000

[[providers]]
name = "custom-anna"
provider_type = "anthropic"
api_key = ""
base_url = "https://ai.anna.tf"

[[providers.models]]
id = "step-5-preview"
context_window = 2048000

[agent_models]
leader = "step-5-preview"
leader_provider = "custom-anna"
"#,
        );
        let registry = ModelRegistry::from_toml(path.to_str().unwrap()).unwrap();
        assert_eq!(
            registry.resolve_main_binding().unwrap(),
            ("custom-anna".to_string(), "step-5-preview".to_string()),
            "成对绑定有效时必须取绑定段，别段同 id 不干扰"
        );
        assert_eq!(
            registry.leader_provider.as_deref(),
            Some("custom-anna"),
            "leader_provider 必须与 leader 成对读入（实例身份）"
        );
        std::fs::remove_file(&path).ok();

        // ② 绑定陈旧（段已不发布该 model）+ 另一段唯一发布 → 唯一段推断
        let path = write_registry(
            "stale",
            r#"
[[providers]]
name = "custom-anna"
provider_type = "anthropic"
api_key = ""
base_url = "https://ai.anna.tf"

[[providers]]
name = "custom-stepfun"
provider_type = "custom"
api_key = ""
base_url = "https://api.stepfun.com/v1"

[[providers.models]]
id = "step-5-preview"

[agent_models]
leader = "step-5-preview"
leader_provider = "custom-anna"
"#,
        );
        let registry = ModelRegistry::from_toml(path.to_str().unwrap()).unwrap();
        assert_eq!(
            registry.resolve_main_binding().unwrap(),
            ("custom-stepfun".to_string(), "step-5-preview".to_string()),
            "陈旧绑定不静默沿用；唯一候选时推断安全（别无选择）"
        );
        std::fs::remove_file(&path).ok();

        // ③ 同 id 两段发布 + 无绑定 → 报错（禁取段序首段）
        let path = write_registry(
            "multi",
            r#"
[[providers]]
name = "custom-stepfun"
provider_type = "custom"
api_key = ""
base_url = "https://api.stepfun.com/v1"

[[providers.models]]
id = "step-5-preview"

[[providers]]
name = "custom-anna"
provider_type = "anthropic"
api_key = ""
base_url = "https://ai.anna.tf"

[[providers.models]]
id = "step-5-preview"

[agent_models]
leader = "step-5-preview"
"#,
        );
        let registry = ModelRegistry::from_toml(path.to_str().unwrap()).unwrap();
        let err = registry
            .resolve_main_binding()
            .expect_err("同 id 多候选且无绑定必须报错");
        assert!(
            err.to_string().contains("provider binding is required"),
            "错误须含绑定要求契约，实际: {err}"
        );
        std::fs::remove_file(&path).ok();

        // ④ 单段发布 + 无绑定 → 唯一段推断
        let path = write_registry(
            "single",
            r#"
[[providers]]
name = "custom-only"
provider_type = "custom"
api_key = ""
base_url = "https://only.example/v1"

[[providers.models]]
id = "step-5-preview"

[agent_models]
leader = "step-5-preview"
"#,
        );
        let registry = ModelRegistry::from_toml(path.to_str().unwrap()).unwrap();
        assert_eq!(
            registry.resolve_main_binding().unwrap(),
            ("custom-only".to_string(), "step-5-preview".to_string())
        );
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn test_known_provider_from_id() {
        assert_eq!(
            KnownProvider::from_id("deepseek"),
            Some(KnownProvider::DeepSeek)
        );
        assert_eq!(KnownProvider::from_id("kimi"), Some(KnownProvider::Kimi));
        assert_eq!(KnownProvider::from_id("unknown"), None);
        assert_eq!(KnownProvider::DeepSeek.as_str(), "deepseek");
        assert_eq!(KnownProvider::Kimi.as_str(), "kimi");
    }

    /// ProviderOAuth TOML 序列化往返：`use_pkce` 缺省 = true（省略键不改变语义），
    /// 显式 false 必须保真；令牌/过期时间原样往返（加密由读写路径负责，serde 层不感知）。
    #[test]
    fn test_provider_oauth_toml_roundtrip() {
        let toml_with_default_pkce = r#"
authorize_url = "https://sso.example.com/authorize"
token_url = "https://sso.example.com/token"
client_id = "nuphus-cli"
"#;
        let oauth: ProviderOAuth = toml::from_str(toml_with_default_pkce).unwrap();
        assert!(oauth.use_pkce, "缺省 use_pkce 必须为 true");
        assert_eq!(oauth.scopes, "");
        assert_eq!(oauth.redirect_port, None);
        assert_eq!(oauth.access_token, "");
        assert_eq!(oauth.expires_at, None);

        let toml_explicit = r#"
authorize_url = "https://sso.example.com/authorize"
token_url = "https://sso.example.com/token"
client_id = "nuphus-cli"
scopes = "read write"
use_pkce = false
redirect_port = 19110
access_token = "at-1"
refresh_token = "rt-1"
expires_at = 1800000000
"#;
        let oauth: ProviderOAuth = toml::from_str(toml_explicit).unwrap();
        assert!(!oauth.use_pkce, "显式 false 必须保真");
        assert_eq!(oauth.scopes, "read write");
        assert_eq!(oauth.redirect_port, Some(19110));
        assert_eq!(oauth.access_token, "at-1");
        assert_eq!(oauth.refresh_token, "rt-1");
        assert_eq!(oauth.expires_at, Some(1_800_000_000));

        // 往返：serde 序列化 → 反序列化等值
        let re: ProviderOAuth = toml::from_str(&toml::to_string(&oauth).unwrap()).unwrap();
        assert_eq!(re.access_token, oauth.access_token);
        assert_eq!(re.refresh_token, oauth.refresh_token);
        assert_eq!(re.expires_at, oauth.expires_at);
        assert!(!re.use_pkce);
    }

    /// 旧 providers.toml（无 oauth 键）读入 → oauth == None，不破坏既有段。
    #[test]
    fn test_provider_config_oauth_defaults_to_none() {
        let doc: toml::Value = r#"
name = "custom-a"
provider_type = "custom"
api_key = "sk-1"
base_url = "https://relay.example.com/v1"

[[providers.models]]
id = "m1"
"#
        .parse()
        .unwrap();
        // 经与 from_toml 相同的反序列化入口验证缺省行为
        let cfg: ProviderConfig = serde::Deserialize::deserialize(doc).unwrap();
        assert!(cfg.oauth.is_none());
    }

    #[test]
    fn test_model_registry_alias_lookup() {
        let mut registry = ModelRegistry {
            model: "deepseek-v4-flash".to_string(),
            providers: vec![ProviderConfig {
                name: "deepseek".to_string(),
                provider_type: KnownProvider::DeepSeek,
                api_key: "test-key".to_string(),
                base_url: "https://api.deepseek.com".to_string(),
                auth_header: "authorization".to_string(),
                auth_prefix: "Bearer ".to_string(),
                timeout_secs: 300,
                models: vec![ModelEntry {
                    transport: None,
                    responses: None,
                    id: "deepseek-v4-flash".to_string(),
                    alias: vec!["deepseek".to_string(), "default".to_string()],
                    max_tokens: None,
                    context_window: None,
                    supports_streaming: true,
                    supports_vision: false,
                    supports_audio: false,
                    supports_image_generation: false,
                    reasoning_efforts: Vec::new(),
                    default_effort: None,
                    cost_per_million_in: None,
                    cost_per_million_out: None,
                    source: ModelSource::Auto,
                    context_window_source: None,
                    max_output_tokens: None,
                    max_output_tokens_source: None,
                    supports_video: None,
                    supports_tool_calling: None,
                    reasoning_required: None,
                }],
                reasoning_effort: None,
                extra_headers: BTreeMap::new(),
                oauth: None,
            }],
            capabilities: Capabilities::default(),
            jev: JevConfig::default(),
            laya: LayaConfig::default(),
            alias_map: Default::default(),
            leader_provider: None,
            source_path: None,
        };
        registry.build_alias_map();

        // Lookup by alias
        let (provider, model) = registry.find_model("deepseek").unwrap();
        assert_eq!(provider.name, "deepseek");
        assert_eq!(model.id, "deepseek-v4-flash");

        // Lookup by ID
        let (_provider2, model2) = registry.find_model("deepseek-v4-flash").unwrap();
        assert_eq!(model2.id, "deepseek-v4-flash");

        // List models
        let models = registry.list_models();
        assert_eq!(models.len(), 1);
        assert_eq!(
            models[0],
            ("deepseek".to_string(), "deepseek-v4-flash".to_string())
        );
    }

    #[test]
    fn test_model_registry_toml_roundtrip() {
        let toml_str = r#"
default_model = "kimi-for-coding"

[[providers]]
name = "kimi"
provider_type = "kimi"
api_key = "sk-test"
base_url = "https://api.kimi.com/coding/v1"

[[providers.models]]
id = "kimi-for-coding"
alias = ["kimi"]
supports_streaming = true
"#;

        let mut registry: ModelRegistry = toml::from_str(toml_str).unwrap();
        assert_eq!(registry.model, "kimi-for-coding");
        assert_eq!(registry.providers.len(), 1);
        assert_eq!(registry.providers[0].name, "kimi");
        assert_eq!(registry.providers[0].provider_type, KnownProvider::Kimi);

        // Need to manually build alias map (TOML deserialization does not call build_alias_map)
        registry.build_alias_map();

        // Alias lookup
        let (_provider, model) = registry.find_model("kimi").unwrap();
        assert_eq!(model.id, "kimi-for-coding");
    }

    #[test]
    fn vision_provider_is_optional_for_legacy_configs() {
        let legacy: ModelRegistry = toml::from_str(
            r#"
[[providers]]
name = "custom"
provider_type = "custom"
api_key = ""

[[providers.models]]
id = "m"

[capabilities]
vision = "m"
"#,
        )
        .unwrap();
        assert_eq!(legacy.capabilities.vision, "m");
        assert!(legacy.capabilities.vision_provider.is_empty());

        let current: ModelRegistry = toml::from_str(
            r#"
[[providers]]
name = "custom"
provider_type = "custom"
api_key = ""

[[providers.models]]
id = "m"

[capabilities]
vision = "m"
vision_provider = "custom"
"#,
        )
        .unwrap();
        assert_eq!(current.capabilities.vision_provider, "custom");
    }

    /// Minimal ProviderConfig helper for candidate-lookup tests.
    fn test_provider(
        name: &str,
        kind: KnownProvider,
        models: &[(&str, &[&str])],
    ) -> ProviderConfig {
        ProviderConfig {
            name: name.to_string(),
            provider_type: kind,
            api_key: "test-key".to_string(),
            base_url: String::new(),
            auth_header: String::new(),
            auth_prefix: String::new(),
            timeout_secs: 300,
            models: models
                .iter()
                .map(|(id, aliases)| ModelEntry {
                    transport: None,
                    responses: None,
                    id: id.to_string(),
                    alias: aliases.iter().map(|s| s.to_string()).collect(),
                    max_tokens: None,
                    context_window: None,
                    supports_streaming: true,
                    supports_vision: false,
                    supports_audio: false,
                    supports_image_generation: false,
                    reasoning_efforts: Vec::new(),
                    default_effort: None,
                    cost_per_million_in: None,
                    cost_per_million_out: None,
                    source: ModelSource::Auto,
                    context_window_source: None,
                    max_output_tokens: None,
                    max_output_tokens_source: None,
                    supports_video: None,
                    supports_tool_calling: None,
                    reasoning_required: None,
                })
                .collect(),
            reasoning_effort: None,
            extra_headers: BTreeMap::new(),
            oauth: None,
        }
    }

    /// `test_provider` variant with explicit per-model context windows
    /// (`None` = the segment declares no window for that model) — context-window
    /// resolution fixtures need to control which same-id candidate carries a value.
    fn provider_with_windows(
        name: &str,
        kind: KnownProvider,
        models: &[(&str, Option<usize>)],
    ) -> ProviderConfig {
        let mut provider = test_provider(name, kind, &[]);
        provider.models = models
            .iter()
            .map(|(id, window)| ModelEntry {
                transport: None,
                responses: None,
                id: id.to_string(),
                alias: Vec::new(),
                max_tokens: None,
                context_window: *window,
                supports_streaming: true,
                supports_vision: false,
                supports_audio: false,
                supports_image_generation: false,
                reasoning_efforts: Vec::new(),
                default_effort: None,
                cost_per_million_in: None,
                cost_per_million_out: None,
                source: ModelSource::Auto,
                context_window_source: None,
                max_output_tokens: None,
                max_output_tokens_source: None,
                supports_video: None,
                supports_tool_calling: None,
                reasoning_required: None,
            })
            .collect();
        provider
    }

    fn registry_with(providers: Vec<ProviderConfig>) -> ModelRegistry {
        let model = providers
            .first()
            .and_then(|p| p.models.first())
            .map(|m| m.id.clone())
            .unwrap_or_default();
        let mut registry = ModelRegistry {
            model,
            providers,
            capabilities: Capabilities::default(),
            jev: JevConfig::default(),
            laya: LayaConfig::default(),
            alias_map: Default::default(),
            leader_provider: None,
            source_path: None,
        };
        registry.build_alias_map();
        registry
    }

    /// find_model_candidates resolves an alias to its canonical id and returns
    /// every segment publishing that id.
    #[test]
    fn test_find_model_candidates_alias_hit() {
        let registry = registry_with(vec![test_provider(
            "deepseek",
            KnownProvider::DeepSeek,
            &[("deepseek-v4-flash", &["deepseek", "default"])],
        )]);

        let candidates = registry.find_model_candidates("deepseek");
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].0.name, "deepseek");
        assert_eq!(candidates[0].1.id, "deepseek-v4-flash");

        // find_model on the alias is unchanged.
        let (provider, model) = registry.find_model("deepseek").unwrap();
        assert_eq!(provider.name, "deepseek");
        assert_eq!(model.id, "deepseek-v4-flash");
    }

    /// Cross-segment duplicate: candidates lists both, find_model keeps the
    /// segment-order first and only warns.
    #[test]
    fn test_find_model_candidates_cross_segment_duplicate() {
        let registry = registry_with(vec![
            test_provider("zhipu", KnownProvider::Zhipu, &[("glm-4.7", &["glm"])]),
            test_provider(
                "opencode-go",
                KnownProvider::OpenCodeGo,
                &[("glm-4.7", &[]), ("gpt-5.6-luna", &[])],
            ),
        ]);

        // Direct id match → both segments.
        let candidates = registry.find_model_candidates("glm-4.7");
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0].0.name, "zhipu");
        assert_eq!(candidates[1].0.name, "opencode-go");

        // Alias hit expands to canonical id → same full candidate set.
        let via_alias = registry.find_model_candidates("glm");
        assert_eq!(via_alias.len(), 2);
        assert_eq!(via_alias[0].0.name, "zhipu");
        assert_eq!(via_alias[1].0.name, "opencode-go");

        // Legacy find_model still returns segment-order first (compat) — the
        // ambiguity only emits a warning.
        let (provider, model) = registry.find_model("glm-4.7").unwrap();
        assert_eq!(provider.name, "zhipu");
        assert_eq!(model.id, "glm-4.7");
    }

    /// No match → empty vec (never falls back to the default model).
    #[test]
    fn test_find_model_candidates_no_match() {
        let registry = registry_with(vec![test_provider(
            "zhipu",
            KnownProvider::Zhipu,
            &[("glm-4.7", &[])],
        )]);

        assert!(registry.find_model_candidates("no-such-model").is_empty());
        assert_eq!(registry.find_model_candidates("glm-4.7").len(), 1);
    }

    /// Provider-exact only（二元组化 P1）：同 id 跨段时，段内无值、绑定缺失、
    /// 幽灵段名——**一律 None**。原「扫候选取首个带值」规则已删：custom-xxx
    /// 多实例同 id 是常态，sibling 供给窗口是静默错路由，不是兜底。
    #[test]
    fn test_resolve_context_window_provider_exact_only() {
        let registry = registry_with(vec![
            provider_with_windows("custom", KnownProvider::Custom, &[("m", None)]),
            provider_with_windows("deepseek", KnownProvider::DeepSeek, &[("m", Some(64_000))]),
        ]);

        // 段内无值 → None（不扫 sibling，哪怕 sibling 有值）
        assert_eq!(registry.resolve_context_window(Some("custom"), "m"), None);
        // 段内有值 → 段内值（段序首段不干扰段限定结果）
        assert_eq!(
            registry.resolve_context_window(Some("deepseek"), "m"),
            Some(64_000)
        );
        // 绑定缺失（None / 空串 / 幽灵段名）→ None，一律不猜
        assert_eq!(registry.resolve_context_window(None, "m"), None);
        assert_eq!(registry.resolve_context_window(Some(""), "m"), None);
        assert_eq!(
            registry.resolve_context_window(Some("gone-provider"), "m"),
            None
        );
        // 模型不存在 → None
        assert_eq!(
            registry.resolve_context_window(Some("deepseek"), "no-such-model"),
            None
        );

        // alias 同样只走段限定：别段同 id 的值不得经 alias 泄漏进来
        let mut aliased =
            provider_with_windows("deepseek", KnownProvider::DeepSeek, &[("m", None)]);
        aliased.models[0].alias = vec!["m-alias".to_string()];
        let aliased_registry = registry_with(vec![
            aliased,
            provider_with_windows("custom", KnownProvider::Custom, &[("m", Some(32_000))]),
        ]);
        assert_eq!(
            aliased_registry.resolve_context_window(Some("deepseek"), "m-alias"),
            None,
            "deepseek 段 m-alias 无窗口值 → None；custom 段同 id 的 32_000 不得跨段泄漏"
        );
        assert_eq!(
            aliased_registry.resolve_context_window(Some("custom"), "m-alias"),
            None,
            "custom 段无 m-alias 条目（alias 属 deepseek 段）→ None，不扫 sibling"
        );
    }

    /// `test_provider` variant with explicit capability flags + max_tokens —
    /// capability-resolution fixtures need to control which same-id candidate
    /// declares vision / image_generation / max_tokens.
    fn provider_with_caps(
        name: &str,
        kind: KnownProvider,
        models: &[(&str, bool, bool, Option<u32>)],
    ) -> ProviderConfig {
        let mut provider = test_provider(name, kind, &[]);
        provider.models = models
            .iter()
            .map(|(id, vision, image_gen, max_tokens)| ModelEntry {
                transport: None,
                responses: None,
                id: id.to_string(),
                alias: Vec::new(),
                max_tokens: *max_tokens,
                context_window: None,
                supports_streaming: true,
                supports_vision: *vision,
                supports_audio: false,
                supports_image_generation: *image_gen,
                reasoning_efforts: Vec::new(),
                default_effort: None,
                cost_per_million_in: None,
                cost_per_million_out: None,
                source: ModelSource::Auto,
                context_window_source: None,
                max_output_tokens: None,
                max_output_tokens_source: None,
                supports_video: None,
                supports_tool_calling: None,
                reasoning_required: None,
            })
            .collect();
        provider
    }

    /// `resolve_capability` provider-exact wins; empty provider = no hint =
    /// candidate scan; a candidate lacking the capability never masks a sibling.
    #[test]
    fn test_resolve_capability_provider_exact_and_scan() {
        let registry = registry_with(vec![
            // Segment-order first: declares NO vision.
            provider_with_caps(
                "deepseek",
                KnownProvider::DeepSeek,
                &[("m", false, false, None)],
            ),
            // Later segment: declares vision.
            provider_with_caps("custom", KnownProvider::Custom, &[("m", true, false, None)]),
        ]);

        // Provider-exact: deepseek has no vision → None (not masked by custom).
        assert!(registry
            .resolve_capability(Some("deepseek"), "m", |e| e.supports_vision)
            .is_none());
        // Provider-exact: custom has vision → resolved.
        assert!(registry
            .resolve_capability(Some("custom"), "m", |e| e.supports_vision)
            .is_some());
        // No hint → None（二元组化 P2-a）：旧「扫候选取有值 sibling」规则已删——
        // sibling 的能力/取值跨段泄漏即错路由，缺绑定一律显式 unknown。
        assert!(registry
            .resolve_capability(None, "m", |e| e.supports_vision)
            .is_none());
        // Empty provider == no hint → None（同上，不猜）。
        assert!(registry
            .resolve_capability(Some(""), "m", |e| e.supports_vision)
            .is_none());
    }

    /// No candidate (or no candidate) declares the capability → None.
    #[test]
    fn test_resolve_capability_absent_is_none() {
        let registry = registry_with(vec![test_provider(
            "deepseek",
            KnownProvider::DeepSeek,
            &[("m", &[])],
        )]);
        assert!(registry
            .resolve_capability(None, "m", |e| e.supports_vision)
            .is_none());
        // Unknown model id → None.
        assert!(registry
            .resolve_capability(None, "nope", |e| e.supports_vision)
            .is_none());
    }

    /// `get_max_output_tokens` is provider-aware: exact segment wins, and a
    /// candidate without `max_tokens` never masks a sibling that declares it.
    #[test]
    fn test_get_max_output_tokens_provider_aware() {
        let registry = registry_with(vec![
            // Segment-order first: no max_tokens.
            provider_with_caps(
                "deepseek",
                KnownProvider::DeepSeek,
                &[("m", false, false, None)],
            ),
            // Later segment: declares max_tokens.
            provider_with_caps(
                "custom",
                KnownProvider::Custom,
                &[("m", false, false, Some(65_536))],
            ),
        ]);

        // Exact binding hits the declaring segment.
        assert_eq!(
            registry.get_max_output_tokens(Some("custom"), "m"),
            Some(65_536)
        );
        // Exact binding on a segment without a value → None (does not borrow the
        // sibling's value).
        assert_eq!(registry.get_max_output_tokens(Some("deepseek"), "m"), None);
        // No hint → None（二元组化 P2-a）：段限定 only，sibling 的 65_536 不得
        // 跨段泄漏成 deepseek 段的输出上限。
        assert_eq!(registry.get_max_output_tokens(None, "m"), None);
        assert_eq!(registry.get_max_output_tokens(Some(""), "m"), None);
    }

    /// 解析链（本轮新增）：用户手写 `max_tokens` 优先；未手写才回落到 provider
    /// 上报的 `max_output_tokens`（上游事实）；两者皆无 → `None`（调用方省略
    /// 字段，让服务端官方默认生效）。仍按段限定，不跨段取值。
    ///
    /// 反向验证：把 `get_max_output_tokens` 改回「只读 `max_tokens`」时，
    /// `reported-only` 的三条断言全红。
    #[test]
    fn test_get_max_output_tokens_user_then_reported() {
        let registry: ModelRegistry = toml::from_str(
            r#"
[[providers]]
name = "custom-a"
provider_type = "custom"
api_key = ""

[[providers.models]]
id = "user-wins"
max_tokens = 4096
max_output_tokens = 64000
max_output_tokens_source = "api"

[[providers.models]]
id = "reported-only"
max_output_tokens = 64000
max_output_tokens_source = "api"

[[providers.models]]
id = "neither"
"#,
        )
        .unwrap();

        assert_eq!(
            registry.get_max_output_tokens(Some("custom-a"), "user-wins"),
            Some(4_096),
            "用户手写 max_tokens 是意图层，优先于 provider 上报的自然上限"
        );
        assert_eq!(
            registry.get_max_output_tokens(Some("custom-a"), "reported-only"),
            Some(64_000),
            "未手写时回落到采集到的自然上限"
        );
        assert_eq!(
            registry.get_max_output_tokens(Some("custom-a"), "neither"),
            None,
            "两层都没有 → None（调用方省略字段，绝不回落 builtin 8192）"
        );
        assert_eq!(
            registry.get_max_output_tokens(None, "reported-only"),
            None,
            "无段绑定 → None：采集值同样按段限定"
        );

        assert_eq!(
            registry.get_output_budget(Some("custom-a"), "user-wins"),
            Some(OutputBudget {
                cap: 4_096,
                user_explicit: true,
            }),
            "手写 max_tokens 必须带 user_explicit=true"
        );
        assert_eq!(
            registry.get_output_budget(Some("custom-a"), "reported-only"),
            Some(OutputBudget {
                cap: 64_000,
                user_explicit: false,
            }),
            "采集 max_output_tokens 必须带 user_explicit=false（仅能力上限，不是请求预算）"
        );
        assert_eq!(
            registry.get_output_budget(Some("custom-a"), "neither"),
            None
        );
    }

    /// providers.toml 向后兼容（本轮新增字段）：旧文件（无 `max_output_tokens`
    /// / `max_output_tokens_source`）照常反序列化为 `None`；未采集到时序列化
    /// 不产生任何 TOML 噪音（`skip_serializing_if`）。
    #[test]
    fn test_max_output_tokens_toml_compat_and_silent_when_empty() {
        let registry: ModelRegistry = toml::from_str(
            r#"
[[providers]]
name = "legacy"
provider_type = "custom"
api_key = ""

[[providers.models]]
id = "m"
max_tokens = 2048
"#,
        )
        .unwrap();
        let entry = &registry.providers[0].models[0];
        assert_eq!(entry.max_output_tokens, None);
        assert_eq!(entry.max_output_tokens_source, None);

        let dumped = toml::to_string(&registry).unwrap();
        assert!(
            !dumped.contains("max_output_tokens"),
            "未采集到值时不得写字段（无 TOML 噪音）: {dumped}"
        );
    }

    /// Capability provider fields round-trip; legacy configs omitting them
    /// deserialize to empty strings (compat: resolved by model id).
    #[test]
    fn test_capabilities_provider_fields_roundtrip() {
        let legacy = r#"
[capabilities]
vision = "gpt-4o"
stt = "whisper"
tts = "tts-1"
voice = "clone"
image_generation = "dall-e"
"#;
        let registry: ModelRegistry = toml::from_str(legacy).unwrap();
        assert!(registry.capabilities.stt_provider.is_empty());
        assert!(registry.capabilities.tts_provider.is_empty());
        assert!(registry.capabilities.voice_provider.is_empty());
        assert!(registry.capabilities.image_generation_provider.is_empty());
        assert!(registry.capabilities.video_generation.is_empty());
        assert!(registry.capabilities.video_generation_provider.is_empty());

        let current = r#"
[capabilities]
vision = "gpt-4o"
vision_provider = "seg-a"
stt = "whisper"
stt_provider = "seg-b"
tts = "tts-1"
tts_provider = "seg-c"
voice = "clone"
voice_provider = "seg-d"
image_generation = "dall-e"
image_generation_provider = "seg-e"
video_generation = "MiniMax-H3"
video_generation_provider = "seg-f"
"#;
        let registry: ModelRegistry = toml::from_str(current).unwrap();
        assert_eq!(registry.capabilities.stt_provider, "seg-b");
        assert_eq!(registry.capabilities.tts_provider, "seg-c");
        assert_eq!(registry.capabilities.voice_provider, "seg-d");
        assert_eq!(registry.capabilities.image_generation_provider, "seg-e");
        assert_eq!(registry.capabilities.video_generation, "MiniMax-H3");
        assert_eq!(registry.capabilities.video_generation_provider, "seg-f");
    }
}
