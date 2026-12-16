//! v4 帧订阅、sessions-index 与只读 query 族（C4 T4c，裁决③「本波全量实现」）。
//!
//! - `v4/conversation/subscribe`（`conversation/<sessionId>` 与
//!   `sessions-index/<workspaceId>` 两种 topic）：ACK + 初始快照帧；conversation
//!   topic 另起 live 转发任务，把会话事件映射成行/状态增量帧。
//! - `resync`（`mode:"resume"`）/ `unsubscribe`。
//! - 只读 query：rowsRange / plans / usage / fileChanges / backgroundBashOutput /
//!   usageStats / workflow run 七查询。
//!
//! 登记差异（契约 §5.9）：createdAtSeq 用 DB sequence 近似事件 seq；cold 会话的
//! usage/contextWindow 缺省；backgroundBashOutput 恒 unavailable；fileChanges 只做
//! stale 守卫 + 空 items；sessions-index 的列表行 live upsert/remove 已接，
//! 会话内 phase/预览/后台工作投影仍未接。

use agent_protocol::v4_queries::{
    AppUsageDailyModelItem, AppUsageDailyModelUsage, AppUsageFavoriteModel, AppUsageHeatmap,
    AppUsageHeatmapCell, AppUsageHeatmapWeek, AppUsageModelUsage, AppUsageRange, AppUsageSource,
    AppUsageSummary, AppUsageToolUsage, BackgroundBashOutput, BackgroundBashOutputKind,
    BackgroundBashOutputParams, BackgroundBashOutputResult, BackgroundBashStatus,
    BackgroundBashUnavailable, BackgroundBashUnavailableKind, ConversationUsageParams,
    ConversationUsageResult, FileChangesParams, FileRewindPreviewParams, FileRewindPreviewResult,
    PlansParams, PlansResult, RewindAction, RewindSafeFile, RewindUnsafeFile, RewindUnsafeReason,
    RowsRangeParams, RowsRangeResult, UsageStatsParams, WorkflowRunEventsParams,
    WorkflowRunEventsResult, WorkflowRunSummary, WorkflowRunsQueryParams, WorkflowRunsQueryResult,
    V4_BACKGROUND_BASH_OUTPUT_METHOD, V4_CONVERSATION_FILE_CHANGES_METHOD,
    V4_CONVERSATION_PLANS_METHOD, V4_CONVERSATION_ROWS_RANGE_METHOD, V4_CONVERSATION_USAGE_METHOD,
    V4_CONVERSATION_WORKFLOW_RUNS_METHOD, V4_CONVERSATION_WORKFLOW_RUN_EVENTS_METHOD,
    V4_USAGE_STATS_METHOD,
};
use agent_protocol::v4_queries::{
    ConversationResyncParams, ConversationUnsubscribeParams, V4_CONVERSATION_RESYNC_METHOD,
    V4_CONVERSATION_UNSUBSCRIBE_METHOD,
};
use agent_protocol::v4_sessions_index::{
    SessionSummary, SessionsIndexSnapshot, SESSIONS_INDEX_TOPIC_PREFIX,
};
use agent_protocol::v4_snapshot::{GoalState, GoalStatus, SessionErrorInfo};
use agent_protocol::v4_transport::{
    ConversationSubscribeAck, ConversationSubscribeParams, ConversationSubscribeResult,
    SubscribeMode, V4ClientMode, V4_CONVERSATION_SUBSCRIBE_METHOD,
};
use serde_json::{json, Number, Value};
use std::collections::BTreeMap;

use crate::dispatch::{AgentServer, PendingV4Forward};
use crate::server::ServerError;
use crate::sessions_index::summary_from_record;
use crate::v4_projection::{build_snapshot, project_rows, ProjectedMessage};

use super::parse_params;

/// `load_projected` 的行视图：message id / role / sequence / time / data / parts。
pub(crate) type LoadedMessage = (
    String,
    String,
    Option<i64>,
    i64,
    Value,
    Vec<(String, Option<i64>, i64, Value)>,
);
/// `dwf_run` 查询行：id/toolCallId/name/updated/status/resumed/failure。
type WorkflowRunRowTuple = (
    String,
    Option<String>,
    Option<String>,
    i64,
    String,
    Option<String>,
    Option<String>,
);

// ── logEpoch / 订阅台账 ─────────────────────────────────────────────────────

fn base36(value: u128) -> String {
    const ALPHABET: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if value == 0 {
        return "0".to_string();
    }
    let mut out = Vec::new();
    let mut rest = value;
    while rest > 0 {
        out.push(ALPHABET[(rest % 36) as usize]);
        rest /= 36;
    }
    out.iter().rev().map(|byte| *byte as char).collect()
}

fn next_epoch(server: &AgentServer) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() % 0x2_0000_0000)
        .unwrap_or(0);
    format!(
        "{}-{}",
        base36(nanos),
        base36(server.v4_state().next_epoch_counter())
    )
}

fn log_epoch_for(server: &AgentServer, key: &str) -> String {
    server.v4_state().log_epoch_for(key, || next_epoch(server))
}

fn current_seq_revision(server: &AgentServer, session_id: &str) -> (u64, u64, bool) {
    match server.find_runtime(session_id) {
        Some(runtime) => (runtime.event_seq(), runtime.state_revision(), true),
        None => (0, 0, false),
    }
}

/// message/part → 投影视图（避免生命周期问题：克隆数据）。
fn load_projected(
    store: &session_store::SessionStore,
    session_id: &str,
) -> Result<Vec<LoadedMessage>, ServerError> {
    let messages = store
        .messages(session_id, None, None)
        .map_err(crate::methods::store_error)?;
    Ok(messages
        .into_iter()
        .map(|with_parts| {
            (
                with_parts.message.id.clone(),
                with_parts
                    .message
                    .data
                    .get("role")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                with_parts.message.sequence,
                with_parts.message.time_created,
                with_parts.message.data.clone(),
                with_parts
                    .parts
                    .into_iter()
                    .map(|part| (part.id, part.sequence, part.time_created, part.data))
                    .collect(),
            )
        })
        .collect())
}

fn rows_from_loaded(loaded: &[LoadedMessage]) -> Vec<agent_protocol::v4_rows::ConversationRow> {
    let projected: Vec<ProjectedMessage<'_>> = loaded
        .iter()
        .map(|(id, role, sequence, time, data, parts)| ProjectedMessage {
            id,
            role,
            sequence: *sequence,
            time_created: *time,
            data,
            parts,
        })
        .collect();
    project_rows(&projected)
}

fn projected_from_loaded(loaded: &[LoadedMessage]) -> Vec<ProjectedMessage<'_>> {
    loaded
        .iter()
        .map(|(id, role, sequence, time, data, parts)| ProjectedMessage {
            id,
            role,
            sequence: *sequence,
            time_created: *time,
            data,
            parts,
        })
        .collect()
}

fn goal_from_store(
    store: &session_store::SessionStore,
    session_id: &str,
) -> Result<Option<GoalState>, ServerError> {
    Ok(store
        .get_target(session_id)
        .map_err(crate::methods::store_error)?
        .map(|target| GoalState {
            target_id: target.target_id,
            objective: target.objective,
            summary_title: Some(Some(target.summary_title.unwrap_or_default())),
            time_used_seconds: target.time_used_seconds.max(0) as u64,
            active_run_started_at_ms: target
                .active_run_started_at
                .filter(|value| *value > 0)
                .map(|value| value as u64),
            status: match target.status.as_str() {
                "paused" => GoalStatus::Paused,
                "complete" => GoalStatus::Verified,
                "budget_limited" => GoalStatus::Failed,
                _ => GoalStatus::Active,
            },
            iteration: Number::from(1u64),
            verifications: Vec::new(),
            iterations: Vec::new(),
        }))
}

// ── subscribe（conversation + sessions-index 两种 topic）────────────────────

