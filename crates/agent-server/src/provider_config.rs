//! Provider 配置与凭据解析（LT-1 C1 · Task 4b）。
//!
//! Agent 进程内 provider 事实的三层合并：
//! 1. **Built-in**（`MODE_BUILTIN_PROVIDER_CONFIG_FILE` 指向的随包/开发树 Release）；
//! 2. **Personal**（`MODE_PERSONAL_PROVIDER_CONFIG_FILE` 指向的 `provider_config.json`，
//!    每次解析现读，不持有可变状态）；
//! 3. **Account Overlay**（宿主经 `provider/updateAccountConfig` 交付的账号快照，
//!    进程内存持有，按 revision 去重）。
//!
//! 合并本身不在这里实现：文件层走 [`provider_config_source::read_snapshot`]（与壳侧
//! `AgentProviderSource` 同一读取口径），三层叠加走 [`provider_resolver`] 的纯解析器
//! （Personal 覆盖 Built-in/Account 的既有规则与其一致）。本模块只负责协议信封的
//! 严格解析、revision 去重、回执构造，以及把选中 `providerId/modelId` 投影成
//! [`ResolvedProvider`]（端点 + 凭据 + 能力），供 Task 7 的 `session/create` 构造
//! `provider-http` 适配器。
//!
//! 安全边界：`Debug`/`Display` 与错误文案永不携带 API key（镜像
//! `OpenAiChatConfig` / `AnthropicMessagesConfig` / `OpenAiResponsesConfig` 的掩码
//! 做法）；协议选择只在适配器映射出口（`to_*_config`）裁决，格式不匹配显式报错而
//! 不静默走错协议。本模块不做任何网络请求、不做 env 级模型 URL 重写、不连官方平台。

use std::collections::BTreeMap;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use agent_protocol::provider_runtime_headers::ProviderAccountAccess;
use indexmap::IndexMap;
use model_selection::ModelSelection;
use provider_config::{
    parse_account_provider_config_map, AccountProviderState, AccountProviderStates, Field,
    JsonValue, ProviderAccess, ProviderApiType, ProviderConfigMap, ZhipuAccountAccess,
};
use provider_config_repository::{
    resolve_node_provider_runtime_paths, MODE_BUILTIN_PROVIDER_CONFIG_FILE_ENV,
    MODE_PERSONAL_PROVIDER_CONFIG_FILE_ENV,
};
use provider_config_source::{read_snapshot, ProviderConfigSnapshot};
use provider_http::{AnthropicMessagesConfig, OpenAiChatConfig, OpenAiResponsesConfig};
use provider_resolver::{ProviderConfigResolution, ProviderConfigResolverInput};
use serde::Deserialize;
use serde_json::Value;

/// 宿主 → Agent 的账号 Provider 配置交付方法名（与 `agent-process` 的发送方常量同值）。
pub const PROVIDER_UPDATE_ACCOUNT_CONFIG_METHOD: &str = "provider/updateAccountConfig";

/// 模型端点的线上协议格式。C1 适配 OpenAI Chat Completions，C2 · T4 增加
/// Anthropic Messages，C2 · T5 增加 OpenAI Responses；三者与适配器一一对应。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiFormat {
    OpenAiChatCompletions,
    AnthropicMessages,
    OpenAiResponses,
}

impl ApiFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAiChatCompletions => "openai-chat-completions",
            Self::AnthropicMessages => "anthropic-messages",
            Self::OpenAiResponses => "openai-responses",
        }
    }
}

impl fmt::Display for ApiFormat {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// 解析失败的显式错误面。变体本身不含凭据；文案只带 provider/model 与缺失字段名。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderConfigError {
    /// `provider/updateAccountConfig` 参数不合法（JSON-RPC `-32602`）。
    InvalidParams { message: String },
    /// 文件层 / env 路径不可用（builtin 缺失、路径未注入等）。
    ConfigUnavailable { message: String },
    /// 模型选择里的 provider 不在合并结果中。
    ProviderNotFound { provider_id: String },
    /// provider 存在但没有选中的模型。
    ModelNotFound {
        provider_id: String,
        model_id: String,
    },
    /// 缺少端点字段（`api.type` / `api.baseUrl` / `access.apiKey`）。
    MissingEndpointField {
        provider_id: String,
        model_id: String,
        field: &'static str,
    },
    /// `api.type` 存在但当前没有对应适配器（或请求的映射方向不匹配）。
    UnsupportedApiFormat {
        provider_id: String,
        model_id: String,
        api_format: String,
    },
}

impl ProviderConfigError {
    fn invalid_params(message: impl Into<String>) -> Self {
        Self::InvalidParams {
            message: message.into(),
        }
    }

    /// JSON-RPC 错误码：参数不合法 `-32602`，其余（配置/路径不可用）按内部错误
    /// `-32603` 暴露；Task 7 的 session 方法沿用这一映射。
    pub fn code(&self) -> i64 {
        match self {
            Self::InvalidParams { .. } => -32602,
            _ => -32603,
        }
    }
}

impl fmt::Display for ProviderConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidParams { message } | Self::ConfigUnavailable { message } => {
                formatter.write_str(message)
            }
            Self::ProviderNotFound { provider_id } => {
                write!(formatter, "Provider 不存在: {provider_id}")
            }
            Self::ModelNotFound {
                provider_id,
                model_id,
            } => write!(
                formatter,
                "Provider {provider_id} 不存在模型 {model_id}"
            ),
            Self::MissingEndpointField {
                provider_id,
                model_id,
                field,
            } => write!(
                formatter,
                "Provider {provider_id} 模型 {model_id} 缺少 {field}，无法解析可用端点"
            ),
            Self::UnsupportedApiFormat {
                provider_id,
                model_id,
                api_format,
            } => write!(
                formatter,
                "Provider {provider_id} 模型 {model_id} 的 apiFormat {api_format} 暂不支持（当前适配 openai-chat-completions / anthropic-messages / openai-responses）"
            ),
        }
    }
}

