//! `mode-agent` 控制面 facade（按方法分组迁移）。
//!
//! 第一组先搬 hooks 预信任所需的 `workspace/hooks/trustGrant`：构造 `workspace` ref、
//! 校验两个 sha256 摘要、把 Agent 的 `{accepted, reasonCode?}` 严格解析回来。
//!
//! 行为真源：`packages/services/src/mode-agent/modeAgentService.ts` 的
//! `grantWorkspaceHookTrust` 与 `buildWorkspaceRef`。

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use agent_protocol::v4_queries::{AppUsageSnapshot, UsageStatsParams};
use agent_protocol::workspace::{ChildProcess, ChildProcessesResult};

use crate::{AgentProcessError, AgentRuntimeRegistry, WorkspaceTarget};
use mode_protocol_client::ClientError;

pub const WORKSPACE_HOOK_TRUST_GRANT_METHOD: &str = "workspace/hooks/trustGrant";

/// TS `MODE_AGENT_RUNTIME_UNAVAILABLE_CODE`：existing-only 取不到运行时时的错误码。
pub const MODE_AGENT_RUNTIME_UNAVAILABLE_CODE: &str = "MODE_AGENT_RUNTIME_UNAVAILABLE";

/// 取 client 时是否允许拉起 Agent（TS `ModeAgentRuntimePolicy`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RuntimePolicy {
    #[default]
    StartIfNeeded,
    ExistingOnly,
}

/// `ModeAgentLocalRuntimeChildProcesses`：宿主侧一个活 runtime 的子进程投影。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalRuntimeChildProcesses {
    pub pid: u32,
    pub provider: String,
    pub workspace_path: String,
    pub children: Vec<ChildProcess>,
}

#[derive(Debug, Clone)]
pub struct AgentWorkspaceTarget {
    pub workspace_path: String,
    pub workspace_identity: Option<String>,
    pub remote_session_id: Option<String>,
}

impl AgentWorkspaceTarget {
    pub fn new(workspace_path: impl Into<String>) -> Self {
        Self {
            workspace_path: workspace_path.into(),
            workspace_identity: None,
            remote_session_id: None,
        }
    }

    pub fn with_identity(mut self, identity: impl Into<String>) -> Self {
        self.workspace_identity = Some(identity.into());
        self
    }

    pub fn with_remote_session(mut self, remote_session_id: impl Into<String>) -> Self {
        self.remote_session_id = Some(remote_session_id.into());
        self
    }

    /// `workspaceIdentity?.trim() || workspacePath`
    pub fn workspace_key(&self) -> String {
        match self.workspace_identity.as_deref().map(str::trim) {
            Some(identity) if !identity.is_empty() => identity.to_string(),
            _ => self.workspace_path.clone(),
        }
    }