pub(crate) fn handle_conversation_subscribe(
    server: &AgentServer,
    params: Value,
) -> Result<Value, ServerError> {
    let params: ConversationSubscribeParams =
        parse_params(V4_CONVERSATION_SUBSCRIBE_METHOD, params)?;
    params.validate().map_err(ServerError::invalid_params)?;
    if let Some(workspace_id) = params.topic.strip_prefix(SESSIONS_INDEX_TOPIC_PREFIX) {
        return subscribe_sessions_index(server, workspace_id);
    }
    if let Some(workspace_id) =
        agent_protocol::v4_workspace_config::parse_workspace_config_topic(&params.topic)
    {
        return subscribe_workspace_config(server, workspace_id, params.client_mode);
    }
    let session_id = params.topic.strip_prefix("conversation/").ok_or_else(|| {
        ServerError::invalid_params(format!(
            "topic must be conversation/<sessionId> or {SESSIONS_INDEX_TOPIC_PREFIX}<workspaceId>: {}",
            params.topic
        ))
    })?;
    let store = server.store()?;
    let record = store
        .get_session(session_id)
        .map_err(crate::methods::store_error)?
        .ok_or_else(|| crate::methods::session_not_found(session_id))?;
    let (seq, revision, running) = current_seq_revision(server, session_id);
    let log_epoch = log_epoch_for(server, session_id);
    let loaded = load_projected(&store, session_id)?;
    let rows = rows_from_loaded(&loaded);
    let goal = goal_from_store(&store, session_id)?;
    let (provider, model) = match server.find_runtime(session_id) {
        Some(runtime) => {
            let config = runtime.config();
            (config.provider_id.clone(), config.model_id.clone())
        }
        None => (String::new(), String::new()),
    };
    let mode = super::mode_to_string(super::permission_mode(&record));
    let snapshot = build_snapshot(crate::v4_projection::SnapshotStateFacts {
        session_id,
        log_epoch: &log_epoch,
        seq,
        revision,
        title: &record.title,
        title_source: &record.title_source,
        mode: &mode,
        provider: &provider,
        model: &model,
        queue_items: Vec::new(),
        auto_drain: true,
        followup_mode: agent_protocol::v4_snapshot::FollowupMode::Queue,
        running,
        goal,
        subagents: agent_protocol::v4_snapshot::SubagentProjectionState {
            revision: 1,
            child_session_ids: subagent_children(&db_path_of(server)?, session_id),
            running: Vec::new(),
            ended_total: 0,
        },
        workflow_runs: None,
        rows,
        context_window: None,
        // 暖会话优先用 runtime 的原始文案；没有 runtime（冷启动/已退出）时回落 DB
        // 里最后一次失败。两边都无事实 → null（§5.9a）。
        last_error: server
            .find_runtime(session_id)
            .and_then(|runtime| runtime.last_error())
            .or_else(|| last_turn_error(&db_path_of(server).ok()?, session_id)),
        // 待审批项只存在于进程内的 runtime（§5.9d）；冷会话拿不到也没意义——
        // 对应的反向请求早已随连接消失。
        pending_interactions: server
            .find_runtime(session_id)
            .map(|runtime| {
                // `createdAt` 用当前时刻：事件 payload 不带它，而待审批项按定义
                // 存活时间很短（等用户答复）。排序稳定性由 requestId 兜底。
                let at = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|elapsed| elapsed.as_millis() as i64)
                    .unwrap_or(0);
                runtime
                    .pending_interactions_raw()
                    .iter()
                    .filter_map(|(_, payload)| {
                        crate::v4_projection::permission_requested_to_pending(payload, at)
                    })
                    .collect()
            })
            .unwrap_or_default(),
    });
    let subscription_id = format!(
        "sub-{}-{}-1",
        log_epoch,
        base36(server.v4_state().next_epoch_counter())
    );
    let rows_total = snapshot.rows.total_count.as_u64().unwrap_or(0);
    let cancel = server.v4_state().register_subscription(
        &subscription_id,
        session_id,
        &params.topic,
        params.client_mode,
        rows_total,
    );
    server.queue_v4_forward(crate::dispatch::PendingV4Forward::Conversation {
        session_id: session_id.to_string(),
        topic: params.topic.clone(),
        subscription_id: subscription_id.clone(),
        client_mode: params.client_mode,
        log_epoch: log_epoch.clone(),
        last_seq: seq,
        cancel,
    });
    serde_json::to_value(ConversationSubscribeResult {
        ack: ConversationSubscribeAck {
            subscription_id,
            mode: SubscribeMode::Snapshot,
            log_epoch: log_epoch.clone(),
            open_timing: Some(agent_protocol::v4_transport::ConversationOpenTiming {
                version: 1,
                session_runtime_state: Some(if running {
                    agent_protocol::v4_transport::SessionRuntimeState::Warm
                } else {
                    agent_protocol::v4_transport::SessionRuntimeState::Cold
                }),
                snapshot_row_count: Some(rows_total),
                host_prepare_ms: None,
                provider_registry_sync_ms: None,
                task_meta_read_ms: None,
                cli_request_ms: None,
                cli_bootstrap_ms: None,
                cli_session_restore_ms: None,
                initial_frame_encode_ms: None,
                cli_process_state: None,
            }),
        },
    })
    .map_err(|error| ServerError::internal(error.to_string()))
}

fn db_path_of(server: &AgentServer) -> Result<std::path::PathBuf, ServerError> {
    Ok(server.store()?.db_path().to_path_buf())
}

fn subagent_children(db_path: &Path, session_id: &str) -> Vec<String> {
    let Ok(connection) =
        rusqlite::Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
    else {
        return Vec::new();
    };
    let Ok(mut statement) =
        connection.prepare("select id from session where parent_id = ?1 order by rowid")
    else {
        return Vec::new();
    };
    statement
        .query_map([session_id], |row| row.get::<_, String>(0))
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
}

use std::path::Path;