impl std::error::Error for ProviderConfigError {}

/// 已解析的模型端点与凭据。`api_key` 只经 `Debug`/`Display` 的掩码路径可见。
#[derive(Clone, PartialEq, Eq)]
pub struct ResolvedProvider {
    pub provider_id: String,
    pub model_id: String,
    pub base_url: String,
    pub api_key: String,
    pub api_format: ApiFormat,
    pub max_output_tokens: Option<u64>,
    pub context_window: Option<u64>,
    /// provider 配置 `api.headers`（保序）；构造 `OpenAiChatConfig` 的 `extra_headers`。
    pub headers: Vec<(String, String)>,
}

/// 解析的中间形态（Task 8 控制器裁决 4）：凭据来自进程内配置（`api-key`）还是
/// 需要向宿主要运行时头（账号型 `zhipu-account` 族，OAuth→API Key 兑换归宿主）。
///
/// `resolve()` 对 [`Resolution::Account`] 保持既有口径（缺 `access.apiKey` 显式
/// 报错）；账号钩子的发起方（`HubProviderSource`）经 [`ProviderConfigHub::
/// resolve_account_target`] 拿到宿主请求所需事实，拿到 key 后用
/// [`ProviderConfigHub::resolve_account_provider`] 拼回 [`ResolvedProvider`]。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    ApiKey(ResolvedProvider),
    Account(AccountRuntimeHeadersTarget),
}

/// 账号型 provider 的可执行事实（端点/能力 + 账号访问描述）。**不含** API key——
/// key 由宿主经 `interaction/requestProviderRuntimeHeaders` 的应答提供。
#[derive(Clone, PartialEq, Eq)]
pub struct AccountRuntimeHeadersTarget {
    pub provider_id: String,
    pub model_id: String,
    pub base_url: String,
    pub api_format: ApiFormat,
    pub max_output_tokens: Option<u64>,
    pub context_window: Option<u64>,
    /// provider 配置 `api.headers`（保序）。
    pub headers: Vec<(String, String)>,
    /// 反向请求 params 的 `accountAccess`（协议严格形状）。
    pub account_access: ProviderAccountAccess,
}

/// `Debug` 与 [`ResolvedProvider`] 同口径：头值可能是另一把凭据，只显示头名。
impl fmt::Debug for AccountRuntimeHeadersTarget {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AccountRuntimeHeadersTarget")
            .field("provider_id", &self.provider_id)
            .field("model_id", &self.model_id)
            .field("base_url", &self.base_url)
            .field("api_format", &self.api_format)
            .field("max_output_tokens", &self.max_output_tokens)
            .field("context_window", &self.context_window)
            .field(
                "headers",
                &self
                    .headers
                    .iter()
                    .map(|(name, _)| name.as_str())
                    .collect::<Vec<_>>(),
            )
            .field("account_access", &self.account_access)
            .finish()
    }
}

impl ResolvedProvider {
    /// 映射到 OpenAI Chat Completions 适配器配置。
    ///
    /// `api_format` 不是 `openai-chat-completions` 时显式报不支持，不允许静默走错协议
    /// （Anthropic 走 [`Self::to_anthropic_messages_config`]）。
    pub fn to_openai_chat_config(&self) -> Result<OpenAiChatConfig, ProviderConfigError> {
        if self.api_format != ApiFormat::OpenAiChatCompletions {
            return Err(self.unsupported_format());
        }
        Ok(OpenAiChatConfig {
            base_url: self.base_url.clone(),
            api_key: self.api_key.clone(),
            model: self.model_id.clone(),
            max_output_tokens: self.max_output_tokens,
            extra_headers: self.headers.clone(),
        })
    }

    /// 映射到 Anthropic Messages 适配器配置（C2 · Task 4）。
    ///
    /// `api_format` 不是 `anthropic-messages` 时显式报不支持。provider 配置没有
    /// `anthropic-version` 字段，版本头用适配器的公开文档默认值（`None`）。
    pub fn to_anthropic_messages_config(
        &self,
    ) -> Result<AnthropicMessagesConfig, ProviderConfigError> {
        if self.api_format != ApiFormat::AnthropicMessages {
            return Err(self.unsupported_format());
        }
        Ok(AnthropicMessagesConfig {
            base_url: self.base_url.clone(),
            api_key: self.api_key.clone(),
            model: self.model_id.clone(),
            max_output_tokens: self.max_output_tokens,
            extra_headers: self.headers.clone(),
            anthropic_version: None,
        })
    }

    /// 映射到 OpenAI Responses 适配器配置（C2 · Task 5）。
    ///
    /// `api_format` 不是 `openai-responses` 时显式报不支持。provider 配置没有
    /// `store` 字段，`store` 保持 `None`（不发明默认值）。
    pub fn to_openai_responses_config(&self) -> Result<OpenAiResponsesConfig, ProviderConfigError> {
        if self.api_format != ApiFormat::OpenAiResponses {
            return Err(self.unsupported_format());
        }
        Ok(OpenAiResponsesConfig {
            base_url: self.base_url.clone(),
            api_key: self.api_key.clone(),
            model: self.model_id.clone(),
            max_output_tokens: self.max_output_tokens,
            extra_headers: self.headers.clone(),
            store: None,
        })
    }

