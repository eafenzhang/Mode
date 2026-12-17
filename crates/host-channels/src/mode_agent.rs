//! `mode-agent` 频道适配器（S2 第一批：会话只读组 + MCP 状态）。
//!
//! spec：`docs/specs/host-ownership-switch.md` §5 S2 与
//! `docs/specs/agent-method-coverage.json`。频道默认**不注册**：只有
//! `MODE_HOST_INPROCESS_CHANNELS` 显式包含 `mode-agent` 时才由壳接管。
//! 未迁移的方法一律返回 `unsupported_method`（决策 2 契约），不静默降级。
//!
//! 已知保真缺口（S2 硬门禁前必须补齐，见 spec §5 与覆盖矩阵）：
//! - `readSession` / `createSession` 的 Account Provider Config 预同步已接；
//!   `readSession.runtimePolicy` 已透传（`existing-only` 不拉起、不同步）；
//! - `createSession` 的 `sessionTraceId` 缓存与 `ModelSelection`→wire 的转换属服务层；
//! - `resumeSession` 的 `model` 不落 wire（协议 `SessionResumeParams` 无该字段，TS 同）；
//! - `disposeWorkspace` 的 v4 订阅/帧监听清理已接（2026-11-05）；等待中的
//!   provider-ready continuation 与 CUA 轮次跟踪仍属服务层；
//! - `listMcpServerStatuses` 的 `unrecognized_keys` 兼容重试已接（2026-11-05），
//!   `mode: status` 被拒时返回稳定错误码 `MODE_AGENT_MCP_STATUS_MODE_UNSUPPORTED`；
//! - 已接：getStorageStartupState/getWorkspaceRuntimeIdentity/syncAppRuntimePreferences/
//!   closeSession/grantWorkspaceHookTrust/resolveSuggestedPluginReference/
//!   getSkillReferenceCatalog/readWorkspacePresentation/disposeAll；
//! - 未接：automation 十方法（按决策 4 由 Renderer 分别调用两个 owner）；
//!   provider/account 两个网络方法按决策 2 保持显式 unsupported；
//! - sendConversationCommandV4 已接：信封严格校验 + Plan 预检 + TTFT 剥离 +
//!   sendText denylist；已知缺口：createSession 的 offPeak/dynamicWorkflow 灰度 flag、
//!   sendText 的 browserAmbientContext、createSession 的 provider 预同步
//!   （见 `docs/specs/session-write-group.md` §2r）；
//! - 已接事件面：onAgentRuntimeRestarted、onDynamicPluginOperationProgress、
//!   onDynamicSessionRuntimePreferencesRequest + respondSessionRuntimePreferences
//!   （ReplyHandle 延迟应答）、process 遥测四类、onDynamicConversationTelemetryFact、
//!   onDynamicCuaPermissionObservation、onDynamicLocalTtftFacts（空事件）与
//!   hasActiveCuaOperationTurn；setConnectionFlowStateV4 也已接（连接身份注入
//!   rust-inprocess）；
//! - workflows 六方法已接（global 载体简化为「首个本地活跃 runtime → 管理面
//!   workspace」，TS 的 reusable/stale 清理与 cancelPluginOperation（无 workspace、
//!   需按 operationId 路由到持有 runtime）未接）；
//! - plugins 已覆盖 list/overview/describe/setEnabled/install/uninstall/update/
//!   configure/validate/referenceCatalog/restoreBuiltin/resetConfig/marketplace
//!   增删改与 suggested 引用解析；cancelPluginOperation 未接；
//! - `sendPrompt` 的 `unrecognized_keys` 兼容重试已接（facade 层）；
//!   仍缺少 browserAmbientContext 的 executor 收集（TS 缺省时主动采集）；
//! - v4 conversation 帧已接：subscribeConversationV4/unsubscribeConversationV4 +
//!   onDynamicConversationFrame 事件（帧按 workspaceKey fan-out，归属键替换旧订阅；
//!   连接身份按宿主内部直调默认 rust-inprocess/desktop-continuous）；sessions-index
//!   帧同样已接（subscribeSessionsIndexV4/unsubscribe + onDynamicSessionsIndexFrame）；
//!   workspace-config 帧也已接（subscribeWorkspaceConfigV4/unsubscribe +
//!   onDynamicWorkspaceConfigFrame）；resync / rowsRange 与 v4 只读 query 族
//!   （hello/initialize、plans、workflowRuns/Events/Artifacts/ArtifactData/
//!   ArtifactRead/Workspace/NodeResult）均已接线；attachments（begin/chunk/
//!   commit/abort/read/previewSource + conversationAttachmentRead/Stat）、
//!   conversationFileChanges/FileRewindPreview、backgroundBashOutput、
//!   queryConversationCommandsV4、getAppUsageStats/getTaskTokenUsage、
//!   collectLocalRuntimeChildProcesses 也已接线；onDynamicPluginOperationProgress
//!   订阅数据面已接（按 operationId 过滤）；
//! - 事件订阅已桥 `session.event`/`snapshot` 与 onDynamicStorageStartupState
//!   （generation 取订阅时快照，进程换代后 watch 结束即停止推送）；：TS 聚合的 `state.updated` /
//!   `permission.request` / `userInput.*` 来自通知与反向请求，尚未接线；订阅建立失败
//!   不做 TS 的指数退避重试；`eventCoalescing`（后台摘要合并）未实现。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use model_selection::ModelSelection;
use agent_process::{
    external_runtime_preferences_handler, AgentControlClient, AgentWorkspaceTarget,
    AppRuntimePreferences, ControlError, GrantTrustResult, ListSessionsOptions,
    PendingSessionRuntimePreferences, RuntimeIdentity, RuntimePolicy, RuntimePreferencesResolution,
    StorageStartupSnapshot,
};
use agent_protocol::mcp::{McpListMode, McpListResult};
use agent_protocol::message::{MessageModel, MessageWithParts};
use agent_protocol::plugin::{
    PluginDeliveryKind, PluginScope, PluginsConfigureResult, PluginsDescribeResult,
    PluginsInstallResult, PluginsListResult, PluginsMarketplaceMutationResult,
    PluginsOverviewResult, PluginsReferenceCatalogResult, PluginsResolveSuggestedReferenceResult,
    PluginsRestoreBuiltinResult, PluginsSetEnabledResult, PluginsUninstallResult,
    PluginsValidateResult,
};
use agent_protocol::session::{SessionSendParams, SessionSendResult, WorkspaceRef};
use agent_protocol::session_create::McpServer;
use agent_protocol::session_debug::SessionDebugSnapshot;
use agent_protocol::session_event::SessionEvent;
use agent_protocol::session_read::{SessionInfo, SessionMode, SessionSubagentsResult};
use agent_protocol::session_send::{
    BotDeliveryTarget, BrowserAmbientContext, ModelExecution, OffPeakRunType,
};
use agent_protocol::session_write::{
    SessionCompactResult, SessionGoalAction, SessionGoalResult, SessionPersistence,
    SessionResumeParams, SessionSetModeParams, SessionSetModelParams, SessionSetThoughtLevelParams,
};
use agent_protocol::skills::SkillsReferenceCatalogResult;
use agent_protocol::snapshot::{DeliveryKind, SessionStateSnapshot};
use agent_protocol::v4::{
    CommandKey, CommandType, CommandsQueryParams, ConversationCommandEnvelope,
};
use agent_protocol::v4_queries::{
    AppUsageRange, AttachmentBeginParams, AttachmentChunkParams, AttachmentPreviewChunked,
    AttachmentPreviewSourceKind, AttachmentPreviewSourceParams, AttachmentReadParams,
    AttachmentTerminalParams, BackgroundBashOutputParams, ConversationAttachmentReadParams,
    ConversationAttachmentStatParams, ConversationResyncParams, ConversationRowTarget,
    ConnectionFlowParams, ConnectionFlowState, ConversationUsageParams,
    FileChangesParams, FileRewindPreviewParams, PlansParams, ResyncBase, RowsRangeParams,
    WorkflowRunArtifactDataParams, WorkflowRunArtifactReadParams, WorkflowRunArtifactsParams,
    UsageStatsParams, WorkflowRunEventsParams, WorkflowRunNodeResultParams,
    WorkflowRunWorkspaceParams, WorkflowRunsQueryParams,
};
use agent_protocol::v4_transport::{SubscribeBase, V4ClientMode};
use agent_protocol::workflow::{
    SavedWorkflowMeta, SavedWorkflowScope, WorkflowsDeleteResult, WorkflowsGetResult,
    WorkflowsListResult, WorkflowsMoveResult, WorkflowsRunsResult, WorkflowsUpdateMetaResult,
};
use agent_protocol::conversation_telemetry::ConversationTelemetryFact;
use agent_protocol::cua_permission::CuaPermissionObservation;
use agent_protocol::process_telemetry::{
    McpResourceSample, McpTelemetryEvent, ProcessResourceSample, ToolExecResource,
};
use agent_protocol::workspace::WorkspacePresentation;
use rpc_host::{BoxFuture, CancellationToken, ChannelError, ServerChannel};
use rpc_wire::Value;
use serde::Deserialize;

use agent_process::{CreateSessionOptions, build_host_hello, validate_client_hello};

use crate::params::first_arg_object;

pub const MODE_AGENT_CHANNEL: &str = "mode-agent";

/// TS `MODE_DYNAMIC_WORKFLOW_MODE_ENV`：本地覆盖优先级最高；远端灰度源未迁，
/// 缺省/非法值 fail-closed（与 TS `DEFAULT_DYNAMIC_WORKFLOW_MODE` 一致）。
pub const DYNAMIC_WORKFLOW_MODE_ENV: &str = "MODE_DYNAMIC_WORKFLOW_MODE";

/// `normalizeDynamicWorkflowMode` + `isDynamicWorkflowModeEnabled` 的等价实现。
pub fn dynamic_workflow_enabled(mode: Option<&str>) -> bool {
    matches!(
        mode.map(str::trim),
        Some("onDemand") | Some("alwaysOn")
    )
}

fn dynamic_workflow_enabled_from_process() -> bool {
    dynamic_workflow_enabled(std::env::var(DYNAMIC_WORKFLOW_MODE_ENV).ok().as_deref())
}

/// 决策 2 契约：Rust 侧未实现的方法返回该错误码（host-ownership-switch §6 决策 2）。
pub const UNSUPPORTED_METHOD_CODE: &str = "unsupported_method";

/// 旧 Agent 不支持 MCP status-only 时的稳定错误码（跨 RPC 保留，供 UI 停止轮询）。
pub const MCP_STATUS_MODE_UNSUPPORTED_CODE: &str = "MODE_AGENT_MCP_STATUS_MODE_UNSUPPORTED";

/// 事件名（TS IModeAgentService.onDynamicSessionEvent）。
pub const SESSION_EVENT_LISTEN: &str = "onDynamicSessionEvent";

/// 事件名（TS `IModeAgentService.onDynamicProcessResourceSample`）。
pub const PROCESS_RESOURCE_SAMPLE_LISTEN: &str = "onDynamicProcessResourceSample";

/// 事件名（TS `IModeAgentService.onDynamicMcpTelemetry`）。
pub const MCP_TELEMETRY_LISTEN: &str = "onDynamicMcpTelemetry";

/// 事件名（TS `IModeAgentService.onDynamicMcpResourceSamples`）。
pub const MCP_RESOURCE_SAMPLES_LISTEN: &str = "onDynamicMcpResourceSamples";

/// 事件名（TS `IModeAgentService.onDynamicToolExecResource`）。
pub const TOOL_EXEC_RESOURCE_LISTEN: &str = "onDynamicToolExecResource";

/// 事件名（TS `IModeAgentService.onDynamicCuaPermissionObservation`）。
pub const CUA_PERMISSION_OBSERVATION_LISTEN: &str = "onDynamicCuaPermissionObservation";

/// 事件名（TS `IModeAgentService.onDynamicConversationTelemetryFact`）。
pub const CONVERSATION_TELEMETRY_FACT_LISTEN: &str = "onDynamicConversationTelemetryFact";

/// 事件名（TS `IModeAgentService.onDynamicLocalTtftFacts`；审计版恒为空事件）。
pub const LOCAL_TTFT_FACTS_LISTEN: &str = "onDynamicLocalTtftFacts";

/// 事件名（TS `IModeAgentService.onDynamicSessionRuntimePreferencesRequest`）。
pub const SESSION_RUNTIME_PREFERENCES_LISTEN: &str = "onDynamicSessionRuntimePreferencesRequest";

/// 事件名（TS `IModeAgentService.onAgentRuntimeRestarted`）。
pub const AGENT_RUNTIME_RESTARTED_LISTEN: &str = "onAgentRuntimeRestarted";

/// 事件名（TS `IModeAgentService.onDynamicPluginOperationProgress`）。
pub const PLUGIN_OPERATION_PROGRESS_LISTEN: &str = "onDynamicPluginOperationProgress";

/// 事件名（TS `IModeAgentService.onDynamicStorageStartupState`）。
pub const STORAGE_STARTUP_LISTEN: &str = "onDynamicStorageStartupState";

pub struct ModeAgentChannel {
    control: Arc<AgentControlClient>,
    /// 工作流 global scope 的管理面载体（dataRoot/.mode/plugin-workspace，宿主注入）。
    management_workspace: std::path::PathBuf,
    /// v4 conversation 帧监听者（workspaceKey -> 回调表）。
    frame_listeners: Arc<Mutex<HashMap<String, Vec<rpc_host::EventCallback>>>>,
    /// v4 sessions-index 帧监听者（workspaceKey -> 回调表）。
    sessions_index_listeners: Arc<Mutex<HashMap<String, Vec<rpc_host::EventCallback>>>>,
    /// v4 workspace-config 帧监听者（workspaceKey -> 回调表）。
    workspace_config_listeners: Arc<Mutex<HashMap<String, Vec<rpc_host::EventCallback>>>>,
    /// 活跃订阅（subscriptionId -> route）与归属键索引。
    routes: Arc<Mutex<HashMap<String, V4Route>>>,
    route_owners: Arc<Mutex<HashMap<String, String>>>,
    /// 外部权威运行时偏好请求：pending 回复句柄与监听器。
    runtime_preferences_pending: Arc<PendingSessionRuntimePreferences>,
    runtime_preferences_listeners: Arc<Mutex<Vec<rpc_host::EventCallback>>>,
    runtime_preferences_handler_installed: Arc<Mutex<bool>>,
    /// Agent 反向审批请求（`interaction/requestPermission` /
    /// `interaction/requestUserInput`）的待回执表。
    ///
    /// 唯一所有者：本频道。agent 侧发请求后阻塞等待；renderer 的
    /// `resolveInteraction` 命令在这里取走回执。缺了它，协议层回 `-32601`
    /// 而 agent 把错误应答一律当 deny —— 用户看不到弹窗、工具调用直接被拒。
    pending_interactions: Arc<crate::mode_agent_interactions::PendingInteractions>,
}