/// 冷/暖快照的 `control.lastError`：DB 里最后一次失败的 turn。
///
/// 为什么读 DB 而不只读 runtime：`Live.last_error` 是进程内状态，随进程消失。
/// 用户重启后再打开会话，如果只靠 runtime，「上次为什么失败」就查不到——而
/// `turn_usage` 已经把 `status/error_type/error_code/completed_at` 落库了。
///
/// 口径见 `docs/specs/agent-c4-contract.md` §5.9a：
/// - 只看该会话**最后一行**失败记录（不回溯历史，避免把早已恢复的旧错误顶上来）。
/// - `turn_usage` 没存原始错误文案，因此 `message` 只能由 `error_code`/`error_type`
///   组合；这与 live 快照（有 `turn.failed` 原始 message）是已登记的信息量差异。
pub(crate) fn last_turn_error(db_path: &Path, session_id: &str) -> Option<SessionErrorInfo> {
    let connection =
        rusqlite::Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .ok()?;
    let mut statement = connection
        .prepare(
            "select error_code, error_type, completed_at from turn_usage \
             where session_id = ?1 and status = 'error' \
             order by started_at desc limit 1",
        )
        .ok()?;
    let (code, error_type, completed_at): (Option<String>, Option<String>, Option<i64>) = statement
        .query_row([session_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .ok()?;
    let code = code
        .or(error_type)
        .unwrap_or_else(|| "runtime_error".to_string());
    Some(SessionErrorInfo {
        // 文案必须说明「这是历史失败」，否则用户会以为当前这条消息刚刚失败。
        message: format!("上一次执行失败（{code}）"),
        code,
        // 落库事实里没有重试结论；按不可恢复处理，避免 UI 给出必然失败的重试入口。
        recoverable: false,
        at: Number::from(completed_at.unwrap_or(0)),
        source: agent_protocol::v4_snapshot::ErrorSource::Runtime,
        trace_id: None,
        detail: None,
        underlying_error_message: None,
        underlying_error_detail: None,
        attribution: None,
    })
}

fn subscribe_sessions_index(
    server: &AgentServer,
    workspace_id: &str,
) -> Result<Value, ServerError> {
    if workspace_id.trim().is_empty() {
        return Err(ServerError::invalid_params("workspaceId must be non-empty"));
    }
    let topic = format!("{SESSIONS_INDEX_TOPIC_PREFIX}{workspace_id}");
    let log_epoch = log_epoch_for(server, &topic);
    let subscription_id = format!(
        "six-{}-{}-1",
        log_epoch,
        base36(server.v4_state().next_epoch_counter())
    );
    let sessions = sessions_index_sessions(server, workspace_id);
    server
        .sessions_index()
        .ensure_workspace(workspace_id, &sessions);
    let sessions = server.sessions_index().snapshot(workspace_id);
    let cancel = server.v4_state().register_subscription(
        &subscription_id,
        &topic,
        &topic,
        V4ClientMode::DesktopContinuous,
        0,
    );
    server.queue_v4_forward(crate::dispatch::PendingV4Forward::SessionsIndex {
        workspace_id: workspace_id.to_string(),
        topic: topic.clone(),
        subscription_id: subscription_id.clone(),
        log_epoch: log_epoch.clone(),
        snapshot: SessionsIndexSnapshot {
            protocol_version: 1,
            workspace_id: workspace_id.to_string(),
            log_epoch: log_epoch.clone(),
            sessions,
        },
        cancel,
    });
    serde_json::to_value(ConversationSubscribeResult {
        ack: ConversationSubscribeAck {
            subscription_id,
            mode: SubscribeMode::Snapshot,
            log_epoch: log_epoch.clone(),
            open_timing: Some(agent_protocol::v4_transport::ConversationOpenTiming {
                version: 1,
                snapshot_row_count: None,
                host_prepare_ms: None,
                provider_registry_sync_ms: None,
                task_meta_read_ms: None,
                cli_request_ms: None,
                cli_bootstrap_ms: None,
                cli_session_restore_ms: None,
                initial_frame_encode_ms: None,
                cli_process_state: None,
                session_runtime_state: None,
            }),
        },
    })
    .map_err(|error| ServerError::internal(error.to_string()))
}

/// workspace-config topic：Host 用它同步 workspace 级配置目录（模型/mode/slash 命令）。
///
/// 本仓库当前只提供空目录（schema 合法）；配置目录的远端灰度不在这里重新发明。
fn subscribe_workspace_config(
    server: &AgentServer,
    workspace_id: &str,
    client_mode: agent_protocol::v4_transport::V4ClientMode,
) -> Result<Value, ServerError> {
    let workspace_id = workspace_id.trim();
    if workspace_id.is_empty() {
        return Err(ServerError::invalid_params("workspaceId must be non-empty"));
    }
    let topic = agent_protocol::v4_workspace_config::workspace_config_topic(workspace_id);
    let log_epoch = log_epoch_for(server, &topic);
    let subscription_id = format!(
        "wcfg-{}-{}-1",
        log_epoch,
        base36(server.v4_state().next_epoch_counter())
    );
    let snapshot = agent_protocol::v4_workspace_config::WorkspaceConfigSnapshot {
        protocol_version: 1,
        workspace_id: workspace_id.to_string(),
        log_epoch: log_epoch.clone(),
        config: agent_protocol::v4_workspace_config::WorkspaceConfigState {
            config_options: Vec::new(),
            slash_commands: Vec::new(),
        },
    };
    server
        .v4_state()
        .register_subscription(&subscription_id, workspace_id, &topic, client_mode, 0);
    server.queue_v4_forward(crate::dispatch::PendingV4Forward::WorkspaceConfig {
        topic: topic.clone(),
        subscription_id: subscription_id.clone(),
        log_epoch: log_epoch.clone(),
        snapshot,
        recovery: false,
    });
    serde_json::to_value(ConversationSubscribeResult {
        ack: ConversationSubscribeAck {
            subscription_id,
            mode: SubscribeMode::Snapshot,
            log_epoch,
            open_timing: None,
        },
    })
    .map_err(|error| ServerError::internal(error.to_string()))
}

fn sessions_index_sessions(server: &AgentServer, workspace_id: &str) -> Vec<SessionSummary> {
    let Ok(store) = server.store() else {
        return Vec::new();
    };
    let records = store
        .list_sessions(workspace_id, true, None)
        .unwrap_or_default();
    records
        .into_iter()
        .map(|record| {
            let mut summary = summary_from_record(&record, false);
            summary.workspace_id = workspace_id.to_string();
            summary
        })
        .collect()
}

// ── resync / unsubscribe ────────────────────────────────────────────────────

pub(crate) fn handle_conversation_resync(
    server: &AgentServer,
    params: Value,
) -> Result<Value, ServerError> {
    // 线形状按 §5.4：`{topic,connectionId,subscriptionId,base:{logEpoch,seq}}`；
    // ACK 回显同一 subscriptionId、`mode:"resume"`。
    let params: ConversationResyncParams = parse_params(V4_CONVERSATION_RESYNC_METHOD, params)?;
    let log_epoch = match &params.base {
        Some(base) => base.log_epoch.clone(),
        None => log_epoch_for(server, &params.topic),
    };
    let subscription_id = params.subscription_id.clone();
    server.v4_state().touch_subscription(&subscription_id);
    // 恢复帧必须落在原 subscription 的 live 转发上：UI 的 resync ACK 后等待
    // deliveryKind:"recovery" 的快照帧，只有 ACK 会触发 recoveryFrameTimedOut。
    if let Some(session_id) = params.topic.strip_prefix("conversation/") {
        server.queue_v4_forward(PendingV4Forward::ConversationRecovery {
            session_id: session_id.to_string(),
            topic: params.topic.clone(),
            subscription_id: subscription_id.clone(),
            log_epoch: log_epoch.clone(),
            from_seq: params.base.as_ref().map(|base| base.seq).unwrap_or(0),
        });
    } else if let Some(workspace_id) =
        agent_protocol::v4_workspace_config::parse_workspace_config_topic(&params.topic)
    {
        let snapshot = agent_protocol::v4_workspace_config::WorkspaceConfigSnapshot {
            protocol_version: 1,
            workspace_id: workspace_id.to_string(),
            log_epoch: log_epoch.clone(),
            config: agent_protocol::v4_workspace_config::WorkspaceConfigState {
                config_options: Vec::new(),
                slash_commands: Vec::new(),
            },
        };
        server.queue_v4_forward(PendingV4Forward::WorkspaceConfig {
            topic: params.topic.clone(),
            subscription_id: subscription_id.clone(),
            log_epoch: log_epoch.clone(),
            snapshot,
            recovery: true,
        });
    }
    serde_json::to_value(ConversationSubscribeResult {
        ack: ConversationSubscribeAck {
            subscription_id,
            mode: SubscribeMode::Resume,
            log_epoch,
            open_timing: None,
        },
    })
    .map_err(|error| ServerError::internal(error.to_string()))
}

pub(crate) fn handle_conversation_unsubscribe(
    server: &AgentServer,
    params: Value,
) -> Result<Value, ServerError> {
    let params: ConversationUnsubscribeParams =
        parse_params(V4_CONVERSATION_UNSUBSCRIBE_METHOD, params)?;
    let _ = params.connection_id;
    // 先按 subscriptionId 精确取消；缺失/不匹配时再按 topic 兜底（旧客户端）。
    if !server
        .v4_state()
        .cancel_subscription(&params.subscription_id)
    {
        server.v4_state().drop_subscription_by_topic(&params.topic);
    }
    serde_json::to_value(json!({})).map_err(|error| ServerError::internal(error.to_string()))
}

// ── 行投影 query 族 ─────────────────────────────────────────────────────────

fn projection_facts(
    server: &AgentServer,
    session_id: &str,
) -> Result<
    (
        std::sync::Arc<session_store::SessionStore>,
        String,
        u64,
        u64,
        bool,
    ),
    ServerError,
> {
    let store = server.store()?;
    store
        .get_session(session_id)
        .map_err(crate::methods::store_error)?
        .ok_or_else(|| crate::methods::session_not_found(session_id))?;
    let (seq, revision, running) = current_seq_revision(server, session_id);
    Ok((
        store,
        log_epoch_for(server, session_id),
        seq,
        revision,
        running,
    ))
}

pub(crate) fn handle_rows_range(server: &AgentServer, params: Value) -> Result<Value, ServerError> {
    let params: RowsRangeParams = parse_params(V4_CONVERSATION_ROWS_RANGE_METHOD, params)?;
    let (store, log_epoch, seq, revision, _running) = projection_facts(server, &params.session_id)?;
    let limit = params.limit.as_u64().unwrap_or(0);
    if limit == 0 || limit > agent_protocol::v4_queries::ROWS_RANGE_MAX_LIMIT {
        return Err(ServerError::invalid_params(format!(
            "limit 必须是 1..={} 的整数",
            agent_protocol::v4_queries::ROWS_RANGE_MAX_LIMIT
        )));
    }
    let loaded = load_projected(&store, &params.session_id)?;
    let rows = rows_from_loaded(&loaded);
    eprintln!(
        "[dbg] rows_range loaded={} rows={}",
        loaded.len(),
        rows.len()
    );
    let before = params.before_row_id.as_ref().and_then(Number::as_u64);
    let eligible: Vec<&agent_protocol::v4_rows::ConversationRow> = rows
        .iter()
        .filter(|row| {
            let row_id = row_base(row).row_id.as_u64().unwrap_or(0);
            before.is_none_or(|before| row_id < before)
        })
        .collect();
    let skipped = eligible.len().saturating_sub(limit as usize);
    let window: Vec<_> = eligible.into_iter().skip(skipped).cloned().collect();
    let has_more = skipped > 0;
    serde_json::to_value(RowsRangeResult {
        rows: window,
        at_seq: Number::from(seq),
        at_revision: Number::from(revision),
        at_log_epoch: log_epoch,
        has_more,
    })
    .map_err(|error| ServerError::internal(error.to_string()))
}

fn row_base(row: &agent_protocol::v4_rows::ConversationRow) -> &agent_protocol::v4_rows::RowBase {
    match row {
        agent_protocol::v4_rows::ConversationRow::TurnHeader(row) => &row.base,
        agent_protocol::v4_rows::ConversationRow::UserInput(row) => &row.base,
        agent_protocol::v4_rows::ConversationRow::AssistantText(row) => &row.base,
        agent_protocol::v4_rows::ConversationRow::Reasoning(row) => &row.base,
        agent_protocol::v4_rows::ConversationRow::ToolCall(row) => &row.base,
        agent_protocol::v4_rows::ConversationRow::Artifact(row) => &row.base,
        agent_protocol::v4_rows::ConversationRow::Subagent(row) => &row.base,
        agent_protocol::v4_rows::ConversationRow::HookInvocation(row) => &row.base,
        agent_protocol::v4_rows::ConversationRow::TimelineMarker(row) => &row.base,
    }
}

pub(crate) fn handle_plans(server: &AgentServer, params: Value) -> Result<Value, ServerError> {
    let params: PlansParams = parse_params(V4_CONVERSATION_PLANS_METHOD, params)?;
    let (store, log_epoch, seq, _revision, _running) =
        projection_facts(server, &params.session_id)?;
    let loaded = load_projected(&store, &params.session_id)?;
    let rows = rows_from_loaded(&loaded);
    // 终态 ExitPlanMode 的 toolCall 行（rowId 降序）；本波不产 Plan Mode 工具面。
    let plans = rows
        .into_iter()
        .filter_map(|row| match row {
            agent_protocol::v4_rows::ConversationRow::ToolCall(tool)
                if tool.tool_name == "ExitPlanMode" =>
            {
                Some(tool)
            }
            _ => None,
        })
        .rev()
        .collect();
    serde_json::to_value(PlansResult {
        plans,
        at_seq: Number::from(seq),
        at_log_epoch: log_epoch,
    })
    .map_err(|error| ServerError::internal(error.to_string()))
}

pub(crate) fn handle_usage(server: &AgentServer, params: Value) -> Result<Value, ServerError> {
    let params: ConversationUsageParams = parse_params(V4_CONVERSATION_USAGE_METHOD, params)?;
    let db_path = db_path_of(server)?;
    let connection =
        rusqlite::Connection::open_with_flags(&db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|error| ServerError::internal(error.to_string()))?;
    let mut statement = connection
        .prepare(
            "select coalesce(sum(computed_total_tokens),0), coalesce(sum(input_tokens),0), \
             coalesce(sum(output_tokens),0), coalesce(sum(reasoning_tokens),0), \
             coalesce(sum(cache_creation_input_tokens),0), coalesce(sum(cache_read_input_tokens),0), \
             coalesce(sum(model_request_count),0), \
             sum(case when status='error' then 1 else 0 end) \
             from turn_usage where session_id = ?1",
        )
        .map_err(|error| ServerError::internal(error.to_string()))?;
    let (total, input, output, reasoning, cache_creation, cache_read, requests, errors): (
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
    ) = statement
        .query_row([params.session_id.as_str()], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
                row.get(7)?,
            ))
        })
        .unwrap_or((0, 0, 0, 0, 0, 0, 0, 0));
    let mut baseline_statement = connection
        .prepare(
            "select query_source, coalesce(sum(input_tokens),0) from model_usage \
             where session_id = ?1 group by query_source",
        )
        .map_err(|error| ServerError::internal(error.to_string()))?;
    let baselines: Vec<(String, i64)> = baseline_statement
        .query_map([params.session_id.as_str()], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default();
    serde_json::to_value(ConversationUsageResult {
        session_id: params.session_id,
        total_tokens: total.max(0) as u64,
        input_tokens: input.max(0) as u64,
        output_tokens: output.max(0) as u64,
        reasoning_tokens: reasoning.max(0) as u64,
        cache_creation_tokens: cache_creation.max(0) as u64,
        cache_read_tokens: cache_read.max(0) as u64,
        model_request_count: requests.max(0) as u64,
        model_error_count: errors.max(0) as u64,
        input_baseline_by_source: baselines
            .into_iter()
            .map(|(source, tokens)| (source, tokens.max(0) as u64))
            .collect(),
    })
    .map_err(|error| ServerError::internal(error.to_string()))
}