    fn unsupported_format(&self) -> ProviderConfigError {
        ProviderConfigError::UnsupportedApiFormat {
            provider_id: self.provider_id.clone(),
            model_id: self.model_id.clone(),
            api_format: self.api_format.as_str().to_owned(),
        }
    }

    /// 把会话级归因 header 追加到 `extra_headers`（规范见
    /// `docs/specs/model-request-attribution-headers.md`）。
    ///
    /// 为什么必须在**请求解析时**加而不是在 provider 配置里预置：这些值
    /// （sessionId）是会话级事实，`ResolvedProvider` 是 provider 级的，
    /// 后者被跨会话缓存复用。
    ///
    /// 与 Node runner（`runner-attribution.ts`）逐条对齐。`x-opencode-session`
    /// 缺失会让 OpenCode Go 直接 400（"Request is missing x-opencode-session
    /// and cannot be routed efficiently"），是功能性必需，不是可选遥测。
    pub fn with_session_attribution_headers(&self, session_id: Option<&str>) -> Self {
        let mut next = self.clone();
        next.headers = merge_attribution_headers(&self.headers, &self.base_url, session_id);
        next
    }
}

/// 需要跨 provider 网络边界的归因 header 全名（与 Node runner 一致）。
const ATTRIBUTION_SESSION_HEADER: &str = "x-session-id";
const ATTRIBUTION_OPENCODE_SESSION_HEADER: &str = "x-opencode-session";

/// sessionId 的内部前缀：只服务于 CLI 存储与事件归因，不跨网络边界暴露。
const SESSION_ID_INTERNAL_PREFIXES: [&str; 2] = ["sess_", "subagent_agent_"];

/// 剥掉内部前缀；剥完为空则保留原值（与 Node `stripHeaderInternalPrefixes` 同义）。
fn strip_session_id_prefixes(value: &str) -> &str {
    let mut current = value;
    for prefix in SESSION_ID_INTERNAL_PREFIXES {
        if let Some(rest) = current.strip_prefix(prefix) {
            if !rest.is_empty() {
                current = rest;
            }
        }
    }
    current
}

/// baseUrl 是否 OpenCode Go（`*.opencode.ai` + path 恰为 `/zen/go/v1`）。
///
/// 与 Node `isOpenCodeGoBaseUrl` 同口径：host 精确匹配或子域；path 去尾斜杠后
/// 小写比较。`/zen/v1`（Zen 付费模板）**不**命中——两侧都如此，改动需一起做。
///
/// 手写解析而不引 `url` crate：这里只需要 scheme + authority + path 三段，
/// 为它加一个依赖不划算；解析失败（无 scheme、畸形）一律按「不命中」处理。
fn is_opencode_go_base_url(base_url: &str) -> bool {
    let trimmed = base_url.trim();
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return false;
    };
    if !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https") {
        return false;
    }
    // authority 到第一个 `/`、`?`、`#` 为止。
    let authority_end = rest
        .find(['/', '?', '#'])
        .unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let rest_after_authority = &rest[authority_end..];
    // 去掉 userinfo（`user:pass@host`）。
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = host_port
        .split(':')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if host.is_empty() {
        return false;
    }
    let on_domain = host == "opencode.ai" || host.ends_with(".opencode.ai");
    if !on_domain {
        return false;
    }
    // path 到第一个 `?`/`#` 为止，去尾斜杠后小写比较。
    let path_end = rest_after_authority
        .find(['?', '#'])
        .unwrap_or(rest_after_authority.len());
    let path = rest_after_authority[..path_end]
        .trim_end_matches('/')
        .to_ascii_lowercase();
    path == "/zen/go/v1"
}

/// 组装最终的 `extra_headers`：先去掉已有的同名归因头（避免用户配置里残留的
/// 旧值与新值并存），再按条件追加。
fn merge_attribution_headers(
    headers: &[(String, String)],
    base_url: &str,
    session_id: Option<&str>,
) -> Vec<(String, String)> {
    let mut merged: Vec<(String, String)> = headers
        .iter()
        .filter(|(name, _)| {
            let lower = name.to_ascii_lowercase();
            lower != ATTRIBUTION_SESSION_HEADER && lower != ATTRIBUTION_OPENCODE_SESSION_HEADER
        })
        .cloned()
        .collect();
    let Some(session_id) = session_id.map(str::trim).filter(|id| !id.is_empty()) else {
        return merged;
    };
    let value = strip_session_id_prefixes(session_id).to_string();
    merged.push((ATTRIBUTION_SESSION_HEADER.to_string(), value.clone()));
    // OpenCode Go 才发：该端点在服务端强制要求，缺了直接 400。
    if is_opencode_go_base_url(base_url) {
        merged.push((ATTRIBUTION_OPENCODE_SESSION_HEADER.to_string(), value));
    }
    merged
}

/// `Debug` 与 `OpenAiChatConfig` 同口径：密钥恒为掩码，头值（可能是另一把凭据）
/// 只显示头名。
impl fmt::Debug for ResolvedProvider {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ResolvedProvider")
            .field("provider_id", &self.provider_id)
            .field("model_id", &self.model_id)
            .field("base_url", &self.base_url)
            .field("api_key", &"<redacted>")
            .field("api_format", &self.api_format)
            .field("max_output_tokens", &self.max_output_tokens)
            .field("context_window", &self.context_window)
            .field(
                "headers",
                &self
                    .headers
                    .iter()
                    .map(|(name, _)| name.as_str())
                    .collect::<Vec<_>>(),
            )
            .finish()
    }
}

impl fmt::Display for ResolvedProvider {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "provider={} model={} base_url={} api_format={} api_key=<redacted>",
            self.provider_id, self.model_id, self.base_url, self.api_format
        )
    }
}