    pub(crate) fn registry_target(&self) -> WorkspaceTarget {
        WorkspaceTarget {
            workspace_path: self.workspace_path.clone(),
            workspace_identity: self.workspace_identity.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrantTrustReasonCode {
    WorkspaceHooksBlockedByPolicy,
    WorkspaceHooksBundleChanged,
    WorkspaceHooksSnapshotMismatch,
    WorkspaceHooksPolicyRequiresPretrust,
    WorkspaceHooksTrustStoreCorrupt,
    WorkspaceHooksConfigUnreadable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GrantTrustResult {
    pub accepted: bool,
    pub reason_code: Option<GrantTrustReasonCode>,
}

#[derive(Debug)]
pub enum ControlError {
    InvalidDigest {
        field: &'static str,
    },
    Spawn(AgentProcessError),
    Client(ClientError),
    InvalidResult(String),
    /// 调用方构造的协议参数不满足 schema 的组合约束（发出前拒绝）。
    InvalidParams(String),
    /// v4 命令被服务端否决（rejected/stale/failed），消息携带原始 ACK 摘要。
    CommandRejected(String),
    ProviderSync(String),
    /// 旧 Agent 不支持 MCP status-only；频道映射为稳定错误码
    /// `MODE_AGENT_MCP_STATUS_MODE_UNSUPPORTED`。
    McpStatusModeUnsupported,
    /// existing-only 策略下没有活进程（对应 TS `MODE_AGENT_RUNTIME_UNAVAILABLE`）。
    RuntimeUnavailable {
        workspace_key: String,
    },
}

impl std::fmt::Display for ControlError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            // 与 TS 抛 Error 的可见消息一致：Agent 的 message 原样上抛。
            Self::Client(ClientError::Server { message, .. }) => formatter.write_str(message),
            Self::Client(error) => write!(formatter, "{error}"),
            Self::Spawn(error) => write!(formatter, "{error}"),
            Self::InvalidDigest { field } => write!(
                formatter,
                "{field} must be a 64-character lowercase sha256 digest"
            ),
            Self::InvalidResult(message) => formatter.write_str(message),
            Self::InvalidParams(message) => formatter.write_str(message),
            Self::CommandRejected(message) => formatter.write_str(message),
            Self::ProviderSync(message) => formatter.write_str(message),
            // 与 TS `ModeAgentMcpStatusModeUnsupportedError` 的 message 一致。
            Self::McpStatusModeUnsupported => {
                formatter.write_str("The connected Mode Agent does not support MCP status-only refresh")
            }
            // 消息与 TS `createRuntimeUnavailableError` 一致。
            Self::RuntimeUnavailable { .. } => {
                formatter.write_str("Mode Agent runtime is not running.")
            }
        }
    }
}

impl std::error::Error for ControlError {}

impl From<AgentProcessError> for ControlError {
    fn from(error: AgentProcessError) -> Self {
        Self::Spawn(error)
    }
}

impl From<ClientError> for ControlError {
    fn from(error: ClientError) -> Self {
        Self::Client(error)
    }
}

#[derive(Clone)]
pub struct AgentControlClient {
    registry: Arc<AgentRuntimeRegistry>,
    provider_sync: crate::ProviderConfigSync,
    /// 可选的事实源；注入后每次新进程拉起都会先交付 Account Provider Config。
    provider_source: Arc<Mutex<Option<Arc<dyn crate::ProviderSource>>>>,
    /// 已交付过的 `workspaceKey -> pid`，避免每次请求重复读取配置源。
    provider_synced: Arc<Mutex<BTreeMap<String, u32>>>,
    /// v4 命令的稳定提交端标识（对应 TS host services 的进程稳定 clientId）。
    v4_client_id: String,
}

impl AgentControlClient {
    pub fn new(registry: Arc<AgentRuntimeRegistry>) -> Self {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        Self {
            registry,
            provider_sync: crate::ProviderConfigSync::new(),
            provider_source: Arc::new(Mutex::new(None)),
            provider_synced: Arc::new(Mutex::new(BTreeMap::new())),
            v4_client_id: format!("host-rust-{}-{now}", std::process::id()),
        }
    }

    /// 注入/替换 Provider 事实源。替换后清空已交付记录，下一次取 client 会重新交付。
    pub fn set_provider_source(&self, source: Option<Arc<dyn crate::ProviderSource>>) {
        *self.provider_source.lock().expect("provider source poisoned") = source;
        self.provider_synced
            .lock()
            .expect("provider sync state poisoned")
            .clear();
    }

    pub fn has_provider_source(&self) -> bool {
        self.provider_source
            .lock()
            .expect("provider source poisoned")
            .is_some()
    }

    fn provider_source(&self) -> Option<Arc<dyn crate::ProviderSource>> {
        self.provider_source
            .lock()
            .expect("provider source poisoned")
            .clone()
    }

    /// 确保某个进程已收到当前 Provider 快照。`force` 为假时按 pid 去重；
    /// `force` 为真时仍走 `ProviderConfigSync` 的 revision 去重，供 create/read 等
    /// TS 显式同步点使用。
    async fn sync_provider_for_process(
        &self,
        target: &AgentWorkspaceTarget,
        process: &crate::AgentProcess,
        force: bool,
    ) -> Result<(), ControlError> {
        let Some(source) = self.provider_source() else {
            return Ok(());
        };
        let workspace_key = target.workspace_key();
        if !force
            && self
                .provider_synced
                .lock()
                .expect("provider sync state poisoned")
                .get(&workspace_key)
                .is_some_and(|pid| *pid == process.pid())
        {
            return Ok(());
        }
        self.provider_sync
            .sync(&workspace_key, process.client(), source.as_ref())
            .await?;
        self.provider_synced
            .lock()
            .expect("provider sync state poisoned")
            .insert(workspace_key, process.pid());
        Ok(())
    }