pub(crate) fn handle_file_changes(
    server: &AgentServer,
    params: Value,
) -> Result<Value, ServerError> {
    let params: FileChangesParams = parse_params(V4_CONVERSATION_FILE_CHANGES_METHOD, params)?;
    let current = log_epoch_for(server, &params.session_id);
    if params.base_log_epoch.trim() != current {
        return Err(ServerError::rpc(
            -32603,
            "proto.staleLogEpoch",
            Some(serde_json::json!({ "name": "Error" })),
        ));
    }
    let target_turn = turn_target(server, &params.session_id, &params.target)?;
    let store = server.store()?;
    let loaded = load_projected(&store, &params.session_id)?;
    let projected = projected_from_loaded(&loaded);
    serde_json::to_value(crate::v4_projection::file_changes_for_turn(
        &projected,
        &target_turn,
    ))
    .map_err(|error| ServerError::internal(error.to_string()))
}

/// 校验 `ConversationRowTarget` 并返回该行的 `turnId`。
///
/// 观察：fileChanges 的 target 必须是当前投影里的 turnHeader 行；否则
/// `-32603 proto.staleTarget`（黑盒探针 `probe-v4-target.mts`）。
fn turn_target(
    server: &AgentServer,
    session_id: &str,
    target: &agent_protocol::v4_queries::ConversationRowTarget,
) -> Result<String, ServerError> {
    let store = server.store()?;
    let loaded = load_projected(&store, session_id)?;
    let rows = rows_from_loaded(&loaded);
    let expected_entity = target.entity_id.as_str();
    for row in rows {
        if let agent_protocol::v4_rows::ConversationRow::TurnHeader(header) = row {
            if header.base.row_id.as_u64() == Some(target.row_id)
                && header.base.entity_id.as_deref() == Some(expected_entity)
            {
                return Ok(header.base.turn_id);
            }
        }
    }
    Err(ServerError::rpc(
        -32603,
        "proto.staleTarget",
        Some(serde_json::json!({ "name": "Error" })),
    ))
}