/// 目录投影里的一个模型条目（C2 T6：`settings.model.available` 的事实源）。
///
/// 只带快照面需要的事实（`agent-c2-contract.md` §4.4 观察字段）；目录没有的
/// 字段（独立 label、description 等）不伪造。`reasoning_levels` 是
/// `optionSpecs.reasoningLevel.values` 的保序原文。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelCatalogEntry {
    pub model_id: String,
    pub context_window: Option<u64>,
    pub max_output_tokens: Option<u64>,
    pub reasoning_levels: Vec<String>,
    pub input_format: Option<ModelInputFormatFacts>,
    pub output_format: Option<ModelOutputFormatFacts>,
}

/// `properties.inputFormat` 的已观察事实（缺档位按无事实，投影时落中性 `false`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelInputFormatFacts {
    pub supports_text: Option<bool>,
    pub supports_image: Option<bool>,
    pub supports_video: Option<bool>,
    pub supports_audio: Option<bool>,
    pub supports_pdf: Option<bool>,
}

/// `properties.outputFormat` 的已观察事实。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelOutputFormatFacts {
    pub supports_text: Option<bool>,
}

/// 一个 provider 的模型目录（`settings.model.available` 的投影输入）。
///
/// 不含凭据与端点；目录解析失败时调用方退「无目录」（快照 `available:[]`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderCatalog {
    pub provider_id: String,
    /// `providerName` 的已观察事实；缺失按 `None`（快照省略 `providerLabel`）。
    pub provider_label: Option<String>,
    /// resolver 保序的全部模型（builtin + personal 的 owned-order）。
    pub models: Vec<ModelCatalogEntry>,
}

/// `provider/updateAccountConfig` 的信封。信封级 `deny_unknown_fields`（严格解析）；
/// `states` 按 TS 交付快照「缺省空表」。
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UpdateAccountConfigParams {
    revision: String,
    based_on_mode_builtin_revision: String,
    providers: IndexMap<String, JsonValue>,
    #[serde(default)]
    states: IndexMap<String, AccountProviderState>,
}

/// 已接受的账号快照（解析后的类型化形态；revision 在 [`HubState`] 去重位）。
#[derive(Clone)]
struct AccountSnapshot {
    based_on_mode_builtin_revision: String,
    providers: ProviderConfigMap,
    states: AccountProviderStates,
}

#[derive(Default)]
struct HubState {
    /// 最近一次**接受**（不含失败交付）的快照 revision，去重依据。
    account_revision: Option<String>,
    account: Option<AccountSnapshot>,
}

/// Provider 配置 hub：账号快照接收 + 文件层合并 + 模型端点解析。
pub struct ProviderConfigHub {
    builtin_path: Option<String>,
    personal_path: Option<PathBuf>,
    /// 路径解析失败的延迟错误（env 只给了一边等）；resolve 时显式暴露。
    path_error: Option<String>,
    state: Mutex<HubState>,
}

impl fmt::Debug for ProviderConfigHub {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // 不打印快照内容：账号快照本身不含 API key，但 hub 是凭据解析入口，
        // Debug 面只暴露 revision 级事实。
        let account_revision = self
            .state
            .try_lock()
            .ok()
            .and_then(|state| state.account_revision.clone());
        formatter
            .debug_struct("ProviderConfigHub")
            .field("builtin_path", &self.builtin_path)
            .field("personal_path", &self.personal_path)
            .field("path_error", &self.path_error)
            .field("account_revision", &account_revision)
            .finish()
    }
}

impl Default for ProviderConfigHub {
    fn default() -> Self {
        Self::from_env()
    }
}

impl ProviderConfigHub {
    /// 生产构造：路径来自 shell 注入的 `MODE_*_PROVIDER_CONFIG_FILE`。
    ///
    /// 两个 env 都未注入 → 文件层不可用（resolve 显式报错，构造不失败）；
    /// 只注入一边 → 复用 `resolve_node_provider_runtime_paths` 的 both-or-none
    /// 规则，错误延迟到 resolve 时暴露。
    pub fn from_env() -> Self {
        let env: BTreeMap<String, String> = std::env::vars().collect();
        match resolve_node_provider_runtime_paths(&env) {
            Ok(Some(paths)) => Self {
                builtin_path: Some(paths.mode_builtin_file_path),
                personal_path: Some(PathBuf::from(paths.personal_file_path)),
                path_error: None,
                state: Mutex::new(HubState::default()),
            },
            Ok(None) => Self {
                builtin_path: None,
                personal_path: None,
                path_error: None,
                state: Mutex::new(HubState::default()),
            },
            Err(error) => Self {
                builtin_path: None,
                personal_path: None,
                path_error: Some(error.message().to_owned()),
                state: Mutex::new(HubState::default()),
            },
        }
    }

    /// 测试/嵌入构造：显式指定 Built-in 与 Personal 文件路径。
    pub fn with_paths(builtin_path: impl Into<String>, personal_path: impl Into<PathBuf>) -> Self {
        Self {
            builtin_path: Some(builtin_path.into()),
            personal_path: Some(personal_path.into()),
            path_error: None,
            state: Mutex::new(HubState::default()),
        }
    }

    /// 最近一次接受的账号快照 revision（诊断/对账用）。
    pub fn account_revision(&self) -> Option<String> {
        self.state
            .lock()
            .expect("provider config state poisoned")
            .account_revision
            .clone()
    }