    /// TS `ensureAccountProviderConfigSynced`：在 create/read/subscribe 等显式同步点
    /// 读取最新快照并按 revision 去重交付。
    pub async fn ensure_provider_config(
        &self,
        target: &AgentWorkspaceTarget,
    ) -> Result<(), ControlError> {
        if self.provider_source().is_none() {
            return Ok(());
        }
        let process = self
            .registry
            .get_or_spawn(&target.registry_target())
            .await?;
        self.sync_provider_for_process(target, &process, true)
            .await
    }

    /// 配置源变更后的广播：对每个活 workspace 重新交付当前快照。
    /// 没有任何活进程时为空操作，不会因此拉起 Agent。
    pub async fn refresh_provider_config(&self) -> Result<(), ControlError> {
        if self.provider_source().is_none() {
            return Ok(());
        }
        let mut first_error = None;
        for target in self.active_workspace_targets() {
            if let Err(error) = self.ensure_provider_config(&target).await {
                first_error.get_or_insert(error);
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    pub(crate) fn v4_client_id(&self) -> &str {
        &self.v4_client_id
    }

    /// 当前活进程的 workspace 列表（广播写路径使用；按 registry key 去重）。
    pub fn active_workspace_targets(&self) -> Vec<AgentWorkspaceTarget> {
        self.registry
            .active_targets()
            .into_iter()
            .map(|target| AgentWorkspaceTarget {
                workspace_path: target.workspace_path,
                workspace_identity: target.workspace_identity,
                remote_session_id: None,
            })
            .collect()
    }

    /// 只读健康快照；不拉起 Agent。没有该 workspace 的条目时返回 `None`。
    pub fn runtime_health(&self, target: &AgentWorkspaceTarget) -> Option<crate::RuntimeHealth> {
        self.registry.health(&target.registry_target())
    }

    /// `getReadOnlyClient(params, runtimePolicy)` 的 Rust 形态。
    ///
    /// - `StartIfNeeded`：复用或拉起；
    /// - `ExistingOnly`：只复用现有活进程，绝不 spawn。
    pub(crate) async fn client_for(
        &self,
        target: &AgentWorkspaceTarget,
        policy: RuntimePolicy,
    ) -> Result<Arc<crate::AgentProcess>, ControlError> {
        let process = match policy {
            RuntimePolicy::StartIfNeeded => {
                self.registry
                    .get_or_spawn(&target.registry_target())
                    .await?
            }
            RuntimePolicy::ExistingOnly => self
                .registry
                .existing_process(&target.registry_target())
                .ok_or_else(|| ControlError::RuntimeUnavailable {
                    workspace_key: target.workspace_key(),
                })?,
        };
        // **自愈**：`get_or_spawn` 只按 registry 条目判活（`live_entry` 看
        // `client.is_closed()`），而 agent 进程可能在外部被终止（实测：spawn 后
        // 6–9 秒进程消失，`try_wait()` 与 stderr EOF 都观察不到，只有 stdout EOF
        // 会让 client 进入 closed）。拿到进程后立刻复核一次：已关闭就作废该条目
        // 重新拉起，避免把 `ClientError::Closed` 原样抛给调用方（UI 侧表现为
        // "Mode Protocol client is closed"，且本次请求作废）。
        //
        // 只在 StartIfNeeded 下自愈：`ExistingOnly` 的语义是纯观察，不能因为
        // 目标不可用就偷偷 spawn（见函数文档）。
        let process = if policy == RuntimePolicy::StartIfNeeded && process.client().is_closed() {
            eprintln!(
                "agent-process: registry entry for {} is closed; respawning",
                target.workspace_key()
            );
            self.registry
                .invalidate(&target.workspace_key(), std::time::Duration::ZERO)
                .await;
            self.registry
                .get_or_spawn(&target.registry_target())
                .await?
        } else {
            process
        };
        // 只有允许拉起的路径才做 Provider 交付；existing-only 读取保持纯观察语义。
        if policy == RuntimePolicy::StartIfNeeded {
            self.sync_provider_for_process(target, &process, false)
                .await?;
        }
        Ok(process)
    }

    /// `v4/usage/stats`（全应用范围）：复用任一活 workspace runtime，不拉起新进程。
    pub async fn app_usage_stats_v4(
        &self,
        params: UsageStatsParams,
    ) -> Result<AppUsageSnapshot, ControlError> {
        let Some(target) = self.registry.first_live_target() else {
            return Err(ControlError::InvalidParams("no_active_workspace".to_owned()));
        };
        let mut workspace = AgentWorkspaceTarget::new(target.workspace_path.clone());
        if let Some(identity) = target.workspace_identity.clone() {
            workspace = workspace.with_identity(identity);
        }
        self.usage_stats_v4(&workspace, params, RuntimePolicy::ExistingOnly)
            .await
    }

    /// `collectLocalRuntimeChildProcesses`：本 Host 全部活 runtime 的 MCP 子进程清单。
    ///
    /// 观测语义：existing-only、每个 runtime 800ms 超时、失败按空 children 收敛；
    /// storage gate 尚未收到首个状态的 runtime 跳过。
    pub async fn collect_local_runtime_child_processes(
        &self,
    ) -> Vec<LocalRuntimeChildProcesses> {
        const CHILD_PROCESSES_REQUEST_TIMEOUT_MS: u64 = 800;
        let live = self.registry.live_processes();
        let mut result = Vec::with_capacity(live.len());
        for (target, process) in live {
            if process.storage_gate().is_required() && process.storage_gate().snapshot().is_none() {
                continue;
            }
            let children = process
                .client()
                .request_with_timeout(
                    "process/childProcesses",
                    None,
                    std::time::Duration::from_millis(CHILD_PROCESSES_REQUEST_TIMEOUT_MS),
                )
                .await
                .ok()
                .and_then(|response| {
                    serde_json::from_value::<ChildProcessesResult>(response).ok()
                })
                .map(|result| result.processes)
                .unwrap_or_default();
            result.push(LocalRuntimeChildProcesses {
                pid: process.pid(),
                provider: "mode-agent".to_owned(),
                workspace_path: target.workspace_path,
                children,
            });
        }
        result
    }

    /// Account Provider Config 交付；未注入源时与 TS 的「无源」分支一致，直接返回。
    pub async fn sync_account_provider_config(
        &self,
        target: &AgentWorkspaceTarget,
        source: Option<&dyn crate::ProviderSource>,
    ) -> Result<Option<crate::ProviderSyncOutcome>, ControlError> {
        let Some(source) = source else {
            return Ok(None);
        };
        let process = self
            .registry
            .get_or_spawn(&target.registry_target())
            .await?;
        self.provider_sync
            .sync(&target.workspace_key(), process.client(), source)
            .await
            .map(Some)
    }

    /// 存储启动：拉起（如需）并等待 `startup/storageState` 到 `ready`。
    /// 订阅全部 runtime 的原始通知（遥测事件面）。
    pub fn subscribe_process_notifications(
        &self,
    ) -> tokio::sync::broadcast::Receiver<crate::ProcessNotification> {
        self.registry.subscribe_process_notifications()
    }

    /// 当前是否有仍在执行的 Computer Use turn。
    pub fn has_active_cua_operation_turn(&self) -> bool {
        self.registry.has_active_cua_operation_turn()
    }

    /// 安装/清除入站反向请求处理器（对所有现有与后续 runtime 生效）。
    pub fn set_request_handler(&self, handler: mode_protocol_client::RequestHandler) {
        self.registry.set_request_handler(Some(handler));
    }

    /// 追加反向请求处理器，保留已安装的处理器。
    pub fn push_request_handler(&self, handler: mode_protocol_client::RequestHandler) {
        self.registry.push_request_handler(handler);
    }

    pub fn clear_request_handler(&self) {
        self.registry.set_request_handler(None);
    }

    /// 订阅 runtime 换代事件（`onAgentRuntimeRestarted`）。
    pub fn on_runtime_restarted(
        &self,
        listener: crate::RuntimeRestartListener,
    ) -> crate::RegistryUnsubscribe {
        self.registry.on_runtime_restarted(listener)
    }

    pub async fn prepare_storage(&self, target: &AgentWorkspaceTarget) -> Result<(), String> {
        self.registry
            .prepare_storage(&target.registry_target())
            .await
    }

    /// 现有进程的存储启动快照（不 spawn）。
    pub fn storage_startup_state(
        &self,
        target: &AgentWorkspaceTarget,
    ) -> Option<crate::StorageStartupSnapshot> {
        self.registry
            .storage_startup_state(&target.registry_target())
    }

    /// 现有 runtime 的身份（existing-only，不 spawn）。
    ///
    /// 对应 TS `getWorkspaceRuntimeIdentity` 的 existing-only 语义；调用方在 `None` 时
    /// 自行映射错误（TS 抛 `Mode agent runtime identity is unavailable.`）。
    pub fn runtime_identity(
        &self,
        target: &AgentWorkspaceTarget,
    ) -> Option<crate::RuntimeIdentity> {
        self.registry.existing_identity(&target.registry_target())
    }

    /// 关闭并移除该 workspace 的 Agent（对应 `disposeWorkspace`）。
    pub async fn dispose_workspace(
        &self,
        target: &AgentWorkspaceTarget,
        grace: std::time::Duration,
    ) {
        self.registry
            .invalidate(&target.workspace_key(), grace)
            .await;
    }

    /// 关闭全部 Agent（对应 `disposeAll`）。
    pub async fn dispose_all(&self, grace: std::time::Duration) {
        self.registry.shutdown_all(grace).await;
    }

    /// 订阅现有进程的存储状态；没有活进程时返回 `None`。
    pub fn subscribe_storage_startup(
        &self,
        target: &AgentWorkspaceTarget,
    ) -> Option<tokio::sync::watch::Receiver<Option<crate::StorageStartupState>>> {
        self.registry
            .subscribe_storage_startup(&target.registry_target())
    }

    /// `grantWorkspaceHookTrust`：没有 task/session 的 workspace 级预信任。
    /// 真正授权由 Agent 重新发现 canonical snapshot 后完成。
    pub async fn grant_workspace_hook_trust(
        &self,
        target: &AgentWorkspaceTarget,
        bundle_digest: &str,
        hook_declaration_digest: &str,
    ) -> Result<GrantTrustResult, ControlError> {
        validate_digest("bundleDigest", bundle_digest)?;
        validate_digest("hookDeclarationDigest", hook_declaration_digest)?;
        let process = self
            .registry
            .get_or_spawn(&target.registry_target())
            .await?;
        let response = process
            .client()
            .request(
                WORKSPACE_HOOK_TRUST_GRANT_METHOD,
                Some(build_grant_params(
                    target,
                    bundle_digest,
                    hook_declaration_digest,
                )),
            )
            .await?;
        parse_grant_result(&response)
    }
}

/// `buildWorkspaceRef`：`undefined` 字段省略，`workspaceKey` 恒在。
pub fn build_workspace_ref(target: &AgentWorkspaceTarget) -> Value {
    let mut object = Map::new();
    object.insert(
        "workspacePath".into(),
        Value::String(target.workspace_path.clone()),
    );
    if let Some(identity) = &target.workspace_identity {
        object.insert("workspaceIdentity".into(), Value::String(identity.clone()));
    }
    if let Some(remote_session_id) = &target.remote_session_id {
        object.insert(
            "remoteSessionId".into(),
            Value::String(remote_session_id.clone()),
        );
    }
    object.insert("workspaceKey".into(), Value::String(target.workspace_key()));
    Value::Object(object)
}

pub fn build_grant_params(
    target: &AgentWorkspaceTarget,
    bundle_digest: &str,
    hook_declaration_digest: &str,
) -> Value {
    json!({
        "workspace": build_workspace_ref(target),
        "bundleDigest": bundle_digest,
        "hookDeclarationDigest": hook_declaration_digest,
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct GrantResultWire {
    accepted: bool,
    reason_code: Option<GrantTrustReasonCode>,
}

fn parse_grant_result(value: &Value) -> Result<GrantTrustResult, ControlError> {
    let wire: GrantResultWire = serde_json::from_value(value.clone()).map_err(|error| {
        ControlError::InvalidResult(format!("invalid workspaceHookTrustGrant result: {error}"))
    })?;
    Ok(GrantTrustResult {
        accepted: wire.accepted,
        reason_code: wire.reason_code,
    })
}

fn validate_digest(field: &'static str, value: &str) -> Result<(), ControlError> {
    if value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Ok(());
    }
    Err(ControlError::InvalidDigest { field })
}