pub(crate) fn handle_file_rewind_preview(
    server: &AgentServer,
    params: Value,
) -> Result<Value, ServerError> {
    let params: FileRewindPreviewParams = parse_params(
        crate::methods::V4_CONVERSATION_FILE_REWIND_PREVIEW_METHOD,
        params,
    )?;
    let current = log_epoch_for(server, &params.session_id);
    if params.base_log_epoch.trim() != current {
        return Err(ServerError::rpc(
            -32603,
            "proto.staleLogEpoch",
            Some(serde_json::json!({ "name": "Error" })),
        ));
    }
    let target_turn = turn_target(server, &params.session_id, &params.target)?;
    let store = server.store()?;
    let loaded = load_projected(&store, &params.session_id)?;
    let projected = projected_from_loaded(&loaded);
    let changes = crate::v4_projection::file_changes_for_turn(&projected, &target_turn);
    let mut safe_files = Vec::new();
    let mut unsafe_files = Vec::new();
    for item in changes.items {
        // 新建文件的唯一 Write 可安全回退为删除；其余文件没有基线快照，标记
        // `checkpoint_missing`（本波不落 git checkpoint，登记差异）。
        let created_only =
            item.write_count == 1 && item.tool_names.as_slice() == ["Write"] && item.deletions == 0;
        if created_only {
            safe_files.push(RewindSafeFile {
                action: RewindAction::Delete,
                operation_count: item.write_count,
                path: item.path,
                tool_names: item.tool_names,
            });
        } else {
            unsafe_files.push(RewindUnsafeFile {
                current_hash: None,
                expected_hash: None,
                message: Some("No checkpoint is available for this file".to_string()),
                operation_count: item.write_count,
                path: item.path,
                reason: RewindUnsafeReason::CheckpointMissing,
                tool_names: item.tool_names,
            });
        }
    }
    let can_apply = unsafe_files.is_empty() && !safe_files.is_empty();
    serde_json::to_value(FileRewindPreviewResult {
        can_apply,
        ignored_files: Vec::new(),
        safe_files,
        unsafe_files,
    })
    .map_err(|error| ServerError::internal(error.to_string()))
}

pub(crate) fn handle_background_bash_output(
    server: &AgentServer,
    params: Value,
) -> Result<Value, ServerError> {
    let params: BackgroundBashOutputParams =
        parse_params(V4_BACKGROUND_BASH_OUTPUT_METHOD, params)?;
    // existing-only：只读活跃 runtime 的 TaskRegistry，不拉起进程。
    let snapshot = server
        .find_runtime(&params.session_id)
        .and_then(|runtime| runtime.background_task_snapshot(&params.work_id));
    let Some(snapshot) = snapshot else {
        return serde_json::to_value(BackgroundBashOutputResult::Unavailable(
            BackgroundBashUnavailable {
                kind: BackgroundBashUnavailableKind::Unavailable,
                work_id: params.work_id,
                code: None,
            },
        ))
        .map_err(|error| ServerError::internal(error.to_string()));
    };
    let status = match snapshot.status {
        agent_core::TaskStatus::Running => BackgroundBashStatus::Running,
        agent_core::TaskStatus::Completed => BackgroundBashStatus::Completed,
        agent_core::TaskStatus::Failed => BackgroundBashStatus::Failed,
        agent_core::TaskStatus::Cancelled => BackgroundBashStatus::Cancelled,
    };
    serde_json::to_value(BackgroundBashOutputResult::Output(BackgroundBashOutput {
        kind: BackgroundBashOutputKind::Output,
        work_id: params.work_id,
        status,
        output: snapshot.output,
        truncated: false,
        output_path: snapshot.output_path.display().to_string(),
    }))
    .map_err(|error| ServerError::internal(error.to_string()))
}

// ── usageStats ──────────────────────────────────────────────────────────────

fn day_of(ms: i64) -> String {
    data_root::iso8601_utc(ms)
        .split('T')
        .next()
        .unwrap_or("")
        .to_string()
}

/// heatmap cell 的 4 档温度（0–4）。
///
/// 以**窗口内峰值**为分母而非固定阈值：新用户一天几百 token 与重度用户一天几十万
/// token 都应有可区分的热度。峰值为 0（无数据）时统一 0。
fn heat_level(tokens: i64, peak: i64) -> u8 {
    if tokens <= 0 || peak <= 0 {
        return 0;
    }
    // 25% / 50% / 75% 三档切分，向上取整避免「有一点点用量却显示最浅」。
    let ratio = tokens as f64 / peak as f64;
    if ratio >= 0.75 {
        4
    } else if ratio >= 0.5 {
        3
    } else if ratio >= 0.25 {
        2
    } else {
        1
    }
}

/// 连续天数。`current = true` 时从今天往回数（今天没用过则从昨天起算，
/// 符合「连续使用」的常见语义）；`false` 时返回窗口内最长连续区间。
fn streak_days(by_day: &BTreeMap<String, (i64, i64, i64)>, now_ms: i64, current: bool) -> i64 {
    if by_day.is_empty() {
        return 0;
    }
    let days: Vec<&String> = by_day.keys().collect();
    if !current {
        // 最长连续：按日期升序扫描，相邻相差 1 天则累加。
        let mut longest = 1i64;
        let mut run = 1i64;
        for pair in days.windows(2) {
            if day_gap_days(pair[0], pair[1]) == 1 {
                run += 1;
                longest = longest.max(run);
            } else {
                run = 1;
            }
        }
        return longest;
    }
    // 当前连续：从今天（或昨天）开始往前数。
    let today = day_of(now_ms);
    let yesterday = day_of(now_ms - 86_400_000);
    let Some(last) = days.last() else {
        return 0;
    };
    if **last != today && **last != yesterday {
        return 0;
    }
    let mut streak = 1i64;
    let mut cursor = (*last).clone();
    for day in days.iter().rev().skip(1) {
        if day_gap_days(day, &cursor) == 1 {
            streak += 1;
            cursor = (*day).clone();
        } else {
            break;
        }
    }
    streak
}

/// 两个 `YYYY-MM-DD` 之间相差的天数（后者减前者）；解析失败返回 -1。
///
/// 不引入日期库：用 Howard Hinnant 的 `days_from_civil` 公历算法，
/// 只依赖 `YYYY-MM-DD` 三个整数。
fn day_gap_days(earlier: &str, later: &str) -> i64 {
    fn to_ymd(day: &str) -> Option<(i64, i64, i64)> {
        let mut parts = day.split('-');
        Some((
            parts.next()?.parse().ok()?,
            parts.next()?.parse().ok()?,
            parts.next()?.parse().ok()?,
        ))
    }
    fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
        // Howard Hinnant 的 days_from_civil（公历）。
        let year = if month <= 2 { year - 1 } else { year };
        let era = if year >= 0 { year } else { year - 399 } / 400;
        let yoe = year - era * 400;
        let mp = (month + 9) % 12;
        let doy = (153 * mp + 2) / 5 + day - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + doe - 719_468
    }
    match (to_ymd(earlier), to_ymd(later)) {
        (Some((y1, m1, d1)), Some((y2, m2, d2))) => {
            days_from_civil(y2, m2, d2) - days_from_civil(y1, m1, d1)
        }
        _ => -1,
    }
}