    /// 解析结果代际（provider 缓存键的一部分；最终评审 I6）。
    ///
    /// 由三部分组成：账号快照 revision、builtin 文件内容指纹、personal 文件内容指纹。
    /// personal 配置轮换 key / base URL 后指纹变化，worker 在下一个 turn 重新解析
    /// provider，不再复用旧实例（凭据/端点随配置走）。
    pub fn resolve_generation(&self) -> String {
        let account = self.account_revision().unwrap_or_default();
        format!(
            "account={account};builtin={};personal={}",
            file_fingerprint(self.builtin_path.as_deref().map(Path::new)),
            file_fingerprint(self.personal_path.as_deref())
        )
    }

    /// 最近一次接受的快照所基于的 Built-in revision（宿主交付值；诊断/对账用）。
    pub fn account_based_on_mode_builtin_revision(&self) -> Option<String> {
        self.state
            .lock()
            .expect("provider config state poisoned")
            .account
            .as_ref()
            .map(|snapshot| snapshot.based_on_mode_builtin_revision.clone())
    }

    /// 处理 `provider/updateAccountConfig` 请求。
    ///
    /// 严格解析 `{revision, basedOnModeBuiltinRevision, providers, states}`；
    /// revision 与最近一次接受的快照相同 → `unchanged` 且**不替换**已存储快照；
    /// 解析失败 → `-32602` 且保留上一份快照（fail-closed）。回执
    /// `{receivedRevision, providerCount, status}` 的 `receivedRevision` 恒等于交付
    /// `revision`：发送方（`agent-process::ProviderConfigSync`）只在回执版本一致时
    /// 才标记已交付，不一致或报错都会在下轮重试。
    pub fn handle_account_config(&self, params: Value) -> Result<Value, ProviderConfigError> {
        let parsed: UpdateAccountConfigParams =
            serde_json::from_value(params).map_err(|error| {
                ProviderConfigError::invalid_params(format!(
                    "provider/updateAccountConfig 参数不合法: {error}"
                ))
            })?;

        let mut state = self.state.lock().expect("provider config state poisoned");
        if state.account_revision.as_deref() == Some(parsed.revision.as_str()) {
            let provider_count = state
                .account
                .as_ref()
                .map(|snapshot| snapshot.providers.values.len())
                .unwrap_or(0);
            return Ok(receipt(&parsed.revision, provider_count, "unchanged"));
        }

        // 账号层配置用 provider-config 的 Account 模式解析器（不复制解析逻辑）：
        // 只接受 `access`（zhipu-account）与 `builtinModelIds`。
        let providers =
            parse_account_provider_config_map(&JsonValue::Object(parsed.providers), &[]).map_err(
                |error| {
                    ProviderConfigError::invalid_params(format!(
                        "provider/updateAccountConfig providers 不合法: {error:?}"
                    ))
                },
            )?;
        let provider_count = providers.values.len();
        state.account = Some(AccountSnapshot {
            based_on_mode_builtin_revision: parsed.based_on_mode_builtin_revision,
            providers,
            states: parsed.states,
        });
        state.account_revision = Some(parsed.revision.clone());
        Ok(receipt(&parsed.revision, provider_count, "received"))
    }

    /// 解析一次模型选择为可用端点 + 凭据 + 能力。
    ///
    /// 每次现读文件层（Personal 变更由壳侧 1s 轮询重交付账号快照，Personal 本身
    /// 由 Agent 自己读，现读即最新）；账号层取最近一次接受的快照。合并与 Personal
    /// 优先规则全部走 `provider-resolver` 公开 API，与壳侧 `AgentProviderSource`
    /// 的事实链一致。账号型 provider（`zhipu-account` 族）没有进程内 key：保持
    /// 既有口径，按缺 `access.apiKey` 显式报错（宿主钩子见
    /// [`Self::resolve_account_target`]）。
    pub fn resolve(
        &self,
        selection: &ModelSelection,
    ) -> Result<ResolvedProvider, ProviderConfigError> {
        match self.resolve_inner(selection)? {
            Resolution::ApiKey(resolved) => Ok(resolved),
            Resolution::Account(_) => Err(missing_field(selection, "access.apiKey")),
        }
    }

    /// 账号型 provider 的宿主钩子事实（Task 8 控制器裁决 4）。
    ///
    /// 只有账号型 provider（`access.type == "zhipu-account"`，`accountType`/`mode`
    /// 齐备）才返回 [`AccountRuntimeHeadersTarget`]；`api-key` provider 走
    /// [`Self::resolve`]，这里按同一「缺 `access.apiKey`」口径显式报错（不发起
    /// 反向请求）。`entitled` 缺失按 `false`（保守；宿主可自行拒绝）。
    pub fn resolve_account_target(
        &self,
        selection: &ModelSelection,
    ) -> Result<AccountRuntimeHeadersTarget, ProviderConfigError> {
        match self.resolve_inner(selection)? {
            Resolution::ApiKey(_) => Err(missing_field(selection, "access.apiKey")),
            Resolution::Account(target) => Ok(target),
        }
    }

    /// 宿主回 `requestAuth.apiKey` 后把账号型事实拼回可执行端点。
    ///
    /// 返回的 `api_format` 由适配器选择出口（[`ResolvedProvider::to_openai_chat_config`]
    /// / [`ResolvedProvider::to_anthropic_messages_config`] /
    /// [`ResolvedProvider::to_openai_responses_config`]）校验，本方法不做协议裁决。
    pub fn resolve_account_provider(
        &self,
        target: &AccountRuntimeHeadersTarget,
        api_key: String,
    ) -> Result<ResolvedProvider, ProviderConfigError> {
        Ok(ResolvedProvider {
            provider_id: target.provider_id.clone(),
            model_id: target.model_id.clone(),
            base_url: target.base_url.clone(),
            api_key,
            api_format: target.api_format,
            max_output_tokens: target.max_output_tokens,
            context_window: target.context_window,
            headers: target.headers.clone(),
        })
    }