impl ModeAgentChannel {
    /// 构造频道。
    ///
    /// `pending_interactions` 必须由装配方**共享**传入，不能在这里 `new()`：
    /// `plugin-management` 与 `mode-agent` 两个频道共用同一条 `AgentControlClient`，
    /// 各自建表会让「审批请求落在谁的请求处理器上」与「哪个频道处理
    /// `resolveInteraction`」分属两张表——回执永远查不到条目，工具静默不执行
    /// （真机缺陷，见 agent-c4-contract.md §5.9g）。
    pub fn new(
        control: Arc<AgentControlClient>,
        management_workspace: std::path::PathBuf,
        pending_interactions: Arc<crate::mode_agent_interactions::PendingInteractions>,
    ) -> Self {
        // 审批 handler 只在**首次**装配时注册（`register_handler_once` 用原子位去重）。
        //
        // 为什么必须去重：`push_request_handler` 是链式的，前一个返回 `Deferred`
        // 就短路；两个实例各注册一次虽然插的是同一张表，但会让「哪个 handler
        // 先处理」依赖构造顺序。只注册一次，语义与顺序无关。
        if pending_interactions.register_handler_once() {
            let pending_for_handler = Arc::clone(&pending_interactions);
            control.push_request_handler(
                crate::mode_agent_interactions::interaction_request_handler(
                    pending_for_handler,
                    |_payload| false,
                ),
            );
        }
        Self {
            control,
            management_workspace,
            frame_listeners: Arc::new(Mutex::new(HashMap::new())),
            sessions_index_listeners: Arc::new(Mutex::new(HashMap::new())),
            workspace_config_listeners: Arc::new(Mutex::new(HashMap::new())),
            routes: Arc::new(Mutex::new(HashMap::new())),
            route_owners: Arc::new(Mutex::new(HashMap::new())),
            runtime_preferences_pending: PendingSessionRuntimePreferences::new(),
            runtime_preferences_listeners: Arc::new(Mutex::new(Vec::new())),
            runtime_preferences_handler_installed: Arc::new(Mutex::new(false)),
            pending_interactions,
        }
    }

}