pub(crate) fn handle_usage_stats(
    server: &AgentServer,
    params: Value,
) -> Result<Value, ServerError> {
    let params: UsageStatsParams = parse_params(V4_USAGE_STATS_METHOD, params)?;
    let db_path = db_path_of(server)?;
    let connection =
        rusqlite::Connection::open_with_flags(&db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|error| ServerError::internal(error.to_string()))?;
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0);
    let range_days: i64 = match params.range {
        AppUsageRange::SevenDays => 7,
        AppUsageRange::ThirtyDays => 30,
        AppUsageRange::All => i64::MAX / 2,
    };
    let since = if range_days > now_ms / 86_400_000 {
        0
    } else {
        now_ms - range_days * 86_400_000
    };
    // model_usage 聚合（按模型，跨天合计）。按天的分解走下面的 `daily_model_rows`
    // ——两者是不同的问题，不能拿 `min(started_at)` 冒充日期。
    let mut model_statement = connection
        .prepare(
            "select model_id, coalesce(sum(computed_total_tokens),0), coalesce(sum(input_tokens),0), \
             coalesce(sum(output_tokens),0), count(*) from model_usage \
             where started_at >= ?1 group by model_id",
        )
        .map_err(|error| ServerError::internal(error.to_string()))?;
    let model_rows: Vec<(Option<String>, i64, i64, i64, i64)> = model_statement
        .query_map([since], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default();
    let total_model_tokens: i64 = model_rows.iter().map(|(_, tokens, ..)| *tokens).sum();
    // 按「天 + 模型」的真实分解（`dailyModelUsage` 的数据源）。
    //
    // 原实现直接拿 `model_rows` 的 `min(started_at)` 当日期——那是「该模型最早一次
    // 请求发生在哪天」，不是「这些 token 发生在哪天」。一个模型跨多天使用时，
    // 趋势图只会有 1 个点且日期是错的（§5.9a 的遗留）。
    let mut daily_model_statement = connection
        .prepare(
            "select strftime('%Y-%m-%d', started_at/1000, 'unixepoch'), model_id, \
             coalesce(sum(computed_total_tokens),0) from model_usage \
             where started_at >= ?1 group by 1, model_id order by 1, model_id",
        )
        .map_err(|error| ServerError::internal(error.to_string()))?;
    let daily_model_rows: Vec<(String, Option<String>, i64)> = daily_model_statement
        .query_map([since], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default();
    // turn_usage 是**普通 turn** 的用量真源（每个 turn 恒有一行；`model_usage`
    // 只有 goal/compact 路径写）。2026-12-16 修的缺陷：summary 只读 model_usage，
    // 于是用真实 provider 跑完一次普通对话后「累计 Token 数」仍是 0（实测 2385 → 0）。
    //
    // 分组口径：**按会话**（下面的 `total_sessions`/`active_days`/连续天数都按会话
    // 与按日聚合）。原 SQL 把 `session_id`、`started_at` 裸列与聚合函数混用且漏写
    // `group by`，SQLite 语义是「任选一行」——多会话时 `turn_rows` 恒只有 1 条，
    // `total_turns`/`active_days` 全部失真。
    let mut turn_statement = connection
        .prepare(
            "select coalesce(sum(computed_total_tokens),0), count(*), \
             sum(case when status='error' then 1 else 0 end), coalesce(avg(duration_ms),0), \
             coalesce(max(duration_ms),0), session_id, min(started_at) from turn_usage \
             where started_at >= ?1 group by session_id",
        )
        .map_err(|error| ServerError::internal(error.to_string()))?;
    let turn_rows: Vec<(i64, i64, i64, f64, i64, String, i64)> = turn_statement
        .query_map([since], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
            ))
        })
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default();
    // 全窗口的 token/缓存/推理汇总（与 `GROUP BY session_id` 的那条查询分开：
    // 每条 turn_rows 只带自己会话的 sum，跨会话总量必须再整体求和一次）。
    let (turn_total_tokens, turn_input, turn_output, turn_reasoning, turn_cache_creation, turn_cache_read, turn_errors): (i64, i64, i64, i64, i64, i64, i64) = connection
        .prepare(
            "select coalesce(sum(computed_total_tokens),0), coalesce(sum(input_tokens),0), \
             coalesce(sum(output_tokens),0), coalesce(sum(reasoning_tokens),0), \
             coalesce(sum(cache_creation_input_tokens),0), coalesce(sum(cache_read_input_tokens),0), \
             coalesce(sum(case when status='error' then 1 else 0 end),0) \
             from turn_usage where started_at >= ?1",
        )
        .and_then(|mut statement| {
            statement.query_row([since], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            })
        })
        .unwrap_or((0, 0, 0, 0, 0, 0, 0));
    // 按日 token（heatmap 与 peakDayTokens 的真源）。原实现从 model_usage 取，
    // 普通 turn 下恒为空 → heatmap 的 totalTokens/峰值永远是 0。
    let mut day_statement = connection
        .prepare(
            "select coalesce(sum(computed_total_tokens),0), count(*), \
             coalesce(sum(tool_call_count),0), strftime('%Y-%m-%d', started_at/1000, 'unixepoch') \
             from turn_usage where started_at >= ?1 group by 4",
        )
        .map_err(|error| ServerError::internal(error.to_string()))?;
    let day_rows: Vec<(i64, i64, i64, String)> = day_statement
        .query_map([since], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default();
    let mut tool_statement = connection
        .prepare(
            "select tool_name, count(*), sum(case when status='error' then 1 else 0 end), \
             coalesce(avg(duration_ms),0) from tool_usage where started_at >= ?1 group by tool_name",
        )
        .map_err(|error| ServerError::internal(error.to_string()))?;
    let tool_rows: Vec<(String, i64, i64, f64)> = tool_statement
        .query_map([since], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default();
    let total_sessions = turn_rows
        .iter()
        .map(|(_, _, _, _, _, session_id, _)| session_id.clone())
        .collect::<std::collections::BTreeSet<_>>()
        .len() as i64;
    let total_turns: i64 = turn_rows.iter().map(|(_, count, ..)| *count).sum();
    let tool_calls: i64 = tool_rows.iter().map(|(_, calls, _, _)| *calls).sum();
    let tool_errors: i64 = tool_rows.iter().map(|(_, _, errors, _)| *errors).sum();
    let _model_requests: i64 = model_rows.iter().map(|(.., count, _)| *count).sum();
    // 模型错误取 turn 失败数：`model_usage` 对普通 turn 恒空，拿它算 modelErrors
    // 永远是 0（§5.9a）。
    let model_errors = turn_errors;
    // token 三元组以 turn_usage 为准，`model_usage` 只作补充（goal/compact 路径
    // 不写 turn_usage 的独立 span 时才需要）。两者都算会重复计数，因此**互斥**：
    // 有 turn 事实用 turn，没有才退回 model_usage。
    let (input_tokens, output_tokens) = if turn_total_tokens > 0 || total_turns > 0 {
        (turn_input, turn_output)
    } else {
        (
            model_rows.iter().map(|(_, _, input, ..)| *input).sum(),
            model_rows.iter().map(|(_, _, _, output, ..)| *output).sum(),
        )
    };
    let total_tokens = if turn_total_tokens > 0 || total_turns > 0 {
        turn_total_tokens
    } else {
        total_model_tokens
    };
    // heatmap：按日聚合（`day_rows` 来自 turn_usage）。原实现走 model_usage，
    // 普通 turn 下恒空 → totalTokens 与峰值永远 0（§5.9a）。
    let mut turn_by_day: BTreeMap<String, (i64, i64, i64)> = BTreeMap::new();
    for (tokens, turns, tools, day) in &day_rows {
        let entry = turn_by_day.entry(day.clone()).or_insert((0, 0, 0));
        entry.0 += *tokens;
        entry.1 += *turns;
        entry.2 += *tools;
    }
    let (start_date, end_date) = if params.range == AppUsageRange::All {
        (None, None)
    } else {
        (Some(day_of(since)), Some(day_of(now_ms)))
    };
    // 峰值要在 heatmap 之前算：cell.level 以窗口内峰值为分母（见 `heat_level`）。
    let peak_day = turn_by_day
        .values()
        .map(|(tokens, _, _)| *tokens)
        .max()
        .unwrap_or(0);
    let mut weeks: Vec<AppUsageHeatmapWeek> = Vec::new();
    if let (Some(start), Some(end)) = (&start_date, &end_date) {
        // 简化：按出现过的日期逐日给 cell（协议允许缺失日为 null）。
        let mut week_index = 0i64;
        let mut buffer: Vec<Option<AppUsageHeatmapCell>> = Vec::new();
        for day in &turn_by_day {
            if day.0.as_str() < start.as_str() || day.0.as_str() > end.as_str() {
                continue;
            }
            if buffer.len() == 7 {
                weeks.push(AppUsageHeatmapWeek {
                    week_index: Number::from(week_index),
                    days: std::mem::take(&mut buffer),
                });
                week_index += 1;
            }
            buffer.push(Some(AppUsageHeatmapCell {
                date: day.0.clone(),
                level: heat_level(day.1 .0, peak_day),
                total_tokens: Number::from(day.1 .0),
                turn_count: Number::from(day.1 .1),
                tool_call_count: Number::from(day.1 .2),
            }));
        }
        if !buffer.is_empty() {
            weeks.push(AppUsageHeatmapWeek {
                week_index: Number::from(week_index),
                days: buffer,
            });
        }
    }
    let days_active = turn_by_day.len() as i64;
    let favorite =
        model_rows
            .iter()
            .max_by_key(|(_, tokens, ..)| *tokens)
            .map(|(model_id, tokens, ..)| AppUsageFavoriteModel {
                model_id: model_id.clone(),
                total_tokens: Number::from(*tokens),
                share: Number::from(if total_model_tokens > 0 {
                    ((*tokens as f64) / (total_model_tokens as f64) * 1000.0).round() as i64
                } else {
                    0
                }),
            });
    let generated_at = Number::from(now_ms);
    let summary = AppUsageSummary {
        total_tokens: Number::from(total_tokens),
        input_tokens: Number::from(input_tokens),
        output_tokens: Number::from(output_tokens),
        reasoning_tokens: Number::from(turn_reasoning),
        cache_creation_tokens: Number::from(turn_cache_creation),
        cache_read_tokens: Number::from(turn_cache_read),
        // 命中率 = 缓存读 / (缓存读 + 输入)；两边都为 0 时报 0 而不是除零。
        cache_hit_rate: Number::from(if turn_cache_read + turn_input > 0 {
            (turn_cache_read * 1000) / (turn_cache_read + turn_input)
        } else {
            0
        }),
        total_sessions: Number::from(total_sessions),
        total_turns: Number::from(total_turns),
        tool_call_count: Number::from(tool_calls),
        tool_error_rate: Number::from(if tool_calls > 0 {
            tool_errors * 1000 / tool_calls
        } else {
            0
        }),
        model_error_rate: Number::from(if total_turns > 0 {
            model_errors * 1000 / total_turns
        } else {
            0
        }),
        avg_time_to_first_token_ms: None,
        // 跨会话平均时长：按 turn 总数加权（原实现取 `turn_rows.first()`，
        // 只是某一个会话的平均值，多会话时失真）。
        avg_turn_duration_ms: if total_turns > 0 {
            Some(Number::from(
                turn_rows
                    .iter()
                    .map(|(_, count, _, avg, ..)| *avg * (*count as f64))
                    .sum::<f64>() as i64
                    / total_turns,
            ))
        } else {
            None
        },
        active_days: Number::from(days_active),
        current_streak_days: Number::from(streak_days(&turn_by_day, now_ms, true)),
        longest_session_ms: Number::from(
            turn_rows
                .iter()
                .map(|(_, _, _, _, longest, _, _)| *longest)
                .max()
                .unwrap_or(0),
        ),
        // 最长连续天数必须真的算连续区间，不能再用 `days_active.min(1)` 把任何
        // 多日使用都压成 1（§5.9a）。
        longest_streak_days: Number::from(streak_days(&turn_by_day, now_ms, false)),
        peak_day_tokens: Number::from(peak_day),
        favorite_model: favorite,
    };
    serde_json::to_value(agent_protocol::v4_queries::AppUsageSnapshot {
        range: params.range,
        generated_at,
        time_zone: params
            .time_zone
            .clone()
            .unwrap_or_else(|| "UTC".to_string()),
        source: AppUsageSource::AgentDb,
        summary,
        heatmap: AppUsageHeatmap {
            start_date,
            end_date,
            max_tokens: Number::from(peak_day),
            weeks,
        },
        // 按天分组：同一天多个模型合并成一个 `dailyModelUsage` 项（协议形状就是
        // 「date + models[]」），不同天各一项。
        daily_model_usage: {
            let mut by_day: BTreeMap<String, Vec<AppUsageDailyModelItem>> = BTreeMap::new();
            for (day, model_id, tokens) in &daily_model_rows {
                by_day.entry(day.clone()).or_default().push(AppUsageDailyModelItem {
                    model_id: model_id.clone(),
                    total_tokens: Number::from(*tokens),
                });
            }
            by_day
                .into_iter()
                .map(|(date, models)| AppUsageDailyModelUsage { date, models })
                .collect()
        },
        models: model_rows
            .iter()
            .map(
                |(model_id, tokens, input, output, count)| AppUsageModelUsage {
                    model_id: model_id.clone(),
                    total_tokens: Number::from(*tokens),
                    input_tokens: Number::from(*input),
                    output_tokens: Number::from(*output),
                    request_count: Number::from(*count),
                    share: Number::from(if total_model_tokens > 0 {
                        ((*tokens as f64) / (total_model_tokens as f64) * 1000.0).round() as i64
                    } else {
                        0
                    }),
                },
            )
            .collect(),
        tools: tool_rows
            .iter()
            .map(
                |(tool_name, calls, errors, avg_duration)| AppUsageToolUsage {
                    tool_name: tool_name.clone(),
                    call_count: Number::from(*calls),
                    error_count: Number::from(*errors),
                    error_rate: Number::from(if *calls > 0 { errors * 1000 / calls } else { 0 }),
                    avg_duration_ms: Some(Number::from(*avg_duration as i64)),
                },
            )
            .collect(),
    })
    .map_err(|error| ServerError::internal(error.to_string()))
}

// ── workflow run 查询族 ─────────────────────────────────────────────────────

fn open_read_db(server: &AgentServer) -> Result<rusqlite::Connection, ServerError> {
    rusqlite::Connection::open_with_flags(
        db_path_of(server)?,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .map_err(|error| ServerError::internal(error.to_string()))
}

pub(crate) fn handle_workflow_runs(
    server: &AgentServer,
    params: Value,
) -> Result<Value, ServerError> {
    let params: WorkflowRunsQueryParams =
        parse_params(V4_CONVERSATION_WORKFLOW_RUNS_METHOD, params)?;
    let connection = open_read_db(server)?;
    let mut statement = connection
        .prepare(
            "select id, tool_call_id, name, time_updated, status, resumed_from, failure_json \
             from dwf_run where parent_session_id = ?1 order by time_updated desc",
        )
        .map_err(|error| ServerError::internal(error.to_string()))?;
    let rows: Vec<WorkflowRunRowTuple> = statement
        .query_map([params.session_id.as_str()], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
            ))
        })
        .map(|rows| rows.flatten().collect())
        .map_err(|error| ServerError::internal(error.to_string()))?;
    let runs = rows
        .into_iter()
        .take(params.limit.unwrap_or(20).clamp(1, 64) as usize)
        .map(
            |(run_id, tool_call_id, label, updated_at, status, resumed_from, failure_json)| {
                let failure: Option<Value> =
                    failure_json.and_then(|raw| serde_json::from_str(&raw).ok());
                WorkflowRunSummary {
                    run_id,
                    tool_call_id,
                    label,
                    updated_at: Some(updated_at.max(0) as u64),
                    status: workflow_status(&status),
                    stop_reason: None,
                    resumed_from,
                    superseded_by: None,
                    failure_code: failure
                        .as_ref()
                        .and_then(|value| value.get("code"))
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    failure_message: failure
                        .as_ref()
                        .and_then(|value| value.get("message"))
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    resumable: false,
                }
            },
        )
        .collect();
    serde_json::to_value(WorkflowRunsQueryResult { runs })
        .map_err(|error| ServerError::internal(error.to_string()))
}