    /// 三层合并的公共段：文件层现读 + 账号层快照 → resolver 输出。
    ///
    /// `resolve_inner`（端点解析）与 [`Self::provider_catalog`]（目录投影）共用，
    /// 保证两条读取路径看到同一份合并事实。
    fn merged_resolution(&self) -> Result<ProviderConfigResolution, ProviderConfigError> {
        let file_snapshot = self.read_file_snapshot()?;
        let account = self
            .state
            .lock()
            .expect("provider config state poisoned")
            .account
            .clone();
        let empty_providers = ProviderConfigMap::empty();
        let (account_providers, account_states) = match &account {
            Some(snapshot) => (&snapshot.providers, Some(&snapshot.states)),
            None => (&empty_providers, None),
        };
        let input = ProviderConfigResolverInput {
            mode_builtin_providers: &file_snapshot.mode_builtin_providers,
            mode_builtin_provider_templates: Some(&file_snapshot.mode_builtin_provider_templates),
            personal_providers: &file_snapshot.personal_providers,
            mode_builtin_model_rules: &file_snapshot.mode_builtin_model_rules,
            personal_models: &file_snapshot.personal_models,
            account_providers,
            account_states,
            personal_provider_order: Some(&file_snapshot.personal_provider_order),
        };
        Ok(provider_resolver::ProviderConfigResolver.resolve(&input))
    }

    /// 会话 provider 的模型目录（C2 T6：`settings.model.available` 的投影输入）。
    ///
    /// 只做合并与查找，不做端点/凭据校验（目录面与可执行面是两件事：目录里的
    /// 模型即使缺凭据也进快照，turn 才按 resolve 的显式错误暴露）。
    pub fn provider_catalog(
        &self,
        provider_id: &str,
    ) -> Result<ProviderCatalog, ProviderConfigError> {
        let resolution = self.merged_resolution()?;
        let resolved = resolution
            .resolved_providers
            .iter()
            .find(|provider| provider.provider_id == provider_id)
            .ok_or_else(|| ProviderConfigError::ProviderNotFound {
                provider_id: provider_id.to_owned(),
            })?;
        let models = resolved
            .models
            .iter()
            .map(|model| {
                let config = &model.config;
                let properties = config.properties.value();
                let option_specs = config.option_specs.value();
                ModelCatalogEntry {
                    model_id: model.model_id.clone(),
                    context_window: capability_u64(
                        properties
                            .and_then(|properties| properties.context_window.value())
                            .copied(),
                    ),
                    max_output_tokens: capability_u64(
                        option_specs
                            .and_then(|specs| specs.max_output_tokens.value())
                            .and_then(|limit| limit.max.value())
                            .copied(),
                    ),
                    reasoning_levels: option_specs
                        .and_then(|specs| specs.reasoning_level.value())
                        .and_then(|spec| spec.values.value().cloned())
                        .unwrap_or_default(),
                    input_format: properties
                        .and_then(|properties| properties.input_format.value())
                        .map(|format| ModelInputFormatFacts {
                            supports_text: format.supports_text.value().copied(),
                            supports_image: format.supports_image.value().copied(),
                            supports_video: format.supports_video.value().copied(),
                            supports_audio: format.supports_audio.value().copied(),
                            supports_pdf: format.supports_pdf.value().copied(),
                        }),
                    output_format: properties
                        .and_then(|properties| properties.output_format.value())
                        .map(|format| ModelOutputFormatFacts {
                            supports_text: format.supports_text.value().copied(),
                        }),
                }
            })
            .collect();
        Ok(ProviderCatalog {
            provider_id: provider_id.to_owned(),
            provider_label: resolved.provider_name.value().cloned(),
            models,
        })
    }