/// 兑现 `resolveInteraction` 对应的等待中反向请求（同步，无 await）。
///
/// 单独成自由函数的原因：命令处理是 `async` 大闭包，若在闭包里经由 `&self`
/// 借用会被要求 `'static`；传 `Arc` 进去只借用局部变量，与闭包捕获一致。
/// 这里只做内存操作，不触碰任何 IO。
fn settle_pending_interaction(
    pending: &crate::mode_agent_interactions::PendingInteractions,
    envelope: &ConversationCommandEnvelope,
) {
    let Some(session_id) = envelope.session_id.0.as_deref() else {
        // `sessionId` 是 required-nullable：缺失时无法与 pending 配对，
        // 交给原转发（agent 按 noop 应答）。
        return;
    };
    let Some(interaction_id) = crate::mode_agent_interactions::interaction_id_of(&envelope.payload)
    else {
        return;
    };
    if let Some(entry) = pending.take_entry(session_id, &interaction_id) {
        // 答复按**原始请求**翻译（§5.9f）：UI 只送 optionId，agent 要
        // PermissionResponse；不翻译会让审批通过后工具静默不执行。
        entry.reply.respond(agent_process::RequestReply::Result(
            crate::mode_agent_interactions::interaction_answer_with_request(
                &envelope.payload,
                &entry.request,
            ),
        ));
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkspaceParams {
    workspace_path: String,
    #[serde(default)]
    workspace_identity: Option<String>,
    #[serde(default)]
    remote_session_id: Option<String>,
}

impl WorkspaceParams {
    fn target(&self) -> AgentWorkspaceTarget {
        let mut target = AgentWorkspaceTarget::new(self.workspace_path.clone());
        if let Some(identity) = &self.workspace_identity {
            target = target.with_identity(identity.clone());
        }
        if let Some(remote_session) = &self.remote_session_id {
            target = target.with_remote_session(remote_session.clone());
        }
        target
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListSessionsParams {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    #[serde(default)]
    session_ids: Option<Vec<String>>,
    #[serde(default)]
    runtime_policy: Option<String>,
    #[serde(default)]
    include_archived: Option<bool>,
    #[serde(default)]
    limit: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReadSessionParams {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    session_id: String,
    #[serde(default)]
    delivery_kind: Option<String>,
    #[serde(default)]
    message_limit: Option<u64>,
    #[serde(default)]
    after_seq: Option<u64>,
    /// 被动索引/观察者用 `existing-only`；缺省 `start-if-needed`。
    #[serde(default)]
    runtime_policy: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TestModelConnectivityParams {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    selection: ModelSelection,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReadSessionMessagesParams {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    session_id: String,
    #[serde(default)]
    after_message_id: Option<String>,
    #[serde(default)]
    limit: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReadSessionEventsParams {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    session_id: String,
    #[serde(default)]
    after_seq: Option<u64>,
    #[serde(default)]
    limit: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListSessionSubagentsParams {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    session_id: String,
    #[serde(default)]
    ended_cursor: Option<String>,
    #[serde(default)]
    ended_limit: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionTargetParams {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    session_id: String,
}

fn parse_params<T: serde::de::DeserializeOwned>(
    command: &str,
    arg: Value,
) -> Result<T, ChannelError> {
    let object = first_arg_object(&arg)?;
    serde_json::from_value(serde_json::Value::Object(object))
        .map_err(|error| ChannelError::error(format!("invalid {command} request: {error}")))
}

fn policy_from(value: Option<&str>) -> Result<RuntimePolicy, ChannelError> {
    match value {
        None | Some("start-if-needed") => Ok(RuntimePolicy::StartIfNeeded),
        Some("existing-only") => Ok(RuntimePolicy::ExistingOnly),
        Some(other) => Err(ChannelError::error(format!(
            "invalid runtimePolicy: {other}"
        ))),
    }
}

fn delivery_from(value: Option<&str>) -> Result<Option<DeliveryKind>, ChannelError> {
    match value {
        None => Ok(None),
        Some("desktop-continuous") => Ok(Some(DeliveryKind::DesktopContinuous)),
        Some("web-remote-replayable") => Ok(Some(DeliveryKind::WebRemoteReplayable)),
        Some(other) => Err(ChannelError::error(format!(
            "invalid deliveryKind: {other}"
        ))),
    }
}

fn control_error(error: ControlError) -> ChannelError {
    ChannelError::error(error.to_string())
}

/// 需要跨 RPC 保留稳定 code 的控制面错误；其余走通用映射。
fn control_error_with_codes(error: ControlError) -> ChannelError {
    match error {
        ControlError::McpStatusModeUnsupported => ChannelError::error(error.to_string())
            .with_extra("code", Value::Str(MCP_STATUS_MODE_UNSUPPORTED_CODE.into())),
        other => control_error(other),
    }
}

fn json_text(json: serde_json::Value) -> Value {
    Value::Json(json.to_string())
}

/// v4 subscribe 的响应必须是 **`{ ack: … }`**，不能是裸 ack。
///
/// 三个 subscribe（conversation / sessions-index / workspace-config）的 TS 契约都用
/// `z.object({ ack: subscribeAckSchema }).strict()` 校验，调用方按 `result.ack.subscriptionId`
/// 取值。早先这里直接回 `to_value(&subscription.ack)`，于是渲染层拿到 `{subscriptionId:…}`
/// 后解出 `result.ack === undefined`，报
/// `Cannot read properties of undefined (reading 'subscriptionId')`——
/// 任务列表与对话面板都会因此整块失败。包装只在这一处做，避免三份拷贝再次漂移。
fn subscribe_ack_text(ack: &impl serde::Serialize) -> serde_json::Value {
    let ack = serde_json::to_value(ack).unwrap_or_default();
    serde_json::json!({ "ack": ack })
}

fn json_value<T: serde::Serialize>(value: &T) -> Result<Value, ChannelError> {
    serde_json::to_value(value)
        .map(|json| Value::Json(json.to_string()))
        .map_err(|error| ChannelError::error(format!("serialize result failed: {error}")))
}

/// `disposeWorkspace` 的宿主侧清理：先停掉该 workspace 的 v4 帧泵与监听者，
/// 避免 runtime 关闭过程中继续向 renderer 推帧；`dispose_workspace` 再回收进程。
/// `disposeAll`：停掉全部 v4 帧泵并清空监听者。
fn clear_all_subscriptions(
    routes: &Mutex<HashMap<String, V4Route>>,
    route_owners: &Mutex<HashMap<String, String>>,
    frame_listeners: &Mutex<HashMap<String, Vec<rpc_host::EventCallback>>>,
    sessions_index_listeners: &Mutex<HashMap<String, Vec<rpc_host::EventCallback>>>,
    workspace_config_listeners: &Mutex<HashMap<String, Vec<rpc_host::EventCallback>>>,
) {
    for (_, route) in routes.lock().unwrap().drain() {
        route
            .stop
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
    route_owners.lock().unwrap().clear();
    frame_listeners.lock().unwrap().clear();
    sessions_index_listeners.lock().unwrap().clear();
    workspace_config_listeners.lock().unwrap().clear();
}

fn clear_workspace_subscriptions(
    workspace_key: &str,
    routes: &Mutex<HashMap<String, V4Route>>,
    route_owners: &Mutex<HashMap<String, String>>,
    frame_listeners: &Mutex<HashMap<String, Vec<rpc_host::EventCallback>>>,
    sessions_index_listeners: &Mutex<HashMap<String, Vec<rpc_host::EventCallback>>>,
    workspace_config_listeners: &Mutex<HashMap<String, Vec<rpc_host::EventCallback>>>,
) {
    let subscription_ids: Vec<String> = routes
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, route)| route.workspace_key == workspace_key)
        .map(|(subscription_id, _)| subscription_id.clone())
        .collect();
    for subscription_id in subscription_ids {
        if let Some(route) = routes.lock().unwrap().remove(&subscription_id) {
            route
                .stop
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let owner_prefix = format!("{workspace_key}\u{0}");
    route_owners
        .lock()
        .unwrap()
        .retain(|owner, _| !owner.starts_with(&owner_prefix));
    frame_listeners.lock().unwrap().remove(workspace_key);
    sessions_index_listeners
        .lock()
        .unwrap()
        .remove(workspace_key);
    workspace_config_listeners
        .lock()
        .unwrap()
        .remove(workspace_key);
}

/// 未迁移方法：显式 `unsupported_method`（带回滚指引），不做静默降级。
fn unsupported(command: &str) -> ChannelError {
    ChannelError::error(format!(
        "mode-agent method {command} 依赖真实模型/网络或尚未迁移；当前频道由 Rust 所有，\
         如需使用请把它从 MODE_HOST_INPROCESS_CHANNELS 移除以回滚到 Node Host"
    ))
    .with_extra("code", Value::Str(UNSUPPORTED_METHOD_CODE.into()))
}

impl ServerChannel for ModeAgentChannel {
    fn call(
        &self,
        _ctx: String,
        command: String,
        arg: Value,
        _cancel: CancellationToken,
    ) -> BoxFuture<Result<Value, ChannelError>> {
        let control = Arc::clone(&self.control);
        let management_workspace = self.management_workspace.clone();
        let frame_listeners_handle = Arc::clone(&self.frame_listeners);
        let sessions_index_listeners_handle = Arc::clone(&self.sessions_index_listeners);
        let workspace_config_listeners_handle = Arc::clone(&self.workspace_config_listeners);
        let routes_handle = Arc::clone(&self.routes);
        let route_owners_handle = Arc::clone(&self.route_owners);
        let runtime_preferences_pending = Arc::clone(&self.runtime_preferences_pending);
        let pending_interactions = Arc::clone(&self.pending_interactions);
        Box::pin(async move {
            match command.as_str() {
                "listSessions" => {
                    let params: ListSessionsParams = parse_params("listSessions", arg)?;
                    let policy = policy_from(params.runtime_policy.as_deref())?;
                    let sessions: Vec<SessionInfo> = control
                        .list_sessions(
                            &params.workspace.target(),
                            ListSessionsOptions {
                                include_archived: params.include_archived.unwrap_or(false),
                                limit: params.limit,
                                session_ids: params.session_ids,
                                runtime_policy: policy,
                            },
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&sessions)
                }
                "readSession" => {
                    let params: ReadSessionParams = parse_params("readSession", arg)?;
                    let policy = policy_from(params.runtime_policy.as_deref())?;
                    let target = params.workspace.target();
                    // TS 只有非 existing-only 的普通读取才同步 Account Config。
                    if policy == RuntimePolicy::StartIfNeeded {
                        control
                            .ensure_provider_config(&target)
                            .await
                            .map_err(control_error)?;
                    }
                    let snapshot: SessionStateSnapshot = control
                        .read_session_with_policy(
                            &target,
                            &params.session_id,
                            delivery_from(params.delivery_kind.as_deref())?,
                            params.message_limit,
                            params.after_seq,
                            policy,
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&snapshot)
                }
                "readSessionMessages" => {
                    let params: ReadSessionMessagesParams =
                        parse_params("readSessionMessages", arg)?;
                    let messages: Vec<MessageWithParts> = control
                        .read_session_messages(
                            &params.workspace.target(),
                            &params.session_id,
                            params.after_message_id.as_deref(),
                            params.limit,
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&messages)
                }
                "testModelConnectivity" => {
                    let params: TestModelConnectivityParams =
                        parse_params("testModelConnectivity", arg)?;
                    control
                        .test_model_connectivity(&params.workspace.target(), &params.selection)
                        .await
                        .map_err(control_error)?;
                    json_value(&serde_json::json!({ "success": true }))
                }
                "readSessionEvents" => {
                    let params: ReadSessionEventsParams = parse_params("readSessionEvents", arg)?;
                    let events: Vec<SessionEvent> = control
                        .read_session_events(
                            &params.workspace.target(),
                            &params.session_id,
                            params.after_seq,
                            params.limit,
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&events)
                }
                "listSessionSubagents" => {
                    let params: ListSessionSubagentsParams =
                        parse_params("listSessionSubagents", arg)?;
                    let result: SessionSubagentsResult = control
                        .list_session_subagents(
                            &params.workspace.target(),
                            &params.session_id,
                            params.ended_cursor.as_deref(),
                            params.ended_limit,
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "readSessionDebug" => {
                    let params: SessionTargetParams = parse_params("readSessionDebug", arg)?;
                    let snapshot: SessionDebugSnapshot = control
                        .read_session_debug(&params.workspace.target(), &params.session_id)
                        .await
                        .map_err(control_error)?;
                    json_value(&snapshot)
                }
                "listMcpServerStatuses" => {
                    let params: ListMcpParams = parse_params("listMcpServerStatuses", arg)?;
                    let result: McpListResult = control
                        .list_mcp_server_statuses_compat(
                            &params.workspace.target(),
                            agent_process::ListMcpServersOptions {
                                mcp_servers: params.mcp_servers,
                                mode: params.mode,
                            },
                        )
                        .await
                        .map_err(control_error_with_codes)?;
                    json_value(&result)
                }
                "initialize" => {
                    let params: WorkspaceParams = parse_params("initialize", arg)?;
                    let result = control.initialize(&params.target()).await;
                    // AgentInitializeResult 没有 Serialize（内部只读快照）：按 TS
                    // ModeAgentInitializeResult 的 camelCase 形状逐字段输出。
                    Ok(json_text(serde_json::json!({
                        "available": result.available,
                        "workspaceKey": result.workspace_key,
                        "protocolName": result.protocol_name,
                        "protocolVersion": result.protocol_version,
                        "transportKind": result.transport_kind,
                        "reason": result.reason,
                        "reasonCode": result.reason_code,
                    })))
                }
                "prepareStorage" => {
                    let params: WorkspaceParams = parse_params("prepareStorage", arg)?;
                    control
                        .prepare_storage(&params.target())
                        .await
                        .map_err(ChannelError::error)?;
                    Ok(Value::Undefined)
                }
                "disposeWorkspace" => {
                    let params: WorkspaceParams = parse_params("disposeWorkspace", arg)?;
                    let target = params.target();
                    // 先停本 workspace 的订阅/监听，再回收进程；等待中的 provider-ready
                    // continuation 与 CUA 轮次跟踪仍属服务层（spec 已知保真缺口）。
                    clear_workspace_subscriptions(
                        &target.workspace_key(),
                        &routes_handle,
                        &route_owners_handle,
                        &frame_listeners_handle,
                        &sessions_index_listeners_handle,
                        &workspace_config_listeners_handle,
                    );
                    control.dispose_workspace(&target, DISPOSE_GRACE).await;
                    Ok(Value::Undefined)
                }
                "createSession" => {
                    let params: CreateSessionParams = parse_params("createSession", arg)?;
                    let target = params.workspace.target();
                    // 与 TS 的 session_create 同步点一致：先交付最新 Account Config。
                    control
                        .ensure_provider_config(&target)
                        .await
                        .map_err(control_error)?;
                    let mut options = params.options();
                    options.dynamic_workflow_enabled =
                        dynamic_workflow_enabled_from_process();
                    let snapshot: SessionStateSnapshot = control
                        .create_session(&target, options)
                        .await
                        .map_err(control_error)?;
                    json_value(&snapshot)
                }
                "resumeSession" => {
                    let params: ResumeSessionParams = parse_params("resumeSession", arg)?;
                    let target = params.workspace.target();
                    control
                        .ensure_provider_config(&target)
                        .await
                        .map_err(control_error)?;
                    let resume = params.into_wire(&target);
                    let snapshot: SessionStateSnapshot = control
                        .resume_session(&target, resume)
                        .await
                        .map_err(control_error)?;
                    json_value(&snapshot)
                }
                "setModel" => {
                    let params: SetModelParams = parse_params("setModel", arg)?;
                    let snapshot: SessionStateSnapshot = control
                        .set_session_model(
                            &params.workspace.target(),
                            &params.session_id,
                            &params.model,
                            params.expected_revision,
                            params.persist_as_workspace_last_used,
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&snapshot)
                }
                "setThoughtLevel" => {
                    let params: SetThoughtLevelParams = parse_params("setThoughtLevel", arg)?;
                    let snapshot: SessionStateSnapshot = control
                        .set_session_thought_level(
                            &params.workspace.target(),
                            &params.session_id,
                            params.thought_level.as_deref(),
                            params.expected_revision,
                            params.persist_as_workspace_last_used,
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&snapshot)
                }
                "setMode" => {
                    let params: SetModeParams = parse_params("setMode", arg)?;
                    let snapshot: SessionStateSnapshot = control
                        .set_session_mode(
                            &params.workspace.target(),
                            &params.session_id,
                            params.mode,
                            params.expected_revision,
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&snapshot)
                }
                "sendPrompt" => {
                    let params: SendPromptParams = parse_params("sendPrompt", arg)?;
                    let target = params.workspace.target();
                    let result: SessionSendResult = control
                        .send_prompt(&target, params.into_wire())
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "compactSession" => {
                    let params: CompactParams = parse_params("compactSession", arg)?;
                    let result: SessionCompactResult = control
                        .compact_session(
                            &params.workspace.target(),
                            agent_protocol::session_write::SessionCompactParams {
                                session_id: params.session_id,
                                input_id: params.input_id,
                                instructions: params.instructions,
                                expected_revision: params.expected_revision,
                            },
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "goalSession" => {
                    let params: GoalParams = parse_params("goalSession", arg)?;
                    let result: SessionGoalResult = control
                        .goal_session(
                            &params.workspace.target(),
                            agent_protocol::session_write::SessionGoalParams {
                                session_id: params.session_id,
                                input_id: params.input_id,
                                action: params.action,
                                objective: params.objective,
                                expected_revision: params.expected_revision,
                            },
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "listPlugins" => {
                    let params: PluginViewParams = parse_params("listPlugins", arg)?;
                    let result: PluginsListResult = control
                        .list_plugins(&params.workspace.target(), params.config_scope)
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "getPluginsOverview" => {
                    let params: PluginViewParams = parse_params("getPluginsOverview", arg)?;
                    let result: PluginsOverviewResult = control
                        .get_plugins_overview(&params.workspace.target(), params.config_scope)
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "describePlugin" => {
                    let params: DescribePluginParams = parse_params("describePlugin", arg)?;
                    let result: PluginsDescribeResult = control
                        .describe_plugin(
                            &params.workspace.target(),
                            &params.marketplace,
                            &params.plugin_name,
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "setPluginEnabled" => {
                    let params: SetPluginEnabledParams = parse_params("setPluginEnabled", arg)?;
                    let result: PluginsSetEnabledResult = control
                        .set_plugin_enabled(
                            &params.workspace.target(),
                            &params.plugin_id,
                            params.enabled,
                            params.operation_id.as_deref(),
                            params.scope,
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "installPlugin" => {
                    let params: InstallPluginParams = parse_params("installPlugin", arg)?;
                    let result: PluginsInstallResult = control
                        .install_plugin(
                            &params.workspace.target(),
                            &params.plugin_name,
                            &params.marketplace,
                            params.scope,
                            params.dry_run,
                            params.operation_id.as_deref(),
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "uninstallPlugin" => {
                    let params: UninstallPluginParams = parse_params("uninstallPlugin", arg)?;
                    let result: PluginsUninstallResult = control
                        .uninstall_plugin(
                            &params.workspace.target(),
                            params.plugin_id.as_deref(),
                            params.plugin_name.as_deref(),
                            params.marketplace.as_deref(),
                            params.remove_cache,
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "updatePlugin" => {
                    let params: UpdatePluginParams = parse_params("updatePlugin", arg)?;
                    let result: PluginsInstallResult = control
                        .update_plugin(
                            &params.workspace.target(),
                            params.plugin_id.as_deref(),
                            params.marketplace.as_deref(),
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "configurePlugin" => {
                    let params: ConfigurePluginParams = parse_params("configurePlugin", arg)?;
                    let result: PluginsConfigureResult = control
                        .configure_plugin(
                            &params.workspace.target(),
                            &params.plugin_id,
                            params.options,
                            params.clear_option_keys,
                            params.scope,
                            params.dry_run,
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "validatePlugin" => {
                    let params: ValidatePluginParams = parse_params("validatePlugin", arg)?;
                    let result: PluginsValidateResult = control
                        .validate_plugin(
                            &params.workspace.target(),
                            params.plugin_name.as_deref(),
                            params.marketplace.as_deref(),
                            params.source.as_deref(),
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "getPluginReferenceCatalog" => {
                    let params: PluginReferenceCatalogParams =
                        parse_params("getPluginReferenceCatalog", arg)?;
                    let result: PluginsReferenceCatalogResult = control
                        .plugin_reference_catalog(
                            &params.workspace.target(),
                            params.session_id.as_deref(),
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "addPluginMarketplace" => {
                    let params: AddMarketplaceParams = parse_params("addPluginMarketplace", arg)?;
                    let result: PluginsMarketplaceMutationResult = control
                        .add_plugin_marketplace(
                            &params.workspace.target(),
                            &params.source,
                            params.dry_run,
                            params.operation_id.as_deref(),
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "removePluginMarketplace" => {
                    let params: RemoveMarketplaceParams =
                        parse_params("removePluginMarketplace", arg)?;
                    let result: PluginsMarketplaceMutationResult = control
                        .remove_plugin_marketplace(&params.workspace.target(), &params.marketplace)
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "updatePluginMarketplace" => {
                    let params: UpdateMarketplaceParams =
                        parse_params("updatePluginMarketplace", arg)?;
                    let result: PluginsMarketplaceMutationResult = control
                        .update_plugin_marketplace(
                            &params.workspace.target(),
                            params.marketplace.as_deref(),
                            params.operation_id.as_deref(),
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "restoreBuiltinPlugin" => {
                    let params: RestoreBuiltinParams = parse_params("restoreBuiltinPlugin", arg)?;
                    let result: PluginsRestoreBuiltinResult = control
                        .restore_builtin_plugin(&params.workspace.target(), &params.plugin_id)
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "resetPluginConfig" => {
                    let params: ResetPluginConfigParams = parse_params("resetPluginConfig", arg)?;
                    let result: PluginsConfigureResult = control
                        .reset_plugin_config(
                            &params.workspace.target(),
                            &params.plugin_id,
                            params.scope,
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "listSavedWorkflows" => {
                    let params: WorkflowTargetParams = parse_params("listSavedWorkflows", arg)?;
                    let target = self_carrier_target(&control, &management_workspace, &params);
                    let result: WorkflowsListResult = control
                        .list_saved_workflows(&target, params.scope)
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "getSavedWorkflow" => {
                    let params: WorkflowNameParams = parse_params("getSavedWorkflow", arg)?;
                    let target =
                        self_carrier_target(&control, &management_workspace, &params.target);
                    let result: WorkflowsGetResult = control
                        .get_saved_workflow(&target, &params.name, params.target.scope)
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "listSavedWorkflowRuns" => {
                    let params: WorkflowRunsParams = parse_params("listSavedWorkflowRuns", arg)?;
                    let target =
                        self_carrier_target(&control, &management_workspace, &params.target);
                    let result: WorkflowsRunsResult = control
                        .list_saved_workflow_runs(
                            &target,
                            params.name.as_deref(),
                            params.limit,
                            params.target.scope,
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "updateSavedWorkflowMeta" => {
                    let params: WorkflowUpdateMetaParams =
                        parse_params("updateSavedWorkflowMeta", arg)?;
                    let target =
                        self_carrier_target(&control, &management_workspace, &params.target);
                    let result: WorkflowsUpdateMetaResult = control
                        .update_saved_workflow_meta(
                            &target,
                            &params.name,
                            params.meta,
                            params.target.scope,
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "deleteSavedWorkflow" => {
                    let params: WorkflowNameParams = parse_params("deleteSavedWorkflow", arg)?;
                    let target =
                        self_carrier_target(&control, &management_workspace, &params.target);
                    let result: WorkflowsDeleteResult = control
                        .delete_saved_workflow(&target, &params.name, params.target.scope)
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "moveSavedWorkflow" => {
                    let params: MoveWorkflowParams = parse_params("moveSavedWorkflow", arg)?;
                    let result: WorkflowsMoveResult = control
                        .move_saved_workflow(&params.workspace.target(), &params.name)
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "getStorageStartupState" => {
                    let params: WorkspaceParams = parse_params("getStorageStartupState", arg)?;
                    let snapshot: Option<StorageStartupSnapshot> =
                        control.storage_startup_state(&params.target());
                    match snapshot {
                        Some(snapshot) => json_value(&snapshot),
                        None => Ok(Value::Json("null".to_string())),
                    }
                }
                "getWorkspaceRuntimeIdentity" => {
                    let params: WorkspaceParams = parse_params("getWorkspaceRuntimeIdentity", arg)?;
                    let identity: Option<RuntimeIdentity> =
                        control.runtime_identity(&params.target());
                    match identity {
                        Some(identity) => json_value(&identity),
                        // TS 在无 runtime 时抛同文案。
                        None => Err(ChannelError::error(
                            "Mode agent runtime identity is unavailable.",
                        )),
                    }
                }
                "syncAppRuntimePreferences" => {
                    let params: AppPreferencesParams =
                        parse_params("syncAppRuntimePreferences", arg)?;
                    control
                        .sync_app_runtime_preferences(AppRuntimePreferences {
                            ask_user_question_auto_resolution_enabled: params
                                .ask_user_question_auto_resolution_enabled,
                            model_io_full_retention_enabled: params.model_io_full_retention_enabled,
                        })
                        .await
                        .map_err(control_error)?;
                    Ok(Value::Undefined)
                }
                "closeSession" => {
                    let params: CloseSessionParams = parse_params("closeSession", arg)?;
                    let closed = control
                        .close_session(
                            &params.workspace.target(),
                            &params.session_id,
                            params.expected_persistence,
                        )
                        .await
                        .map_err(control_error)?;
                    Ok(json_text(serde_json::json!(closed)))
                }
                "grantWorkspaceHookTrust" => {
                    let params: GrantHookTrustParams =
                        parse_params("grantWorkspaceHookTrust", arg)?;
                    let result: GrantTrustResult = control
                        .grant_workspace_hook_trust(
                            &params.workspace.target(),
                            &params.bundle_digest,
                            &params.hook_declaration_digest,
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "resolveSuggestedPluginReference" => {
                    let params: ResolveSuggestedParams =
                        parse_params("resolveSuggestedPluginReference", arg)?;
                    let result: PluginsResolveSuggestedReferenceResult = control
                        .resolve_suggested_plugin_reference(
                            &params.workspace.target(),
                            &params.stable_id,
                            &params.operation_id,
                            params.client_mode,
                            params.delivery_kind,
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "getSkillReferenceCatalog" => {
                    let params: PluginReferenceCatalogParams =
                        parse_params("getSkillReferenceCatalog", arg)?;
                    let result: SkillsReferenceCatalogResult = control
                        .skill_reference_catalog(
                            &params.workspace.target(),
                            params.session_id.as_deref(),
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "readWorkspacePresentation" => {
                    let params: WorkspaceParams = parse_params("readWorkspacePresentation", arg)?;
                    let target = params.target();
                    control
                        .ensure_provider_config(&target)
                        .await
                        .map_err(control_error)?;
                    let result: WorkspacePresentation = control
                        .read_workspace_presentation(&target)
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "disposeAll" => {
                    clear_all_subscriptions(
                        &routes_handle,
                        &route_owners_handle,
                        &frame_listeners_handle,
                        &sessions_index_listeners_handle,
                        &workspace_config_listeners_handle,
                    );
                    control.dispose_all(DISPOSE_GRACE).await;
                    Ok(Value::Undefined)
                }
                "subscribeConversationV4" => {
                    let params: SubscribeV4Params = parse_params("subscribeConversationV4", arg)?;
                    let target = params.workspace.target();
                    let workspace_key = target.workspace_key();
                    let session_id = params.session_id;
                    let topic = format!("conversation/{session_id}");
                    let base = params.base.map(|base| SubscribeBase {
                        log_epoch: base.log_epoch,
                        seq: base.seq,
                    });
                    let visibility = visibility_from(params.visibility.as_deref())?;
                    // TS conversation_subscribe 的顺序屏障：订阅首帧前先交付 Account Config。
                    control
                        .ensure_provider_config(&target)
                        .await
                        .map_err(control_error)?;
                    // 归属键相同的旧订阅先停掉（TS 的 ownership 替换语义）。
                    let owner_key =
                        format!("{workspace_key}\u{0}{topic}\u{0}{V4_LOCAL_CONNECTION_ID}");
                    if let Some(old_id) = route_owners_handle.lock().unwrap().remove(&owner_key) {
                        if let Some(old) = routes_handle.lock().unwrap().remove(&old_id) {
                            old.stop.store(true, std::sync::atomic::Ordering::SeqCst);
                        }
                    }
                    let listeners = Arc::clone(&frame_listeners_handle);
                    let routes = Arc::clone(&routes_handle);
                    let route_owners = Arc::clone(&route_owners_handle);
                    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
                    let control2 = Arc::clone(&control);
                    let stop_flag = Arc::clone(&stop);
                    let owner_for_pump = owner_key.clone();
                    let workspace_for_pump = workspace_key.clone();
                    let topic_for_pump = topic.clone();
                    let (ack_tx, ack_rx) =
                        tokio::sync::oneshot::channel::<Result<serde_json::Value, String>>();
                    // 订阅与帧泵自带 current-thread runtime：ChannelServer 的调用上下文
                    // 不保证已有 tokio 运行时。
                    std::thread::spawn(move || {
                        let runtime = match tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                        {
                            Ok(runtime) => runtime,
                            Err(error) => {
                                let _ = ack_tx.send(Err(error.to_string()));
                                return;
                            }
                        };
                        runtime.block_on(async move {
                            let mut subscription = match control2
                                .subscribe_conversation_frames(
                                    &target,
                                    &session_id,
                                    V4_LOCAL_CONNECTION_ID,
                                    V4ClientMode::DesktopContinuous,
                                    base,
                                    visibility,
                                )
                                .await
                            {
                                Ok(subscription) => subscription,
                                Err(error) => {
                                    let _ = ack_tx.send(Err(error.to_string()));
                                    return;
                                }
                            };
                            let subscription_id = subscription.ack.subscription_id.clone();
                            routes.lock().unwrap().insert(
                                subscription_id.clone(),
                                V4Route {
                                    workspace_key: workspace_for_pump.clone(),
                                    topic: topic_for_pump.clone(),
                                    subscription_id: subscription_id.clone(),
                                    connection_id: V4_LOCAL_CONNECTION_ID.to_string(),
                                    stop: Arc::clone(&stop_flag),
                                },
                            );
                            route_owners
                                .lock()
                                .unwrap()
                                .insert(owner_for_pump.clone(), subscription_id.clone());
                            // 契约要求 `{ ack: … }`；裸 ack 会让 TS 侧 `result.ack` 为 undefined。
                            let ack = subscribe_ack_text(&subscription.ack);
                            let _ = ack_tx.send(Ok(ack));
                            loop {
                                tokio::select! {
                                    _ = tokio::time::sleep(std::time::Duration::from_millis(50)) => {
                                        if stop_flag.load(std::sync::atomic::Ordering::SeqCst) {
                                            break;
                                        }
                                    }
                                    frame = subscription.recv() => match frame {
                                        Some(frame) => {
                                            let Ok(text) = serde_json::to_string(&frame) else {
                                                continue;
                                            };
                                            let callbacks = listeners
                                                .lock()
                                                .unwrap()
                                                .get(&workspace_for_pump)
                                                .cloned()
                                                .unwrap_or_default();
                                            for callback in callbacks {
                                                callback(Value::Json(text.clone()));
                                            }
                                        }
                                        None => break,
                                    },
                                }
                            }
                            routes.lock().unwrap().remove(&subscription_id);
                            route_owners.lock().unwrap().remove(&owner_for_pump);
                        });
                    });
                    match ack_rx.await {
                        Ok(Ok(json)) => Ok(json_text(json)),
                        Ok(Err(message)) => Err(ChannelError::error(message)),
                        Err(_) => Err(ChannelError::error("subscribeConversationV4 aborted")),
                    }
                }
                "unsubscribeConversationV4" => {
                    let params: UnsubscribeV4Params =
                        parse_params("unsubscribeConversationV4", arg)?;
                    let target = params.workspace.target();
                    let workspace_key = target.workspace_key();
                    let route = routes_handle
                        .lock()
                        .unwrap()
                        .remove(&params.subscription_id)
                        .filter(|route| route.workspace_key == workspace_key);
                    if let Some(route) = route {
                        route.stop.store(true, std::sync::atomic::Ordering::SeqCst);
                        route_owners_handle.lock().unwrap().remove(&format!(
                            "{}\u{0}{}\u{0}{}",
                            route.workspace_key, route.topic, route.connection_id
                        ));
                        control
                            .unsubscribe_conversation_frames(
                                &target,
                                &route.topic,
                                &route.subscription_id,
                                &route.connection_id,
                            )
                            .await
                            .map_err(control_error)?;
                    }
                    Ok(Value::Undefined)
                }
                "subscribeSessionsIndexV4" => {
                    let params: SubscribeIndexParams =
                        parse_params("subscribeSessionsIndexV4", arg)?;
                    let target = params.workspace.target();
                    let workspace_key = target.workspace_key();
                    let topic = format!("sessions-index/{workspace_key}");
                    let base = params.base.map(|base| SubscribeBase {
                        log_epoch: base.log_epoch,
                        seq: base.seq,
                    });
                    let visibility = visibility_from(params.visibility.as_deref())?;
                    let owner_key =
                        format!("{workspace_key}\u{0}{topic}\u{0}{V4_LOCAL_CONNECTION_ID}");
                    if let Some(old_id) = route_owners_handle.lock().unwrap().remove(&owner_key) {
                        if let Some(old) = routes_handle.lock().unwrap().remove(&old_id) {
                            old.stop.store(true, std::sync::atomic::Ordering::SeqCst);
                        }
                    }
                    let listeners = Arc::clone(&sessions_index_listeners_handle);
                    let routes = Arc::clone(&routes_handle);
                    let route_owners = Arc::clone(&route_owners_handle);
                    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
                    let control2 = Arc::clone(&control);
                    let stop_flag = Arc::clone(&stop);
                    let owner_for_pump = owner_key.clone();
                    let workspace_for_pump = workspace_key.clone();
                    let (ack_tx, ack_rx) =
                        tokio::sync::oneshot::channel::<Result<serde_json::Value, String>>();
                    std::thread::spawn(move || {
                        let runtime = match tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                        {
                            Ok(runtime) => runtime,
                            Err(error) => {
                                let _ = ack_tx.send(Err(error.to_string()));
                                return;
                            }
                        };
                        runtime.block_on(async move {
                            let mut subscription = match control2
                                .subscribe_sessions_index_frames(&target, base, visibility)
                                .await
                            {
                                Ok(subscription) => subscription,
                                Err(error) => {
                                    let _ = ack_tx.send(Err(error.to_string()));
                                    return;
                                }
                            };
                            let subscription_id = subscription.ack.subscription_id.clone();
                            routes.lock().unwrap().insert(
                                subscription_id.clone(),
                                V4Route {
                                    workspace_key: workspace_for_pump.clone(),
                                    topic: format!("sessions-index/{}", workspace_for_pump),
                                    subscription_id: subscription_id.clone(),
                                    connection_id: V4_LOCAL_CONNECTION_ID.to_string(),
                                    stop: Arc::clone(&stop_flag),
                                },
                            );
                            route_owners
                                .lock()
                                .unwrap()
                                .insert(owner_for_pump.clone(), subscription_id.clone());
                            // 契约要求 `{ ack: … }`；裸 ack 会让 TS 侧 `result.ack` 为 undefined。
                            let ack = subscribe_ack_text(&subscription.ack);
                            let _ = ack_tx.send(Ok(ack));
                            loop {
                                tokio::select! {
                                    _ = tokio::time::sleep(std::time::Duration::from_millis(50)) => {
                                        if stop_flag.load(std::sync::atomic::Ordering::SeqCst) {
                                            break;
                                        }
                                    }
                                    frame = subscription.recv() => match frame {
                                        Some(frame) => {
                                            let Ok(text) = serde_json::to_string(&frame) else {
                                                continue;
                                            };
                                            let callbacks = listeners
                                                .lock()
                                                .unwrap()
                                                .get(&workspace_for_pump)
                                                .cloned()
                                                .unwrap_or_default();
                                            for callback in callbacks {
                                                callback(Value::Json(text.clone()));
                                            }
                                        }
                                        None => break,
                                    },
                                }
                            }
                            routes.lock().unwrap().remove(&subscription_id);
                            route_owners.lock().unwrap().remove(&owner_for_pump);
                        });
                    });
                    match ack_rx.await {
                        Ok(Ok(json)) => Ok(json_text(json)),
                        Ok(Err(message)) => Err(ChannelError::error(message)),
                        Err(_) => Err(ChannelError::error("subscribeSessionsIndexV4 aborted")),
                    }
                }
                "unsubscribeSessionsIndexV4" => {
                    let params: UnsubscribeV4Params =
                        parse_params("unsubscribeSessionsIndexV4", arg)?;
                    let target = params.workspace.target();
                    let workspace_key = target.workspace_key();
                    let route = routes_handle
                        .lock()
                        .unwrap()
                        .remove(&params.subscription_id)
                        .filter(|route| {
                            route.workspace_key == workspace_key
                                && route.topic.starts_with("sessions-index/")
                        });
                    if let Some(route) = route {
                        route.stop.store(true, std::sync::atomic::Ordering::SeqCst);
                        route_owners_handle.lock().unwrap().remove(&format!(
                            "{}\u{0}{}\u{0}{}",
                            route.workspace_key, route.topic, route.connection_id
                        ));
                        control
                            .unsubscribe_conversation_frames(
                                &target,
                                &route.topic,
                                &route.subscription_id,
                                &route.connection_id,
                            )
                            .await
                            .map_err(control_error)?;
                    }
                    Ok(Value::Undefined)
                }
                "subscribeWorkspaceConfigV4" => {
                    let params: SubscribeIndexParams =
                        parse_params("subscribeWorkspaceConfigV4", arg)?;
                    let target = params.workspace.target();
                    let workspace_key = target.workspace_key();
                    let topic = format!("workspace-config/{workspace_key}");
                    let base = params.base.map(|base| SubscribeBase {
                        log_epoch: base.log_epoch,
                        seq: base.seq,
                    });
                    let visibility = visibility_from(params.visibility.as_deref())?;
                    let owner_key =
                        format!("{workspace_key}\u{0}{topic}\u{0}{V4_LOCAL_CONNECTION_ID}");
                    if let Some(old_id) = route_owners_handle.lock().unwrap().remove(&owner_key) {
                        if let Some(old) = routes_handle.lock().unwrap().remove(&old_id) {
                            old.stop.store(true, std::sync::atomic::Ordering::SeqCst);
                        }
                    }
                    let listeners = Arc::clone(&workspace_config_listeners_handle);
                    let routes = Arc::clone(&routes_handle);
                    let route_owners = Arc::clone(&route_owners_handle);
                    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
                    let control2 = Arc::clone(&control);
                    let stop_flag = Arc::clone(&stop);
                    let owner_for_pump = owner_key.clone();
                    let workspace_for_pump = workspace_key.clone();
                    let topic_for_pump = topic.clone();
                    let (ack_tx, ack_rx) =
                        tokio::sync::oneshot::channel::<Result<serde_json::Value, String>>();
                    std::thread::spawn(move || {
                        let runtime = match tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                        {
                            Ok(runtime) => runtime,
                            Err(error) => {
                                let _ = ack_tx.send(Err(error.to_string()));
                                return;
                            }
                        };
                        runtime.block_on(async move {
                            let mut subscription = match control2
                                .subscribe_workspace_config_frames(&target, base, visibility)
                                .await
                            {
                                Ok(subscription) => subscription,
                                Err(error) => {
                                    let _ = ack_tx.send(Err(error.to_string()));
                                    return;
                                }
                            };
                            let subscription_id = subscription.ack.subscription_id.clone();
                            routes.lock().unwrap().insert(
                                subscription_id.clone(),
                                V4Route {
                                    workspace_key: workspace_for_pump.clone(),
                                    topic: topic_for_pump.clone(),
                                    subscription_id: subscription_id.clone(),
                                    connection_id: V4_LOCAL_CONNECTION_ID.to_string(),
                                    stop: Arc::clone(&stop_flag),
                                },
                            );
                            route_owners
                                .lock()
                                .unwrap()
                                .insert(owner_for_pump.clone(), subscription_id.clone());
                            // 契约要求 `{ ack: … }`；裸 ack 会让 TS 侧 `result.ack` 为 undefined。
                            let ack = subscribe_ack_text(&subscription.ack);
                            let _ = ack_tx.send(Ok(ack));
                            loop {
                                tokio::select! {
                                    _ = tokio::time::sleep(std::time::Duration::from_millis(50)) => {
                                        if stop_flag.load(std::sync::atomic::Ordering::SeqCst) {
                                            break;
                                        }
                                    }
                                    frame = subscription.recv() => match frame {
                                        Some(frame) => {
                                            let Ok(text) = serde_json::to_string(&frame) else {
                                                continue;
                                            };
                                            let callbacks = listeners
                                                .lock()
                                                .unwrap()
                                                .get(&workspace_for_pump)
                                                .cloned()
                                                .unwrap_or_default();
                                            for callback in callbacks {
                                                callback(Value::Json(text.clone()));
                                            }
                                        }
                                        None => break,
                                    },
                                }
                            }
                            routes.lock().unwrap().remove(&subscription_id);
                            route_owners.lock().unwrap().remove(&owner_for_pump);
                        });
                    });
                    match ack_rx.await {
                        Ok(Ok(json)) => Ok(json_text(json)),
                        Ok(Err(message)) => Err(ChannelError::error(message)),
                        Err(_) => Err(ChannelError::error("subscribeWorkspaceConfigV4 aborted")),
                    }
                }
                "unsubscribeWorkspaceConfigV4" => {
                    let params: UnsubscribeV4Params =
                        parse_params("unsubscribeWorkspaceConfigV4", arg)?;
                    let target = params.workspace.target();
                    let workspace_key = target.workspace_key();
                    let route = routes_handle
                        .lock()
                        .unwrap()
                        .remove(&params.subscription_id)
                        .filter(|route| {
                            route.workspace_key == workspace_key
                                && route.topic.starts_with("workspace-config/")
                        });
                    if let Some(route) = route {
                        route.stop.store(true, std::sync::atomic::Ordering::SeqCst);
                        route_owners_handle.lock().unwrap().remove(&format!(
                            "{}\u{0}{}\u{0}{}",
                            route.workspace_key, route.topic, route.connection_id
                        ));
                        control
                            .unsubscribe_conversation_frames(
                                &target,
                                &route.topic,
                                &route.subscription_id,
                                &route.connection_id,
                            )
                            .await
                            .map_err(control_error)?;
                    }
                    Ok(Value::Undefined)
                }
                "resyncConversationV4" => {
                    let params: ResyncV4Params = parse_params("resyncConversationV4", arg)?;
                    resync_route(
                        &control,
                        &params.workspace.target(),
                        params,
                        "conversation/",
                        &routes_handle,
                    )
                    .await
                }
                "resyncSessionsIndexV4" => {
                    let params: ResyncV4Params = parse_params("resyncSessionsIndexV4", arg)?;
                    resync_route(
                        &control,
                        &params.workspace.target(),
                        params,
                        "sessions-index/",
                        &routes_handle,
                    )
                    .await
                }
                "resyncWorkspaceConfigV4" => {
                    let params: ResyncV4Params = parse_params("resyncWorkspaceConfigV4", arg)?;
                    resync_route(
                        &control,
                        &params.workspace.target(),
                        params,
                        "workspace-config/",
                        &routes_handle,
                    )
                    .await
                }
                "conversationRowsRangeV4" => {
                    let params: RowsRangeV4Params = parse_params("conversationRowsRangeV4", arg)?;
                    let policy = policy_from(params.runtime_policy.as_deref())?;
                    let result: agent_protocol::v4_queries::RowsRangeResult = control
                        .conversation_rows_range_v4(
                            &params.workspace.target(),
                            RowsRangeParams {
                                session_id: params.session_id,
                                // Host 注入可信 clientMode；renderer 调用不带。
                                client_mode: Some(V4ClientMode::DesktopContinuous),
                                before_row_id: params.before_row_id,
                                limit: params.limit,
                            },
                            policy,
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "helloConversationV4" => json_value(&build_host_hello(V4_LOCAL_CONNECTION_ID)),
                "initializeConversationV4" => {
                    let object = first_arg_object(&arg)?;
                    validate_client_hello(&serde_json::Value::Object(object))
                        .map_err(control_error)?;
                    Ok(Value::Undefined)
                }
                "conversationPlansV4" => {
                    let params: SessionV4Params = parse_params("conversationPlansV4", arg)?;
                    let policy = policy_from(params.runtime_policy.as_deref())?;
                    let result = control
                        .conversation_plans_v4(
                            &params.workspace.target(),
                            PlansParams {
                                session_id: params.session_id,
                            },
                            policy,
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "conversationWorkflowRunEventsV4" => {
                    let params: WorkflowRunEventsV4Params =
                        parse_params("conversationWorkflowRunEventsV4", arg)?;
                    let policy = policy_from(params.runtime_policy.as_deref())?;
                    let result = control
                        .conversation_workflow_run_events_v4(
                            &params.workspace.target(),
                            WorkflowRunEventsParams {
                                session_id: params.session_id,
                                run_id: params.run_id,
                                after_sequence: params.after_sequence,
                                limit: params.limit,
                            },
                            policy,
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "conversationWorkflowRunsV4" => {
                    let params: WorkflowRunsV4Params =
                        parse_params("conversationWorkflowRunsV4", arg)?;
                    let policy = policy_from(params.runtime_policy.as_deref())?;
                    let result = control
                        .conversation_workflow_runs_v4(
                            &params.workspace.target(),
                            WorkflowRunsQueryParams {
                                session_id: params.session_id,
                                limit: params.limit,
                            },
                            policy,
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "conversationWorkflowRunArtifactsV4" => {
                    let params: WorkflowRunV4Params =
                        parse_params("conversationWorkflowRunArtifactsV4", arg)?;
                    let policy = policy_from(params.runtime_policy.as_deref())?;
                    let result = control
                        .conversation_workflow_run_artifacts_v4(
                            &params.workspace.target(),
                            WorkflowRunArtifactsParams {
                                session_id: params.session_id,
                                run_id: params.run_id,
                            },
                            policy,
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "conversationWorkflowRunArtifactDataV4" => {
                    let params: WorkflowRunArtifactDataV4Params =
                        parse_params("conversationWorkflowRunArtifactDataV4", arg)?;
                    let policy = policy_from(params.runtime_policy.as_deref())?;
                    let result = control
                        .conversation_workflow_run_artifact_data_v4(
                            &params.workspace.target(),
                            WorkflowRunArtifactDataParams {
                                session_id: params.session_id,
                                run_id: params.run_id,
                                artifact_id: params.artifact_id,
                                after_sequence: params.after_sequence,
                                limit: params.limit,
                            },
                            policy,
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "conversationWorkflowRunArtifactReadV4" => {
                    let params: WorkflowRunArtifactReadV4Params =
                        parse_params("conversationWorkflowRunArtifactReadV4", arg)?;
                    let policy = policy_from(params.runtime_policy.as_deref())?;
                    let result = control
                        .conversation_workflow_run_artifact_read_v4(
                            &params.workspace.target(),
                            WorkflowRunArtifactReadParams {
                                session_id: params.session_id,
                                run_id: params.run_id,
                                artifact_id: params.artifact_id,
                                version: params.version,
                                offset: params.offset,
                                limit: params.limit,
                            },
                            policy,
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "conversationWorkflowRunWorkspaceV4" => {
                    let params: WorkflowRunV4Params =
                        parse_params("conversationWorkflowRunWorkspaceV4", arg)?;
                    let policy = policy_from(params.runtime_policy.as_deref())?;
                    let result = control
                        .conversation_workflow_run_workspace_v4(
                            &params.workspace.target(),
                            WorkflowRunWorkspaceParams {
                                session_id: params.session_id,
                                run_id: params.run_id,
                            },
                            policy,
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "conversationWorkflowRunNodeResultV4" => {
                    let params: WorkflowRunNodeResultV4Params =
                        parse_params("conversationWorkflowRunNodeResultV4", arg)?;
                    let policy = policy_from(params.runtime_policy.as_deref())?;
                    let result = control
                        .conversation_workflow_run_node_result_v4(
                            &params.workspace.target(),
                            WorkflowRunNodeResultParams {
                                session_id: params.session_id,
                                run_id: params.run_id,
                                site_id: params.site_id,
                                ordinal: params.ordinal,
                                max_bytes: params.max_bytes,
                            },
                            policy,
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "backgroundBashOutputV4" => {
                    let params: BackgroundBashOutputV4Params =
                        parse_params("backgroundBashOutputV4", arg)?;
                    let result = control
                        .background_bash_output_v4(
                            &params.workspace.target(),
                            BackgroundBashOutputParams {
                                session_id: params.session_id,
                                work_id: params.work_id,
                            },
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "conversationFileChangesV4" => {
                    let params: FileChangesV4Params =
                        parse_params("conversationFileChangesV4", arg)?;
                    let policy = policy_from(params.runtime_policy.as_deref())?;
                    let result = control
                        .conversation_file_changes_v4(
                            &params.workspace.target(),
                            FileChangesParams {
                                session_id: params.session_id,
                                target: params.target,
                                base_revision: params.base_revision,
                                base_log_epoch: params.base_log_epoch,
                            },
                            policy,
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "conversationFileRewindPreviewV4" => {
                    let params: FileChangesV4Params =
                        parse_params("conversationFileRewindPreviewV4", arg)?;
                    let policy = policy_from(params.runtime_policy.as_deref())?;
                    let result = control
                        .conversation_file_rewind_preview_v4(
                            &params.workspace.target(),
                            FileRewindPreviewParams {
                                session_id: params.session_id,
                                target: params.target,
                                base_revision: params.base_revision,
                                base_log_epoch: params.base_log_epoch,
                            },
                            policy,
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "attachmentBeginV4" => {
                    let params: AttachmentBeginV4Params =
                        parse_params("attachmentBeginV4", arg)?;
                    let result = control
                        .attachment_begin_v4(
                            &params.workspace.target(),
                            AttachmentBeginParams {
                                // 连接身份由宿主注入，调用方不能伪造。
                                connection_id: V4_LOCAL_CONNECTION_ID.to_string(),
                                upload_id: params.upload_id,
                                session_id: params.session_id,
                                file_name: params.file_name,
                                mime: params.mime,
                                total_bytes: params.total_bytes,
                                total_chunks: params.total_chunks,
                                checksum: params.checksum,
                            },
                            RuntimePolicy::StartIfNeeded,
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "attachmentChunkV4" => {
                    let params: AttachmentChunkV4Params =
                        parse_params("attachmentChunkV4", arg)?;
                    let result = control
                        .attachment_chunk_v4(
                            &params.workspace.target(),
                            AttachmentChunkParams {
                                connection_id: V4_LOCAL_CONNECTION_ID.to_string(),
                                upload_id: params.upload_id,
                                session_id: params.session_id,
                                chunk_index: params.chunk_index,
                                data_base64: params.data_base64,
                            },
                            RuntimePolicy::StartIfNeeded,
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "attachmentCommitV4" => {
                    let params: AttachmentTerminalV4Params =
                        parse_params("attachmentCommitV4", arg)?;
                    let result = control
                        .attachment_commit_v4(
                            &params.workspace.target(),
                            AttachmentTerminalParams {
                                connection_id: V4_LOCAL_CONNECTION_ID.to_string(),
                                upload_id: params.upload_id,
                                session_id: params.session_id,
                            },
                            RuntimePolicy::StartIfNeeded,
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "attachmentAbortV4" => {
                    let params: AttachmentTerminalV4Params =
                        parse_params("attachmentAbortV4", arg)?;
                    control
                        .attachment_abort_v4(
                            &params.workspace.target(),
                            AttachmentTerminalParams {
                                connection_id: V4_LOCAL_CONNECTION_ID.to_string(),
                                upload_id: params.upload_id,
                                session_id: params.session_id,
                            },
                            RuntimePolicy::StartIfNeeded,
                        )
                        .await
                        .map_err(control_error)?;
                    Ok(Value::Undefined)
                }
                "attachmentReadV4" => {
                    let params: AttachmentReadV4Params = parse_params("attachmentReadV4", arg)?;
                    let policy = policy_from(params.runtime_policy.as_deref())?;
                    let result = control
                        .attachment_read_v4(
                            &params.workspace.target(),
                            AttachmentReadParams {
                                session_id: params.session_id,
                                attachment_ref: params.attachment_ref,
                                target: params.target,
                                attachment_index: params.attachment_index,
                                offset: params.offset,
                                limit: params.limit,
                            },
                            policy,
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "attachmentPreviewSourceV4" => {
                    let params: AttachmentPreviewSourceV4Params =
                        parse_params("attachmentPreviewSourceV4", arg)?;
                    // 远端/Web 走分段下载；只有本地 desktop-continuous 才取本地播放源。
                    if params.workspace.remote_session_id.is_some() {
                        return json_value(&AttachmentPreviewChunked {
                            kind: AttachmentPreviewSourceKind::Chunked,
                        });
                    }
                    let policy = policy_from(params.runtime_policy.as_deref())?;
                    let result = control
                        .attachment_preview_source_v4(
                            &params.workspace.target(),
                            AttachmentPreviewSourceParams {
                                session_id: params.session_id,
                                attachment_ref: params.attachment_ref,
                                target: params.target,
                                attachment_index: params.attachment_index,
                                client_mode: V4ClientMode::DesktopContinuous,
                            },
                            policy,
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "conversationAttachmentReadV4" => {
                    let params: ConversationAttachmentReadV4Params =
                        parse_params("conversationAttachmentReadV4", arg)?;
                    let policy = policy_from(params.runtime_policy.as_deref())?;
                    let result = control
                        .conversation_attachment_read_v4(
                            &params.workspace.target(),
                            ConversationAttachmentReadParams {
                                session_id: params.session_id,
                                attachment_ref: params.attachment_ref,
                                target: params.target,
                                attachment_index: params.attachment_index,
                                offset: params.offset,
                                limit: params.limit,
                            },
                            policy,
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "conversationAttachmentStatV4" => {
                    let params: ConversationAttachmentStatV4Params =
                        parse_params("conversationAttachmentStatV4", arg)?;
                    let policy = policy_from(params.runtime_policy.as_deref())?;
                    let result = control
                        .conversation_attachment_stat_v4(
                            &params.workspace.target(),
                            ConversationAttachmentStatParams {
                                session_id: params.session_id,
                                attachment_ref: params.attachment_ref,
                                target: params.target,
                                attachment_index: params.attachment_index,
                            },
                            policy,
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "sendConversationCommandV4" => {
                    let params: ConversationCommandV4Params =
                        parse_params("sendConversationCommandV4", arg)?;
                    let target = params.workspace.target();
                    let mut envelope = params.envelope;
                    envelope.validate().map_err(ChannelError::error)?;
                    // `resolveInteraction` 是审批的唯一业务确认点：先兑现等待中的反向
                    // 请求（`interaction/requestPermission` 等），那个请求正阻塞等这条
                    // 应答。兑现后**继续**转发给 agent：agent 侧按「先到先得」回 noop，
                    // 这样 ACK 仍由运行时产出（形状/修订号唯一权威），宿主不必伪造。
                    // 未命中（晚到/重复）同样是纯转发，与 Node 侧一致。
                    if envelope.command_type == CommandType::ResolveInteraction {
                        settle_pending_interaction(&pending_interactions, &envelope);
                    }
                    if envelope.command_type == CommandType::CreateSession {
                        control
                            .ensure_provider_config(&target)
                            .await
                            .map_err(control_error)?;
                        // TS `buildConversationCommandEnvelope` 同源注入：V4 createSession
                        // 是桌面新会话的实际创建路径，灰度未命中时保持缺省（fail-closed）。
                        if dynamic_workflow_enabled_from_process() {
                            if let Some(payload) = envelope.payload.as_object_mut() {
                                payload.insert(
                                    "dynamicWorkflowEnabled".to_string(),
                                    serde_json::Value::Bool(true),
                                );
                            }
                        }
                    }
                    if envelope.plan_enabled() {
                        control
                            .ensure_independent_plan_support(&target)
                            .await
                            .map_err(control_error)?;
                    }
                    // 频道只服务可信桌面连接：远端 workspace 不启用本地 TTFT 观测，
                    // sendText 的工具面 denylist 在这里合并。
                    envelope.apply_host_enrichment(
                        true,
                        target.workspace_identity.is_some() || target.remote_session_id.is_some(),
                    );
                    let ack = control
                        .send_conversation_command_v4(&target, &envelope)
                        .await
                        .map_err(control_error)?;
                    json_value(&ack)
                }
                "queryConversationCommandsV4" => {
                    let params: CommandsQueryV4Params =
                        parse_params("queryConversationCommandsV4", arg)?;
                    let policy = policy_from(params.runtime_policy.as_deref())?;
                    let result = control
                        .commands_query_v4(
                            &params.workspace.target(),
                            CommandsQueryParams {
                                commands: params.commands,
                                clock: params.clock,
                            },
                            policy,
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "getAppUsageStats" => {
                    let params: AppUsageV4Params = parse_params("getAppUsageStats", arg)?;
                    let result = control
                        .app_usage_stats_v4(UsageStatsParams {
                            range: params.range,
                            time_zone: params.time_zone,
                        })
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "getTaskTokenUsage" => {
                    let params: SessionV4Params = parse_params("getTaskTokenUsage", arg)?;
                    let policy = policy_from(params.runtime_policy.as_deref())?;
                    let result = control
                        .conversation_usage_v4(
                            &params.workspace.target(),
                            ConversationUsageParams {
                                session_id: params.session_id,
                            },
                            policy,
                        )
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "collectLocalRuntimeChildProcesses" => {
                    let result = control.collect_local_runtime_child_processes().await;
                    json_value(&result)
                }
                "cancelPluginOperation" => {
                    let params: CancelPluginOperationParams =
                        parse_params("cancelPluginOperation", arg)?;
                    // 取消无 workspace：复用插件管理面载体（与 TS 的 pluginProcessManager 同口径）。
                    let _ = std::fs::create_dir_all(&management_workspace);
                    let target = AgentWorkspaceTarget::new(
                        management_workspace.to_string_lossy().into_owned(),
                    );
                    let result = control
                        .cancel_plugin_operation(&target, &params.operation_id)
                        .await
                        .map_err(control_error)?;
                    json_value(&result)
                }
                "respondSessionRuntimePreferences" => {
                    let params: RespondRuntimePreferencesParams =
                        parse_params("respondSessionRuntimePreferences", arg)?;
                    let resolution = match params.resolution {
                        RuntimePreferencesResolutionParams::Resolved { preferences } => {
                            RuntimePreferencesResolution::Resolved(preferences)
                        }
                        RuntimePreferencesResolutionParams::Failed { message } => {
                            RuntimePreferencesResolution::Failed(message)
                        }
                    };
                    agent_process::respond_session_runtime_preferences(
                        &runtime_preferences_pending,
                        &params.request_id,
                        resolution,
                    )
                    .map_err(ChannelError::error)?;
                    Ok(Value::Undefined)
                }
                "hasActiveCuaOperationTurn" => {
                    json_value(&control.has_active_cua_operation_turn())
                }
                "setConnectionFlowStateV4" => {
                    let params: ConnectionFlowV4Params =
                        parse_params("setConnectionFlowStateV4", arg)?;
                    control
                        .set_connection_flow_state_v4(
                            &params.workspace.target(),
                            ConnectionFlowParams {
                                // 连接身份由宿主注入；调用方不能伪造其它 connection。
                                connection_id: V4_LOCAL_CONNECTION_ID.to_string(),
                                state: params.state,
                            },
                            RuntimePolicy::StartIfNeeded,
                        )
                        .await
                        .map_err(control_error)?;
                    Ok(Value::Undefined)
                }
                other => Err(unsupported(other)),
            }
        })
    }

    fn listen(
        &self,
        _ctx: String,
        event: String,
        arg: Value,
        emit: rpc_host::EventCallback,
    ) -> Result<rpc_host::Subscription, ChannelError> {
        if event == WORKSPACE_CONFIG_FRAME_LISTEN {
            let params: WorkspaceParams = parse_params("onDynamicWorkspaceConfigFrame", arg)?;
            let workspace_key = params.target().workspace_key();
            let listeners = Arc::clone(&self.workspace_config_listeners);
            let callback: rpc_host::EventCallback = Arc::new(move |value| emit(value));
            listeners
                .lock()
                .unwrap()
                .entry(workspace_key.clone())
                .or_default()
                .push(Arc::clone(&callback));
            let listeners_for_dispose = Arc::clone(&listeners);
            let key_for_dispose = workspace_key.clone();
            return Ok(Box::new(move || {
                let mut map = listeners_for_dispose.lock().unwrap();
                if let Some(callbacks) = map.get_mut(&key_for_dispose) {
                    callbacks.retain(|candidate| !Arc::ptr_eq(candidate, &callback));
                    if callbacks.is_empty() {
                        map.remove(&key_for_dispose);
                    }
                }
            }));
        }
        if event == SESSIONS_INDEX_FRAME_LISTEN {
            let params: WorkspaceParams = parse_params("onDynamicSessionsIndexFrame", arg)?;
            let workspace_key = params.target().workspace_key();
            let listeners = Arc::clone(&self.sessions_index_listeners);
            let callback: rpc_host::EventCallback = Arc::new(move |value| emit(value));
            listeners
                .lock()
                .unwrap()
                .entry(workspace_key.clone())
                .or_default()
                .push(Arc::clone(&callback));
            let listeners_for_dispose = Arc::clone(&listeners);
            let key_for_dispose = workspace_key.clone();
            return Ok(Box::new(move || {
                let mut map = listeners_for_dispose.lock().unwrap();
                if let Some(callbacks) = map.get_mut(&key_for_dispose) {
                    callbacks.retain(|candidate| !Arc::ptr_eq(candidate, &callback));
                    if callbacks.is_empty() {
                        map.remove(&key_for_dispose);
                    }
                }
            }));
        }
        if event == CONVERSATION_FRAME_LISTEN {
            let params: WorkspaceParams = parse_params("onDynamicConversationFrame", arg)?;
            let workspace_key = params.target().workspace_key();
            let listeners = Arc::clone(&self.frame_listeners);
            let callback: rpc_host::EventCallback = Arc::new(move |value| emit(value));
            listeners
                .lock()
                .unwrap()
                .entry(workspace_key.clone())
                .or_default()
                .push(Arc::clone(&callback));
            let listeners_for_dispose = Arc::clone(&listeners);
            let key_for_dispose = workspace_key.clone();
            return Ok(Box::new(move || {
                let mut map = listeners_for_dispose.lock().unwrap();
                if let Some(callbacks) = map.get_mut(&key_for_dispose) {
                    callbacks.retain(|candidate| !Arc::ptr_eq(candidate, &callback));
                    if callbacks.is_empty() {
                        map.remove(&key_for_dispose);
                    }
                }
            }));
        }
        if event == STORAGE_STARTUP_LISTEN {
            let params: WorkspaceParams = parse_params("onDynamicStorageStartupState", arg)?;
            let control = Arc::clone(&self.control);
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stop_flag = Arc::clone(&stop);
            std::thread::spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(_) => return,
                };
                runtime.block_on(async move {
                    let target = params.target();
                    // 没有活进程时无事件可推（与 TS 的静默语义一致）。
                    let Some(mut receiver) = control.subscribe_storage_startup(&target) else {
                        return;
                    };
                    let generation = control
                        .storage_startup_state(&target)
                        .map(|snapshot| snapshot.generation)
                        .unwrap_or(0);
                    let emit_snapshot = |state: &Option<agent_process::StorageStartupState>| {
                        let json = serde_json::json!({
                            "generation": generation,
                            "state": state,
                        });
                        if let Ok(text) = serde_json::to_string(&json) {
                            emit(Value::Json(text));
                        }
                    };
                    loop {
                        if stop_flag.load(std::sync::atomic::Ordering::SeqCst) {
                            return;
                        }
                        match receiver.changed().await {
                            Ok(()) => {
                                let state = receiver.borrow().clone();
                                emit_snapshot(&state);
                            }
                            Err(_) => return,
                        }
                    }
                });
            });
            return Ok(Box::new(move || {
                stop.store(true, std::sync::atomic::Ordering::SeqCst);
            }));
        }
        if event == PROCESS_RESOURCE_SAMPLE_LISTEN {
            let control = Arc::clone(&self.control);
            return Ok(listen_process_notifications(
                control,
                "process/resourceSample",
                None,
                |value| serde_json::from_value::<ProcessResourceSample>(value).ok(),
                emit,
            ));
        }
        if event == MCP_TELEMETRY_LISTEN {
            let control = Arc::clone(&self.control);
            return Ok(listen_process_notifications(
                control,
                "process/mcpTelemetry",
                None,
                |value| serde_json::from_value::<McpTelemetryEvent>(value).ok(),
                emit,
            ));
        }
        if event == MCP_RESOURCE_SAMPLES_LISTEN {
            let control = Arc::clone(&self.control);
            return Ok(listen_process_notifications(
                control,
                "process/mcpResourceSamples",
                None,
                |value| serde_json::from_value::<Vec<McpResourceSample>>(value).ok(),
                emit,
            ));
        }
        if event == TOOL_EXEC_RESOURCE_LISTEN {
            let control = Arc::clone(&self.control);
            return Ok(listen_process_notifications(
                control,
                "process/toolExecResource",
                None,
                |value| serde_json::from_value::<ToolExecResource>(value).ok(),
                emit,
            ));
        }
        if event == CUA_PERMISSION_OBSERVATION_LISTEN {
            let control = Arc::clone(&self.control);
            return Ok(listen_process_notifications(
                control,
                "v4/cua/permission-observation",
                None,
                |value| {
                    serde_json::from_value::<CuaPermissionObservation>(value)
                        .ok()
                        .filter(|observation| observation.validate().is_ok())
                },
                emit,
            ));
        }
        if event == CONVERSATION_TELEMETRY_FACT_LISTEN {
            let params: WorkspaceParams =
                parse_params("onDynamicConversationTelemetryFact", arg)?;
            let workspace_key = params.target().workspace_key();
            let control = Arc::clone(&self.control);
            let emit = rpc_host::EventCallback::clone(&emit);
            return Ok(listen_process_notifications(
                control,
                "v4/telemetry/event",
                Some(workspace_key),
                |value| {
                    serde_json::from_value::<ConversationTelemetryFact>(value)
                        .ok()
                        .filter(|fact| fact.validate().is_ok())
                },
                emit,
            ));
        }
        if event == LOCAL_TTFT_FACTS_LISTEN {
            // 审计版已删除 TTFT 采集与协议通知；保持空事件语义。
            return Ok(Box::new(|| {}));
        }
        if event == SESSION_RUNTIME_PREFERENCES_LISTEN {
            let listeners = Arc::clone(&self.runtime_preferences_listeners);
            let callback: rpc_host::EventCallback = Arc::new(move |value| emit(value));
            listeners
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .push(Arc::clone(&callback));
            let installed = Arc::clone(&self.runtime_preferences_handler_installed);
            let mut was_installed = installed
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if !*was_installed {
                let pending = Arc::clone(&self.runtime_preferences_pending);
                let forward_listeners = Arc::clone(&listeners);
                let handler = external_runtime_preferences_handler(pending, move |payload| {
                    let callbacks = forward_listeners
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner())
                        .clone();
                    if callbacks.is_empty() {
                        return false;
                    }
                    let text = payload.to_string();
                    for callback in callbacks {
                        callback(Value::Json(text.clone()));
                    }
                    true
                });
                self.control.push_request_handler(handler);
                *was_installed = true;
            }
            drop(was_installed);
            let listeners_for_dispose = Arc::clone(&listeners);
            return Ok(Box::new(move || {
                let mut callbacks = listeners_for_dispose
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                if let Some(index) = callbacks
                    .iter()
                    .position(|candidate| Arc::ptr_eq(candidate, &callback))
                {
                    callbacks.remove(index);
                }
                // 处理器一旦安装就保留：它同时承载 provider runtime headers 等
                // 零 UI 反向请求；无监听者时运行时偏好分支自行回 -32603。
            }));
        }
        if event == AGENT_RUNTIME_RESTARTED_LISTEN {
            let control = Arc::clone(&self.control);
            let subscription = control.on_runtime_restarted(Arc::new(move |event| {
                if let Ok(text) = serde_json::to_string(event) {
                    emit(Value::Json(text));
                }
            }));
            let subscription = Mutex::new(Some(subscription));
            return Ok(Box::new(move || {
                if let Some(unsubscribe) = subscription
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .take()
                {
                    unsubscribe();
                }
            }));
        }
        if event == PLUGIN_OPERATION_PROGRESS_LISTEN {
            let params: PluginOperationProgressListenParams =
                parse_params("onDynamicPluginOperationProgress", arg)?;
            let control = Arc::clone(&self.control);
            let management_workspace = self.management_workspace.clone();
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stop_flag = Arc::clone(&stop);
            std::thread::spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(_) => return,
                };
                runtime.block_on(async move {
                    let _ = std::fs::create_dir_all(&management_workspace);
                    let target = AgentWorkspaceTarget::new(
                        management_workspace.to_string_lossy().into_owned(),
                    );
                    let mut subscription = match control
                        .subscribe_plugin_operation_progress(&target, &params.operation_id)
                        .await
                    {
                        Ok(subscription) => subscription,
                        Err(_) => return,
                    };
                    loop {
                        if stop_flag.load(std::sync::atomic::Ordering::SeqCst) {
                            return;
                        }
                        tokio::select! {
                            _ = tokio::time::sleep(std::time::Duration::from_millis(50)) => {
                                if stop_flag.load(std::sync::atomic::Ordering::SeqCst) {
                                    return;
                                }
                            }
                            notification = subscription.receiver.recv() => match notification {
                                Some(notification) => {
                                    if let Ok(text) = serde_json::to_string(&notification) {
                                        emit(Value::Json(text));
                                    }
                                }
                                None => return,
                            }
                        }
                    }
                });
            });
            return Ok(Box::new(move || {
                stop.store(true, std::sync::atomic::Ordering::SeqCst);
            }));
        }
        if event != SESSION_EVENT_LISTEN {
            return Err(ChannelError::error(format!(
                "mode-agent channel: unknown event {event}"
            )));
        }
        let params: SubscribeParams = parse_params("onDynamicSessionEvent", arg)?;
        let control = Arc::clone(&self.control);
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        // 订阅循环可能被同步调用（ChannelServer::listen），这里自带 current-thread
        // runtime，不依赖调用方是否位于 tokio 上下文。
        std::thread::spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(_) => return,
            };
            runtime.block_on(async move {
                let target = params.workspace.target();
                let mut subscription = match control
                    .subscribe_session(
                        &target,
                        &params.session_id,
                        params.delivery_kind,
                        params.after_seq,
                        params.include_snapshot.unwrap_or(false),
                    )
                    .await
                {
                    Ok(subscription) => subscription,
                    // TS 对订阅建立失败做指数退避重试（SESSION_SUBSCRIBE_MAX_ATTEMPTS）；
                    // Rust 首批不做重试（已知缺口），失败即结束该订阅。
                    Err(_) => return,
                };
                let emit_json = |json: serde_json::Value| {
                    if let Ok(text) = serde_json::to_string(&json) {
                        emit(Value::Json(text));
                    }
                };
                // TS 顺序：replay（已排序）→ snapshot → 实时事件。
                for event in &subscription.replay {
                    if stop_flag.load(std::sync::atomic::Ordering::SeqCst) {
                        return;
                    }
                    emit_json(serde_json::json!({ "type": "session.event", "event": event }));
                }
                if let Some(snapshot) = &subscription.snapshot {
                    if stop_flag.load(std::sync::atomic::Ordering::SeqCst) {
                        return;
                    }
                    emit_json(serde_json::json!({ "type": "snapshot", "snapshot": snapshot }));
                }
                loop {
                    tokio::select! {
                        _ = tokio::time::sleep(std::time::Duration::from_millis(50)) => {
                            if stop_flag.load(std::sync::atomic::Ordering::SeqCst) {
                                return;
                            }
                        }
                        event = subscription.recv() => match event {
                            Some(event) => emit_json(
                                serde_json::json!({ "type": "session.event", "event": event }),
                            ),
                            None => return,
                        },
                    }
                }
            });
        });
        Ok(Box::new(move || {
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
        }))
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListMcpParams {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    #[serde(default)]
    mcp_servers: Option<Vec<McpServer>>,
    #[serde(default)]
    mode: Option<McpListMode>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SubscribeParams {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    session_id: String,
    delivery_kind: DeliveryKind,
    #[serde(default)]
    after_seq: Option<u64>,
    #[serde(default)]
    include_snapshot: Option<bool>,
}

/// `sendPrompt` 的频道参数：按 TS `buildSessionSendParams` 的落 wire 字段集映射；
/// messageId/clientMode/sessionTraceId/runtimeProviderHeaders 只用于服务层记账，不落 wire。
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SendPromptParams {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    session_id: String,
    #[serde(default)]
    model_selection: Option<MessageModel>,
    #[serde(default)]
    model_execution: Option<ModelExecution>,
    #[serde(default)]
    input_id: Option<String>,
    #[serde(default)]
    query_id: Option<String>,
    content: String,
    #[serde(default)]
    attachments: Option<Vec<serde_json::Map<String, serde_json::Value>>>,
    #[serde(default)]
    browser_ambient_context: Option<BrowserAmbientContext>,
    #[serde(default)]
    expected_revision: Option<u64>,
    #[serde(default)]
    expected_provider_revision: Option<String>,
    #[serde(default)]
    automation_id: Option<String>,
    #[serde(default)]
    off_peak_task_id: Option<String>,
    #[serde(default)]
    off_peak_run_type: Option<OffPeakRunType>,
    #[serde(default)]
    bot_delivery_target: Option<BotDeliveryTarget>,
    #[serde(default)]
    tool_denylist: Option<Vec<String>>,
}

impl SendPromptParams {
    fn into_wire(self) -> SessionSendParams {
        SessionSendParams {
            session_id: self.session_id,
            model_selection: self.model_selection,
            model_execution: self.model_execution,
            input_id: self.input_id,
            query_id: self.query_id,
            content: self.content,
            attachments: self.attachments,
            browser_ambient_context: self.browser_ambient_context,
            expected_revision: self.expected_revision,
            expected_provider_revision: self.expected_provider_revision,
            automation_id: self.automation_id,
            off_peak_task_id: self.off_peak_task_id,
            off_peak_run_type: self.off_peak_run_type,
            bot_delivery_target: self.bot_delivery_target,
            tool_denylist: self.tool_denylist,
        }
    }
}

/// `disposeWorkspace` 的优雅关闭宽限（TS 服务层使用进程管理器的默认清理节奏）。
const DISPOSE_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateSessionParams {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    parent_session_id: Option<String>,
    #[serde(default)]
    mode: Option<SessionMode>,
    #[serde(default)]
    model: Option<MessageModel>,
    #[serde(default)]
    persistence: Option<agent_protocol::session_write::SessionPersistence>,
    #[serde(default)]
    thought_level: Option<String>,
    #[serde(default)]
    title_generation_enabled: Option<bool>,
    #[serde(default)]
    mcp_servers: Option<Vec<McpServer>>,
    #[serde(default)]
    tool_allowlist: Option<Vec<String>>,
    #[serde(default)]
    tool_denylist: Option<Vec<String>>,
    #[serde(default)]
    imported_history: Option<agent_protocol::session_create::ImportHistory>,
}

impl CreateSessionParams {
    fn options(self) -> CreateSessionOptions {
        CreateSessionOptions {
            session_id: self.session_id,
            parent_session_id: self.parent_session_id,
            mode: self.mode,
            model: self.model,
            persistence: self.persistence,
            thought_level: self.thought_level,
            title_generation_enabled: self.title_generation_enabled,
            mcp_servers: self.mcp_servers,
            tool_allowlist: self.tool_allowlist,
            tool_denylist: self.tool_denylist,
            imported_history: self.imported_history,
            off_peak_tool_enabled: false,
            dynamic_workflow_enabled: false,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResumeSessionParams {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    session_id: String,
    #[serde(default)]
    thought_level: Option<String>,
    #[serde(default)]
    mcp_servers: Option<Vec<McpServer>>,
    #[serde(default)]
    tool_allowlist: Option<Vec<String>>,
    #[serde(default)]
    tool_denylist: Option<Vec<String>>,
}

impl ResumeSessionParams {
    fn into_wire(self, target: &AgentWorkspaceTarget) -> SessionResumeParams {
        SessionResumeParams {
            session_id: self.session_id,
            workspace: Some(WorkspaceRef {
                workspace_path: target.workspace_path.clone(),
                workspace_key: target.workspace_key(),
                workspace_identity: target.workspace_identity.clone(),
                remote_session_id: target.remote_session_id.clone(),
                extra: Default::default(),
            }),
            thought_level: self.thought_level,
            mcp_servers: self.mcp_servers,
            tool_allowlist: self.tool_allowlist,
            tool_denylist: self.tool_denylist,
            off_peak_tool_enabled: None,
            dynamic_workflow_enabled: None,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetModelParams {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    session_id: String,
    model: MessageModel,
    #[serde(default)]
    expected_revision: Option<u64>,
    #[serde(default)]
    persist_as_workspace_last_used: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetThoughtLevelParams {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    session_id: String,
    #[serde(default)]
    thought_level: Option<String>,
    #[serde(default)]
    expected_revision: Option<u64>,
    #[serde(default)]
    persist_as_workspace_last_used: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetModeParams {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    session_id: String,
    mode: SessionMode,
    #[serde(default)]
    expected_revision: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CompactParams {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    session_id: String,
    #[serde(default)]
    input_id: Option<String>,
    #[serde(default)]
    instructions: Option<String>,
    #[serde(default)]
    expected_revision: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GoalParams {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    session_id: String,
    #[serde(default)]
    input_id: Option<String>,
    action: SessionGoalAction,
    #[serde(default)]
    objective: Option<String>,
    #[serde(default)]
    expected_revision: Option<u64>,
}

/// 写组方法的 setter 参数使用的协议类型别名（避免顶层 import 与只读组重名）。
#[allow(dead_code)]
type _WireSetModel = SessionSetModelParams;
#[allow(dead_code)]
type _WireSetThoughtLevel = SessionSetThoughtLevelParams;
#[allow(dead_code)]
type _WireSetMode = SessionSetModeParams;

#[cfg(test)]
mod tests {
    use super::*;

    /// 回归：v4 subscribe 的 ACK 必须包在 `ack` 键下。
    ///
    /// TS 侧三个 subscribe 的响应都按 `z.object({ ack: … }).strict()` 校验、并按
    /// `result.ack.subscriptionId` 取值。只回裸 ack 时渲染层拿到 `{subscriptionId:…}`，
    /// `result.ack` 为 undefined，抛
    /// `Cannot read properties of undefined (reading 'subscriptionId')`——
    /// 任务列表与对话面板整块不可用（实测桌面端 0.0.144 复现）。
    #[test]
    fn subscribe_ack_is_wrapped_under_ack_key() {
        let ack = serde_json::json!({
            "subscriptionId": "sub-1",
            "mode": "snapshot",
            "logEpoch": "epoch-1"
        });
        let text = serde_json::to_string(&subscribe_ack_text(&ack)).expect("可序列化");
        let parsed: serde_json::Value = serde_json::from_str(&text).expect("可解析");
        assert_eq!(
            parsed["ack"]["subscriptionId"], "sub-1",
            "ack 必须挂在 ack 键下，否则渲染层 result.ack 为 undefined：{text}"
        );
        assert_eq!(parsed["ack"]["logEpoch"], "epoch-1");
        // 顶层不得直接暴露 subscriptionId（那正是此前的错误形状）。
        assert!(
            parsed.get("subscriptionId").is_none(),
            "顶层不应直接是 ack 本体：{text}"
        );
    }

    #[test]
    fn create_session_options_maps_protocol_field_set() {
        let params: CreateSessionParams = serde_json::from_value(serde_json::json!({
            "workspacePath": "D:/ws",
            "sessionId": "s-1",
            "mode": "build",
            "titleGenerationEnabled": false,
            "toolAllowlist": ["bash"]
        }))
        .expect("createSession 参数");
        let options = params.options();
        assert_eq!(options.session_id.as_deref(), Some("s-1"));
        assert_eq!(options.title_generation_enabled, Some(false));
        assert_eq!(options.tool_allowlist, Some(vec!["bash".to_string()]));
        // 灰度开关缺省不下发。
        assert!(!options.off_peak_tool_enabled);
        assert!(!options.dynamic_workflow_enabled);
    }

    #[test]
    fn resume_session_fills_workspace_ref_and_drops_unwired_fields() {
        let params: ResumeSessionParams = serde_json::from_value(serde_json::json!({
            "workspacePath": "D:/ws",
            "workspaceIdentity": "remote-1",
            "sessionId": "s-1",
            "thoughtLevel": "high",
            "model": { "providerId": "p", "modelId": "m" }
        }))
        .expect("resumeSession 参数");
        let target = params.workspace.target();
        let wire = params.into_wire(&target);
        let workspace = wire.workspace.expect("workspace ref");
        assert_eq!(workspace.workspace_path, "D:/ws");
        assert_eq!(workspace.workspace_key, "remote-1");
        assert_eq!(wire.thought_level.as_deref(), Some("high"));
        assert_eq!(wire.off_peak_tool_enabled, None);
    }

    #[test]
    fn dynamic_workflow_gate_is_fail_closed() {
        assert!(!dynamic_workflow_enabled(None));
        assert!(!dynamic_workflow_enabled(Some("disabled")));
        // TS normalize 先 trim 再比对（大小写敏感）。
        assert!(dynamic_workflow_enabled(Some(" alwaysOn ")));
        assert!(!dynamic_workflow_enabled(Some("AlwaysOn")));
        assert!(!dynamic_workflow_enabled(Some("bogus")));
        assert!(dynamic_workflow_enabled(Some("onDemand")));
        assert!(dynamic_workflow_enabled(Some("alwaysOn")));
    }

    #[test]
    fn mcp_status_unsupported_keeps_stable_code_across_rpc() {
        let error = control_error_with_codes(ControlError::McpStatusModeUnsupported);
        match error {
            ChannelError::Error { extra, .. } => {
                assert!(extra.iter().any(|(key, value)| {
                    key == "code"
                        && matches!(value, Value::Str(code) if code == MCP_STATUS_MODE_UNSUPPORTED_CODE)
                }));
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn dispose_cleanup_stops_only_the_target_workspace() {
        let routes = Mutex::new(HashMap::from([
            (
                "sub-a".to_string(),
                V4Route {
                    workspace_key: "ws-a".to_string(),
                    topic: "conversation/s1".to_string(),
                    subscription_id: "sub-a".to_string(),
                    connection_id: V4_LOCAL_CONNECTION_ID.to_string(),
                    stop: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                },
            ),
            (
                "sub-b".to_string(),
                V4Route {
                    workspace_key: "ws-b".to_string(),
                    topic: "conversation/s2".to_string(),
                    subscription_id: "sub-b".to_string(),
                    connection_id: V4_LOCAL_CONNECTION_ID.to_string(),
                    stop: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                },
            ),
        ]));
        let stop_a = std::sync::Arc::clone(&routes.lock().unwrap()["sub-a"].stop);
        let owners = Mutex::new(HashMap::from([
            (
                format!("ws-a\u{0}conversation/s1\u{0}{V4_LOCAL_CONNECTION_ID}"),
                "sub-a".to_string(),
            ),
            (
                format!("ws-b\u{0}conversation/s2\u{0}{V4_LOCAL_CONNECTION_ID}"),
                "sub-b".to_string(),
            ),
        ]));
        let frames = Mutex::new(HashMap::from([
            ("ws-a".to_string(), Vec::new()),
            ("ws-b".to_string(), Vec::new()),
        ]));

        clear_workspace_subscriptions(
            "ws-a",
            &routes,
            &owners,
            &frames,
            &Mutex::new(HashMap::new()),
            &Mutex::new(HashMap::new()),
        );

        assert!(stop_a.load(std::sync::atomic::Ordering::SeqCst));
        let routes = routes.lock().unwrap();
        assert!(!routes.contains_key("sub-a"));
        assert!(routes.contains_key("sub-b"));
        drop(routes);
        assert_eq!(owners.lock().unwrap().len(), 1);
        assert!(!frames.lock().unwrap().contains_key("ws-a"));
        assert!(frames.lock().unwrap().contains_key("ws-b"));
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PluginViewParams {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    #[serde(default)]
    config_scope: Option<PluginScope>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DescribePluginParams {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    marketplace: String,
    plugin_name: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetPluginEnabledParams {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    plugin_id: String,
    enabled: bool,
    #[serde(default)]
    operation_id: Option<String>,
    #[serde(default)]
    scope: Option<PluginScope>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InstallPluginParams {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    #[serde(default)]
    dry_run: Option<bool>,
    marketplace: String,
    #[serde(default)]
    operation_id: Option<String>,
    plugin_name: String,
    #[serde(default)]
    scope: Option<PluginScope>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UninstallPluginParams {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    #[serde(default)]
    marketplace: Option<String>,
    #[serde(default)]
    plugin_id: Option<String>,
    #[serde(default)]
    plugin_name: Option<String>,
    #[serde(default)]
    remove_cache: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdatePluginParams {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    #[serde(default)]
    plugin_id: Option<String>,
    #[serde(default)]
    marketplace: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConfigurePluginParams {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    #[serde(default)]
    clear_option_keys: Option<Vec<String>>,
    #[serde(default)]
    dry_run: Option<bool>,
    options: std::collections::BTreeMap<String, serde_json::Value>,
    plugin_id: String,
    #[serde(default)]
    scope: Option<PluginScope>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ValidatePluginParams {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    #[serde(default)]
    marketplace: Option<String>,
    #[serde(default)]
    plugin_name: Option<String>,
    #[serde(default)]
    source: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PluginReferenceCatalogParams {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    #[serde(default)]
    session_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AddMarketplaceParams {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    #[serde(default)]
    dry_run: Option<bool>,
    #[serde(default)]
    operation_id: Option<String>,
    source: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RemoveMarketplaceParams {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    marketplace: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateMarketplaceParams {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    #[serde(default)]
    marketplace: Option<String>,
    #[serde(default)]
    operation_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RestoreBuiltinParams {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    plugin_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResetPluginConfigParams {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    plugin_id: String,
    #[serde(default)]
    scope: Option<PluginScope>,
}

/// 工作流频道参数：workspace 可省（仅 `scope:"global"` 时），与 TS union 同口径。
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkflowTargetParams {
    #[serde(default)]
    workspace_path: Option<String>,
    #[serde(default)]
    workspace_identity: Option<String>,
    #[serde(default)]
    remote_session_id: Option<String>,
    #[serde(default)]
    scope: Option<SavedWorkflowScope>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkflowNameParams {
    #[serde(flatten)]
    target: WorkflowTargetParams,
    name: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkflowUpdateMetaParams {
    #[serde(flatten)]
    target: WorkflowTargetParams,
    name: String,
    meta: SavedWorkflowMeta,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkflowRunsParams {
    #[serde(flatten)]
    target: WorkflowTargetParams,
    #[serde(default)]
    name: Option<String>,
    limit: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MoveWorkflowParams {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    name: String,
}

/// 载体选择（TS `resolveSavedWorkflowCarrier`）：带 workspace 直通；只给 global 时
/// 先选本机活跃 runtime，否则落到管理面 workspace（`<dataRoot>/.mode/plugin-workspace`，
/// 与 TS `ensurePluginManagementWorkspacePath` 同路径）。
fn self_carrier_target(
    control: &AgentControlClient,
    management_workspace: &std::path::Path,
    params: &WorkflowTargetParams,
) -> AgentWorkspaceTarget {
    if let Some(path) = params
        .workspace_path
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let mut target = AgentWorkspaceTarget::new(path);
        if let Some(identity) = &params.workspace_identity {
            target = target.with_identity(identity.clone());
        }
        if let Some(remote_session) = &params.remote_session_id {
            target = target.with_remote_session(remote_session.clone());
        }
        return target;
    }
    for active in control.active_workspace_targets() {
        if active.remote_session_id.is_none() && active.workspace_identity.is_none() {
            return active;
        }
    }
    let _ = std::fs::create_dir_all(management_workspace);
    AgentWorkspaceTarget::new(management_workspace.to_string_lossy().into_owned())
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AppPreferencesParams {
    ask_user_question_auto_resolution_enabled: bool,
    #[serde(default)]
    model_io_full_retention_enabled: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CloseSessionParams {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    session_id: String,
    #[serde(default)]
    expected_persistence: Option<SessionPersistence>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GrantHookTrustParams {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    bundle_digest: String,
    hook_declaration_digest: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResolveSuggestedParams {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    stable_id: String,
    operation_id: String,
    client_mode: PluginDeliveryKind,
    delivery_kind: PluginDeliveryKind,
}

// ---- v4 conversation 帧路由（S2：subscribe/unsubscribe + 事件） ----

pub const CONVERSATION_FRAME_LISTEN: &str = "onDynamicConversationFrame";

/// 事件名（TS IModeAgentService.onDynamicSessionsIndexFrame）。
pub const SESSIONS_INDEX_FRAME_LISTEN: &str = "onDynamicSessionsIndexFrame";

/// 事件名（TS IModeAgentService.onDynamicWorkspaceConfigFrame）。
pub const WORKSPACE_CONFIG_FRAME_LISTEN: &str = "onDynamicWorkspaceConfigFrame";

/// 订阅参数（TS ModeAgentConversationSubscribeParams）。
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SubscribeV4Params {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    session_id: String,
    #[serde(default)]
    base: Option<SubscribeBaseParams>,
    #[serde(default)]
    visibility: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SubscribeBaseParams {
    log_epoch: String,
    seq: serde_json::Number,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UnsubscribeV4Params {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    subscription_id: String,
}

/// 活跃订阅的宿主侧记录（归属键 = workspaceKey+topic+connectionId）。
struct V4Route {
    workspace_key: String,
    topic: String,
    subscription_id: String,
    connection_id: String,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

const V4_LOCAL_CONNECTION_ID: &str = "rust-inprocess";

fn visibility_from(
    value: Option<&str>,
) -> Result<Option<agent_protocol::v4_transport::SubscribeVisibility>, ChannelError> {
    match value {
        None => Ok(None),
        Some("foreground") => Ok(Some(
            agent_protocol::v4_transport::SubscribeVisibility::Foreground,
        )),
        Some("background") => Ok(Some(
            agent_protocol::v4_transport::SubscribeVisibility::Background,
        )),
        Some(other) => Err(ChannelError::error(format!("invalid visibility: {other}"))),
    }
}

/// sessions-index 订阅参数（TS ModeAgentSessionsIndexSubscribeParams 的宿主侧子集）。
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SubscribeIndexParams {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    #[serde(default)]
    base: Option<SubscribeBaseParams>,
    #[serde(default)]
    visibility: Option<String>,
}

/// resync 参数（TS ModeAgentConversationResyncParams；base 必填但可为 null）。
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResyncV4Params {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    subscription_id: String,
    #[serde(default)]
    base: Option<SubscribeBaseParams>,
    #[serde(default)]
    force_snapshot: Option<bool>,
    #[serde(default)]
    runtime_policy: Option<String>,
}

/// rowsRange 参数（TS ModeAgentConversationRowsRangeParams）。
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RowsRangeV4Params {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    session_id: String,
    #[serde(default)]
    before_row_id: Option<serde_json::Number>,
    limit: serde_json::Number,
    #[serde(default)]
    runtime_policy: Option<String>,
}


// ---- v4 conversation 只读 query 族（plans / workflow runs / artifacts） ----

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionV4Params {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    session_id: String,
    #[serde(default)]
    runtime_policy: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkflowRunV4Params {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    session_id: String,
    run_id: String,
    #[serde(default)]
    runtime_policy: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkflowRunEventsV4Params {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    session_id: String,
    run_id: String,
    #[serde(default)]
    after_sequence: Option<u64>,
    #[serde(default)]
    limit: Option<u64>,
    #[serde(default)]
    runtime_policy: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkflowRunsV4Params {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    session_id: String,
    #[serde(default)]
    limit: Option<u64>,
    #[serde(default)]
    runtime_policy: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkflowRunArtifactDataV4Params {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    session_id: String,
    run_id: String,
    artifact_id: String,
    #[serde(default)]
    after_sequence: Option<u64>,
    #[serde(default)]
    limit: Option<u64>,
    #[serde(default)]
    runtime_policy: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkflowRunArtifactReadV4Params {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    session_id: String,
    run_id: String,
    artifact_id: String,
    version: u64,
    offset: u64,
    limit: u64,
    #[serde(default)]
    runtime_policy: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkflowRunNodeResultV4Params {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    session_id: String,
    run_id: String,
    site_id: String,
    ordinal: u64,
    #[serde(default)]
    max_bytes: Option<u64>,
    #[serde(default)]
    runtime_policy: Option<String>,
}


// ---- v4 attachment / file-changes / background bash ----

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BackgroundBashOutputV4Params {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    session_id: String,
    work_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileChangesV4Params {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    session_id: String,
    target: ConversationRowTarget,
    base_revision: u64,
    base_log_epoch: String,
    #[serde(default)]
    runtime_policy: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AttachmentBeginV4Params {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    upload_id: String,
    session_id: String,
    file_name: String,
    mime: String,
    total_bytes: u64,
    total_chunks: u64,
    checksum: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AttachmentChunkV4Params {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    upload_id: String,
    session_id: String,
    chunk_index: u64,
    data_base64: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AttachmentTerminalV4Params {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    upload_id: String,
    session_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AttachmentReadV4Params {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    session_id: String,
    #[serde(rename = "ref")]
    attachment_ref: String,
    #[serde(default)]
    target: Option<ConversationRowTarget>,
    #[serde(default)]
    attachment_index: Option<u64>,
    offset: u64,
    limit: u64,
    #[serde(default)]
    runtime_policy: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AttachmentPreviewSourceV4Params {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    session_id: String,
    #[serde(rename = "ref")]
    attachment_ref: String,
    #[serde(default)]
    target: Option<ConversationRowTarget>,
    #[serde(default)]
    attachment_index: Option<u64>,
    #[serde(default)]
    runtime_policy: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConversationAttachmentReadV4Params {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    session_id: String,
    #[serde(rename = "ref")]
    attachment_ref: String,
    target: ConversationRowTarget,
    attachment_index: u64,
    offset: u64,
    limit: u64,
    #[serde(default)]
    runtime_policy: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConversationAttachmentStatV4Params {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    session_id: String,
    #[serde(rename = "ref")]
    attachment_ref: String,
    target: ConversationRowTarget,
    attachment_index: u64,
    #[serde(default)]
    runtime_policy: Option<String>,
}


#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CommandsQueryV4Params {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    commands: Vec<CommandKey>,
    #[serde(default)]
    clock: Option<bool>,
    #[serde(default)]
    runtime_policy: Option<String>,
}

/// `sendConversationCommandV4`：`clientMode` 是 Host 内部字段，renderer 传入也不采信；
/// 频道统一按可信 `desktop-continuous` 处理（S2 的远端连接身份仍由 Host 载体负责）。
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConversationCommandV4Params {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    envelope: ConversationCommandEnvelope,
}


#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AppUsageV4Params {
    range: AppUsageRange,
    #[serde(default)]
    time_zone: Option<String>,
}




#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CancelPluginOperationParams {
    operation_id: String,
}


#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PluginOperationProgressListenParams {
    operation_id: String,
}


#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RespondRuntimePreferencesParams {
    request_id: String,
    resolution: RuntimePreferencesResolutionParams,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
enum RuntimePreferencesResolutionParams {
    Resolved {
        preferences: agent_protocol::session::RuntimePreferencesResult,
    },
    Failed {
        message: String,
    },
}


/// 跨 runtime 遥测通知的订阅线程：按 method 过滤后把 `params` 作为事件载荷发出。
fn listen_process_notifications<P>(
    control: Arc<AgentControlClient>,
    method: &'static str,
    workspace_key: Option<String>,
    parse: fn(serde_json::Value) -> Option<P>,
    emit: rpc_host::EventCallback,
) -> rpc_host::Subscription
where
    P: serde::Serialize + Send + 'static,
{
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);
    std::thread::spawn(move || {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(_) => return,
        };
        runtime.block_on(async move {
            let mut receiver = control.subscribe_process_notifications();
            loop {
                if stop_flag.load(std::sync::atomic::Ordering::SeqCst) {
                    return;
                }
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_millis(50)) => {
                        if stop_flag.load(std::sync::atomic::Ordering::SeqCst) {
                            return;
                        }
                    }
                    notification = receiver.recv() => match notification {
                        Ok(notification) => {
                            if notification
                                .value
                                .get("method")
                                .and_then(serde_json::Value::as_str)
                                != Some(method)
                            {
                                continue;
                            }
                            if let Some(workspace_key) = &workspace_key {
                                if &notification.workspace_key != workspace_key {
                                    continue;
                                }
                            }
                            let Some(params) = notification.value.get("params") else {
                                continue;
                            };
                            let Some(parsed) = parse(params.clone()) else {
                                continue;
                            };
                            if let Ok(text) = serde_json::to_string(&parsed) {
                                emit(Value::Json(text));
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                    }
                }
            }
        });
    });
    Box::new(move || {
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
    })
}


#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConnectionFlowV4Params {
    #[serde(flatten)]
    workspace: WorkspaceParams,
    state: ConnectionFlowState,
}

fn not_owned() -> ChannelError {
    ChannelError::error("fault.subscription.notOwned")
}

/// 查找并校验 route 归属（workspace + topic 前缀），与 TS resolveV4UnsubscribeRoute 同口径。
fn owned_route(
    routes: &Mutex<HashMap<String, V4Route>>,
    subscription_id: &str,
    workspace_key: &str,
    topic_prefix: &str,
) -> Result<V4Route, ChannelError> {
    routes
        .lock()
        .unwrap()
        .get(subscription_id)
        .filter(|route| {
            route.workspace_key == workspace_key && route.topic.starts_with(topic_prefix)
        })
        .map(|route| V4Route {
            workspace_key: route.workspace_key.clone(),
            topic: route.topic.clone(),
            subscription_id: route.subscription_id.clone(),
            connection_id: route.connection_id.clone(),
            stop: Arc::clone(&route.stop),
        })
        .ok_or_else(not_owned)
}

async fn resync_route(
    control: &AgentControlClient,
    target: &AgentWorkspaceTarget,
    params: ResyncV4Params,
    topic_prefix: &str,
    routes: &Mutex<HashMap<String, V4Route>>,
) -> Result<Value, ChannelError> {
    let workspace_key = target.workspace_key();
    let route = owned_route(
        routes,
        &params.subscription_id,
        &workspace_key,
        topic_prefix,
    )?;
    let policy = policy_from(params.runtime_policy.as_deref())?;
    let result = control
        .resync_conversation_v4(
            target,
            ConversationResyncParams {
                topic: route.topic,
                connection_id: route.connection_id,
                subscription_id: route.subscription_id,
                base: match params.base {
                    Some(base) => Some(ResyncBase {
                        log_epoch: base.log_epoch,
                        seq: base
                            .seq
                            .as_u64()
                            .ok_or_else(|| ChannelError::error("invalid base.seq"))?,
                    }),
                    None => None,
                },
                force_snapshot: params.force_snapshot,
            },
            policy,
        )
        .await
        .map_err(control_error)?;
    json_value(&result)
}