fn workflow_status(status: &str) -> agent_protocol::v4_workflow_runs::WorkflowRunStatus {
    match status {
        "pending" => agent_protocol::v4_workflow_runs::WorkflowRunStatus::Pending,
        "running" => agent_protocol::v4_workflow_runs::WorkflowRunStatus::Running,
        "failed" => agent_protocol::v4_workflow_runs::WorkflowRunStatus::Errored,
        "stopped" => agent_protocol::v4_workflow_runs::WorkflowRunStatus::Stopped,
        _ => agent_protocol::v4_workflow_runs::WorkflowRunStatus::Completed,
    }
}

pub(crate) fn handle_workflow_events(
    server: &AgentServer,
    params: Value,
) -> Result<Value, ServerError> {
    let params: WorkflowRunEventsParams =
        parse_params(V4_CONVERSATION_WORKFLOW_RUN_EVENTS_METHOD, params)?;
    let connection = open_read_db(server)?;
    let mut statement = connection
        .prepare(
            "select sequence, type, payload_json from dwf_event where run_id = ?1 \
             and sequence > ?2 order by sequence limit ?3",
        )
        .map_err(|error| ServerError::internal(error.to_string()))?;
    // `afterSequence` 是排他游标，缺省表示「从头取」——`dwf_event.sequence` 从 0 开始，
    // 不能用 0 当缺省（会吞掉 run-started）。
    let after = params
        .after_sequence
        .map(|value| value as i64)
        .unwrap_or(-1);
    let limit = params.limit.unwrap_or(500).clamp(1, 500) as i64;
    let rows: Vec<(i64, String, String)> = statement
        .query_map(rusqlite::params![params.run_id, after, limit + 1], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .map(|rows| rows.flatten().collect())
        .map_err(|error| ServerError::internal(error.to_string()))?;
    let has_more = rows.len() > limit as usize;
    let events: Vec<_> = rows
        .into_iter()
        .take(limit as usize)
        .map(
            |(sequence, event_type, payload_json)| agent_protocol::v4_queries::WorkflowRunEvent {
                sequence: sequence.max(0) as u64,
                event_type,
                payload: serde_json::from_str(&payload_json).unwrap_or_default(),
                truncated: None,
            },
        )
        .collect();
    serde_json::to_value(WorkflowRunEventsResult { events, has_more })
        .map_err(|error| ServerError::internal(error.to_string()))
}

pub(crate) fn handle_workflow_artifacts(
    _server: &AgentServer,
    params: Value,
) -> Result<Value, ServerError> {
    let params: agent_protocol::v4_queries::WorkflowRunArtifactsParams = parse_params(
        agent_protocol::v4_queries::V4_CONVERSATION_WORKFLOW_RUN_ARTIFACTS_METHOD,
        params,
    )?;
    let _ = (params.session_id, params.run_id);
    // 本波执行器不产 artifact（脚本顶层返回值走 run.result_json）；登记为空清单。
    serde_json::to_value(agent_protocol::v4_queries::WorkflowRunArtifactsResult {
        artifacts: Vec::new(),
    })
    .map_err(|error| ServerError::internal(error.to_string()))
}

pub(crate) fn handle_workflow_workspace(
    _server: &AgentServer,
    params: Value,
) -> Result<Value, ServerError> {
    let params: agent_protocol::v4_queries::WorkflowRunWorkspaceParams = parse_params(
        agent_protocol::v4_queries::V4_CONVERSATION_WORKFLOW_RUN_WORKSPACE_METHOD,
        params,
    )?;
    let _ = (params.session_id, params.run_id);
    serde_json::to_value(agent_protocol::v4_queries::WorkflowRunWorkspaceResult {
        nodes: Vec::new(),
        truncated: None,
    })
    .map_err(|error| ServerError::internal(error.to_string()))
}

pub(crate) fn handle_workflow_node_result(
    _server: &AgentServer,
    params: Value,
) -> Result<Value, ServerError> {
    let params: agent_protocol::v4_queries::WorkflowRunNodeResultParams = parse_params(
        agent_protocol::v4_queries::V4_CONVERSATION_WORKFLOW_RUN_NODE_RESULT_METHOD,
        params,
    )?;
    let _ = (
        params.session_id,
        params.run_id,
        &params.site_id,
        params.ordinal,
    );
    Err(ServerError::rpc(
        -32603,
        "fault.workflowRun.nodeNotFound",
        Some(serde_json::json!({ "name": "Error" })),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── lastError 投影（§5.9a 缺陷 1）──────────────────────────────────────
    //
    // 这三条在旧实现上不可能有意义：`SessionErrorInfo` 当时整个 crates/ 从未
    // 被构造过，`TurnFailed` 分支写死 `last_error: None`，UI 因此完全静默。

    fn turn_failed_payload(error: agent_protocol::session_event::ProtocolErrorDetail)
        -> agent_protocol::session_event::TurnFailedPayload
    {
        agent_protocol::session_event::TurnFailedPayload {
            error,
            turn_phase: "processing_input".to_string(),
            input_id: None,
            background_subagent_result_consumed: None,
            extra: Default::default(),
        }
    }

    fn error_detail(
        error_type: &str,
        message: &str,
        code: Option<&str>,
        retryable: Option<bool>,
        attribution: Option<Value>,
    ) -> agent_protocol::session_event::ProtocolErrorDetail {
        agent_protocol::session_event::ProtocolErrorDetail {
            error_type: error_type.to_string(),
            message: message.to_string(),
            stack: None,
            code: code.map(str::to_string),
            detail: None,
            underlying_error_message: None,
            underlying_error_detail: None,
            attribution,
            retryable,
            data: None,
            extra: Default::default(),
        }
    }

    #[test]
    fn turn_failed_projects_readable_last_error() {
        let payload = turn_failed_payload(error_detail(
            "unknown_error",
            "模型响应不合契约：缺少 partial_json 字段或为空",
            Some("invalid_response"),
            None,
            Some(serde_json::json!({
                "source": "provider",
                "providerId": "new-provider",
                "statusCode": 502,
                "retryable": true,
            })),
        ));
        let info = crate::v4_projection::turn_failed_to_session_error(&payload, 1_700_000_000_000);

        // 真实失败文案必须原样带出——UI 直接渲染它。
        assert_eq!(info.message, "模型响应不合契约：缺少 partial_json 字段或为空");
        // code 优先取结构化 code，而不是泛化的 type。
        assert_eq!(info.code, "invalid_response");
        // provider 归因必须被识别，否则用户看不出是供应商侧问题。
        assert_eq!(info.source, agent_protocol::v4_snapshot::ErrorSource::Provider);
        // attribution.retryable=true 时 recovered 结论必须跟着 true。
        assert!(info.recoverable);
        assert_eq!(info.at.as_i64(), Some(1_700_000_000_000));
    }

    #[test]
    fn turn_failed_falls_back_when_fields_missing() {
        // 非 provider 失败（runtime 侧）且没给 code：必须落 runtime_error，
        // 而不是把空串塞进 code（schema 要求非空可读值）。
        let payload = turn_failed_payload(error_detail("runtime_error", "", None, None, None));
        let info = crate::v4_projection::turn_failed_to_session_error(&payload, 42);
        assert_eq!(info.code, "runtime_error");
        assert_eq!(info.message, "session turn failed");
        assert!(!info.recoverable);
        assert_eq!(info.source, agent_protocol::v4_snapshot::ErrorSource::Runtime);
    }

    // ── usage 聚合（§5.9a 缺陷 2/3）────────────────────────────────────────

    #[test]
    fn heat_level_uses_window_peak_as_denominator() {
        // 峰值为 0（无数据）→ 全 0，不能出现「有热度但没 token」。
        assert_eq!(heat_level(0, 0), 0);
        assert_eq!(heat_level(100, 0), 0);
        // 相对分档：同样的绝对量在不同峰值下得到不同温度。
        assert_eq!(heat_level(100, 100), 4);
        assert_eq!(heat_level(50, 100), 3);
        assert_eq!(heat_level(25, 100), 2);
        assert_eq!(heat_level(10, 100), 1);
        // 小用量用户也能到最高档（旧实现恒为 1，heatmap 没有区分度）。
        assert_eq!(heat_level(3, 4), 4);
    }

    #[test]
    fn current_streak_counts_backwards_from_today() {
        let mut by_day = BTreeMap::new();
        by_day.insert("2026-12-16".to_string(), (10, 1, 0));
        by_day.insert("2026-12-15".to_string(), (10, 1, 0));
        by_day.insert("2026-12-14".to_string(), (10, 1, 0));
        // 断档后不应连上。
        by_day.insert("2026-12-10".to_string(), (10, 1, 0));
        let now = 1_797_422_400_000; // 2026-12-16T12:00:00Z
        assert_eq!(streak_days(&by_day, now, true), 3);
        // 最长连续也是 3（不是 days_active=4）。
        assert_eq!(streak_days(&by_day, now, false), 3);
    }

    #[test]
    fn streak_is_zero_when_last_use_is_stale() {
        let mut by_day = BTreeMap::new();
        by_day.insert("2026-12-01".to_string(), (10, 1, 0));
        by_day.insert("2026-12-02".to_string(), (10, 1, 0));
        let now = 1_797_422_400_000; // 2026-12-16T12:00:00Z
        // 早就断档了：当前连续必须是 0（旧实现 `days_active.min(1)` 会报 1）。
        assert_eq!(streak_days(&by_day, now, true), 0);
        assert_eq!(streak_days(&by_day, now, false), 2);
    }

    #[test]
    fn day_gap_handles_month_and_year_boundaries() {
        assert_eq!(day_gap_days("2026-12-31", "2027-01-01"), 1);
        assert_eq!(day_gap_days("2026-02-28", "2026-03-01"), 1); // 2026 非闰年
        assert_eq!(day_gap_days("2024-02-28", "2024-03-01"), 2); // 2024 闰年
        assert_eq!(day_gap_days("2026-12-16", "2026-12-16"), 0);
        assert_eq!(day_gap_days("bad", "2026-12-16"), -1);
    }
}