    /// 合并 + 端点事实的公共段；凭据来源分叉成 [`Resolution`]。
    fn resolve_inner(&self, selection: &ModelSelection) -> Result<Resolution, ProviderConfigError> {
        let resolution = self.merged_resolution()?;

        let resolved = resolution
            .resolved_providers
            .iter()
            .find(|provider| provider.provider_id == selection.provider_id)
            .ok_or_else(|| ProviderConfigError::ProviderNotFound {
                provider_id: selection.provider_id.clone(),
            })?;
        let model = resolved
            .models
            .iter()
            .find(|model| model.model_id == selection.model_id)
            .ok_or_else(|| ProviderConfigError::ModelNotFound {
                provider_id: selection.provider_id.clone(),
                model_id: selection.model_id.clone(),
            })?;
        let config = &resolved.config;

        // 1. apiFormat 先于端点/凭据：格式不支持时后者无意义。
        //    `api.type` 缺失同样显式报错（可执行 provider 在 Complete 校验下必有 type）。
        let api_format = match &config.api {
            Field::Value(api) => match api.api_type {
                Field::Value(ProviderApiType::OpenAiChatCompletions) => {
                    ApiFormat::OpenAiChatCompletions
                }
                Field::Value(ProviderApiType::AnthropicMessages) => ApiFormat::AnthropicMessages,
                Field::Value(ProviderApiType::OpenAiResponses) => ApiFormat::OpenAiResponses,
                _ => {
                    return Err(missing_field(selection, "api.type"));
                }
            },
            _ => return Err(missing_field(selection, "api.type")),
        };

        // 2. base URL（Personal 模式不校验 URL 形态，这里只挡缺失/空白）。
        let base_url = config
            .api
            .value()
            .and_then(|api| api.base_url.value())
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .ok_or_else(|| missing_field(selection, "api.baseUrl"))?;

        // 3. 模型能力（token 上限）：来自模型规则解析结果；没有规则 → None，不编数字。
        let context_window = capability_u64(
            model
                .config
                .properties
                .value()
                .and_then(|properties| properties.context_window.value())
                .copied(),
        );
        let max_output_tokens = capability_u64(
            model
                .config
                .option_specs
                .value()
                .and_then(|specs| specs.max_output_tokens.value())
                .and_then(|limit| limit.max.value())
                .copied(),
        );
        let headers = config
            .api
            .value()
            .and_then(|api| api.headers.value())
            .map(|headers| {
                headers
                    .iter()
                    .map(|(name, value)| (name.clone(), value.clone()))
                    .collect()
            })
            .unwrap_or_default();

        // 4. 凭据来源分叉：`api-key` 直接带 key；账号型（`zhipu-account` 族）没有
        //    进程内 key（OAuth→API Key 兑换归宿主），交 [`Resolution::Account`]
        //    由调用方决定「显式报错」还是「发起宿主钩子」。
        match config.access.value() {
            Some(ProviderAccess::ApiKey(access)) => {
                let api_key = access
                    .api_key
                    .value()
                    .map(|value| value.trim().to_owned())
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| missing_field(selection, "access.apiKey"))?;
                Ok(Resolution::ApiKey(ResolvedProvider {
                    provider_id: selection.provider_id.clone(),
                    model_id: selection.model_id.clone(),
                    base_url,
                    api_key,
                    api_format,
                    max_output_tokens,
                    context_window,
                    headers,
                }))
            }
            Some(ProviderAccess::ZhipuAccount(ZhipuAccountAccess {
                account_type,
                mode,
                entitled,
            })) => {
                let account_type = account_type
                    .value()
                    .ok_or_else(|| missing_field(selection, "access.accountType"))?;
                let mode = mode
                    .value()
                    .ok_or_else(|| missing_field(selection, "access.mode"))?;
                Ok(Resolution::Account(AccountRuntimeHeadersTarget {
                    provider_id: selection.provider_id.clone(),
                    model_id: selection.model_id.clone(),
                    base_url,
                    api_format,
                    max_output_tokens,
                    context_window,
                    headers,
                    account_access: ProviderAccountAccess {
                        access_type:
                            agent_protocol::provider_runtime_headers::ProviderRuntimeAccessType::ZhipuAccount,
                        account_type: match account_type {
                            provider_config::ZhipuAccountType::Zai => {
                                agent_protocol::provider_runtime_headers::ProviderRuntimeAccountType::Zai
                            }
                            provider_config::ZhipuAccountType::Bigmodel => {
                                agent_protocol::provider_runtime_headers::ProviderRuntimeAccountType::Bigmodel
                            }
                        },
                        mode: match mode {
                            provider_config::ZhipuAccountMode::StartPlan => {
                                agent_protocol::provider_runtime_headers::ProviderRuntimeAccountMode::StartPlan
                            }
                            provider_config::ZhipuAccountMode::IndividualCodingPlan => {
                                agent_protocol::provider_runtime_headers::ProviderRuntimeAccountMode::IndividualCodingPlan
                            }
                            provider_config::ZhipuAccountMode::TeamCodingPlan => {
                                agent_protocol::provider_runtime_headers::ProviderRuntimeAccountMode::TeamCodingPlan
                            }
                            provider_config::ZhipuAccountMode::OffPeak => {
                                agent_protocol::provider_runtime_headers::ProviderRuntimeAccountMode::OffPeak
                            }
                        },
                        entitled: entitled.value().copied().unwrap_or(false),
                    },
                }))
            }
            // access 缺失：与 `api-key` 缺 key 同一显式口径。
            None => Err(missing_field(selection, "access.apiKey")),
        }
    }

    fn read_file_snapshot(&self) -> Result<ProviderConfigSnapshot, ProviderConfigError> {
        if let Some(message) = &self.path_error {
            return Err(ProviderConfigError::ConfigUnavailable {
                message: message.clone(),
            });
        }
        let (Some(builtin), Some(personal)) = (&self.builtin_path, &self.personal_path) else {
            return Err(ProviderConfigError::ConfigUnavailable {
                message: format!(
                    "Provider 文件层不可用：缺少 {MODE_BUILTIN_PROVIDER_CONFIG_FILE_ENV} / {MODE_PERSONAL_PROVIDER_CONFIG_FILE_ENV}"
                ),
            });
        };
        read_snapshot(builtin, personal, None).map_err(|error| {
            ProviderConfigError::ConfigUnavailable {
                message: error.to_string(),
            }
        })
    }
}

fn missing_field(selection: &ModelSelection, field: &'static str) -> ProviderConfigError {
    ProviderConfigError::MissingEndpointField {
        provider_id: selection.provider_id.clone(),
        model_id: selection.model_id.clone(),
        field,
    }
}

/// token 上限：非负 i64 → u64；缺失或非法（负数）按 None 处理，不编默认值。
fn capability_u64(value: Option<i64>) -> Option<u64> {
    value.filter(|value| *value >= 0).map(|value| value as u64)
}

fn receipt(revision: &str, provider_count: usize, status: &str) -> Value {
    serde_json::json!({
        "receivedRevision": revision,
        "providerCount": provider_count,
        "status": status,
    })
}

/// 分派层错误映射：参数不合法 `-32602`；其余（配置/路径不可用、端点缺失、格式
/// 不支持）按内部错误 `-32603` 暴露，文案由 [`ProviderConfigError::Display`] 决定。
impl From<ProviderConfigError> for crate::server::ServerError {
    fn from(error: ProviderConfigError) -> Self {
        match &error {
            ProviderConfigError::InvalidParams { .. } => {
                crate::server::ServerError::invalid_params(error.to_string())
            }
            _ => crate::server::ServerError::internal(error.to_string()),
        }
    }
}

/// 文件内容指纹（长度 + `DefaultHasher`）。缺失/不可读时把错误 kind 计入，
/// 让「文件从不可读变为可读」也改变代际。哈希只用于进程内缓存键，不落库。
fn file_fingerprint(path: Option<&Path>) -> String {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    match path {
        Some(path) => {
            path.to_string_lossy().hash(&mut hasher);
            match std::fs::read(path) {
                Ok(bytes) => {
                    bytes.len().hash(&mut hasher);
                    bytes.hash(&mut hasher);
                }
                Err(error) => {
                    "missing".hash(&mut hasher);
                    format!("{:?}", error.kind()).hash(&mut hasher);
                }
            }
        }
        None => "unconfigured".hash(&mut hasher),
    }
    format!("{:016x}", hasher.finish())
}

#[cfg(test)]
mod attribution_header_tests {
    use super::*;

    fn resolved(base_url: &str) -> ResolvedProvider {
        ResolvedProvider {
            provider_id: "opencode".to_string(),
            model_id: "m".to_string(),
            base_url: base_url.to_string(),
            api_key: "k".to_string(),
            api_format: ApiFormat::AnthropicMessages,
            max_output_tokens: None,
            context_window: None,
            headers: Vec::new(),
        }
    }

    fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
        headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    #[test]
    fn opencode_go_base_url_matches_exact_host_and_path() {
        // 命中：官方域名 + 精确 path（大小写、尾斜杠归一）。
        for url in [
            "https://opencode.ai/zen/go/v1",
            "https://opencode.ai/zen/go/v1/",
            "https://OpenCode.ai/Zen/Go/v1",
            "https://api.opencode.ai/zen/go/v1",
        ] {
            assert!(is_opencode_go_base_url(url), "{url} 应命中");
        }
        // 不命中：Zen 付费模板、其它 path、其它域名、畸形。
        for url in [
            "https://opencode.ai/zen/v1",
            "https://opencode.ai/v1",
            "https://opencode.ai/zen/go",
            "https://example.com/zen/go/v1",
            "https://notopencode.ai/zen/go/v1",
            "opencode.ai/zen/go/v1",
            "",
        ] {
            assert!(!is_opencode_go_base_url(url), "{url} 不应命中");
        }
    }

    #[test]
    fn session_id_prefixes_are_stripped() {
        assert_eq!(strip_session_id_prefixes("sess_abc"), "abc");
        assert_eq!(strip_session_id_prefixes("subagent_agent_xyz"), "xyz");
        // 剥完为空时保留原值（否则会发出空 header）。
        assert_eq!(strip_session_id_prefixes("sess_"), "sess_");
        assert_eq!(strip_session_id_prefixes("plain"), "plain");
    }

    #[test]
    fn opencode_go_request_carries_both_session_headers() {
        let provider =
            resolved("https://opencode.ai/zen/go/v1").with_session_attribution_headers(Some("sess_abc"));
        // x-session-id 剥前缀；x-opencode-session 同值。
        assert_eq!(header(&provider.headers, "x-session-id"), Some("abc"));
        assert_eq!(
            header(&provider.headers, "x-opencode-session"),
            Some("abc"),
            "OpenCode Go 缺 x-opencode-session 会直接 400"
        );
    }

    #[test]
    fn non_opencode_provider_does_not_send_opencode_session() {
        let provider =
            resolved("https://api.anthropic.com").with_session_attribution_headers(Some("sess_abc"));
        assert_eq!(header(&provider.headers, "x-session-id"), Some("abc"));
        assert!(
            header(&provider.headers, "x-opencode-session").is_none(),
            "非 OpenCode 端点不应收到这个 header"
        );
    }

    #[test]
    fn zen_tier_does_not_get_the_opencode_header_yet() {
        // 与 Node runner 同口径：/zen/v1 不发。若上游也强制，需两侧一起改。
        let provider =
            resolved("https://opencode.ai/zen/v1").with_session_attribution_headers(Some("sess_abc"));
        assert!(header(&provider.headers, "x-opencode-session").is_none());
    }

    #[test]
    fn no_session_id_sends_neither_header() {
        let provider = resolved("https://opencode.ai/zen/go/v1").with_session_attribution_headers(None);
        assert!(provider.headers.is_empty(), "无 sessionId 时不应发明 header");
        // 空串与纯空白同样视为缺失。
        let blank =
            resolved("https://opencode.ai/zen/go/v1").with_session_attribution_headers(Some("   "));
        assert!(blank.headers.is_empty());
    }

    #[test]
    fn user_configured_stale_attribution_headers_are_replaced() {
        // 用户配置里若有同名头（旧值），必须被覆盖而不是并存成两条。
        let mut provider = resolved("https://opencode.ai/zen/go/v1");
        provider.headers = vec![
            ("x-session-id".to_string(), "stale".to_string()),
            ("x-opencode-session".to_string(), "stale".to_string()),
            ("x-custom".to_string(), "keep".to_string()),
        ];
        let next = provider.with_session_attribution_headers(Some("sess_fresh"));
        assert_eq!(header(&next.headers, "x-session-id"), Some("fresh"));
        assert_eq!(header(&next.headers, "x-opencode-session"), Some("fresh"));
        assert_eq!(header(&next.headers, "x-custom"), Some("keep"), "无关头保留");
        let session_count = next
            .headers
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case("x-session-id"))
            .count();
        assert_eq!(session_count, 1, "同名头只应有一条");
    }
}
