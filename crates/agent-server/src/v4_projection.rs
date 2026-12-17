//! v4 快照/行投影（C4 T4c）：DB 与事件 → `ConversationSnapshot` / `ConversationDelta`。
//!
//! 行 id 口径：session 内单调、按投影顺序分配（快照 = DB 顺序 1..N；live 从快照尾部续）。
//! `createdAtSeq` 用 message/part 的 `sequence` 近似（oracle 是事件 seq，登记差异）。
//! `turnId` 用该 turn 的 user message id（oracle 是 turn.started 的 messageId，同源）。

use std::collections::BTreeMap;

use agent_core::SessionEvent;
use agent_protocol::session_event::{
    ModelStreamingKind, SessionEventType, ToolUpdatedPayload, TurnCompletedPayload, TurnResultType,
};
use agent_protocol::v4_delta::{
    ConversationDelta, RowAppendedDelta, RowDeltaDelta, RowUpsertedDelta, StatePatch,
    StateUpdatedDelta, StreamablePath,
};
use agent_protocol::v4_queries::{FileChangeItem, FileChangesResult, FileDiffHunk};
use agent_protocol::v4_rows::{
    AssistantTextKind, AssistantTextRow, AssistantTextState, ConversationRow, ReasoningKind,
    ReasoningRow, ReasoningState, RowBase, ToolCallError, ToolCallKind, ToolCallRow,
    ToolCallStatus, ToolOutput, TurnFileChangeState, TurnFileChanges, TurnHeaderKind,
    TurnHeaderRow, TurnOrigin, TurnState,
    UserInputKind, UserInputOrigin, UserInputRow,
};
use agent_protocol::v4_snapshot::{
    ActionAvailability, ContextWindowUsage, CumulativeUsage, DeniedAction, GoalState, GoalStatus,
    InputRouting, InputRoutingMode, PlanState, QueueState, RowsWindow, SessionActionAvailability,
    SessionControl, SessionMetaState, SessionPhase, SessionUsageState, StopState, StopTargetKind,
    SubagentProjectionState, TitleSource,
};
use agent_protocol::workflow::LiteralFalse;
use agent_protocol::workflow::LiteralTrue;
use serde_json::{Number, Value};

/// DB message/part 投影输入（`session-store::MessageWithParts` 的只读视图）。
pub struct ProjectedMessage<'a> {
    pub id: &'a str,
    pub role: &'a str,
    pub sequence: Option<i64>,
    pub time_created: i64,
    pub data: &'a Value,
    pub parts: &'a [(String, Option<i64>, i64, Value)],
}

/// DB → v4 行投影（快照/rowsRange 共用）。
///
/// 只产观察到的事实行：turnHeader / userInput / assistantText / toolCall；
/// reasoning / artifact / hook / timeline marker 未接（登记）。
pub fn project_rows(messages: &[ProjectedMessage<'_>]) -> Vec<ConversationRow> {
    let mut rows = Vec::new();
    // 行 id 按 session 内投影顺序单调分配（1 起）；`row_id` 的稳定性见模块注释。
    struct RowIdGen(u64);
    impl RowIdGen {
        fn base(
            &mut self,
            turn_id: String,
            entity_id: String,
            created_at: i64,
            created_at_seq: i64,
        ) -> RowBase {
            self.0 += 1;
            RowBase {
                row_id: Number::from(self.0),
                turn_id,
                entity_id: Some(entity_id),
                product_turn_id: None,
                visibility: Some(agent_protocol::v4_rows::RowVisibility::Visible),
                created_at: Number::from(created_at),
                created_at_seq: Number::from(created_at_seq),
                actions: Some(agent_protocol::v4_rows::RowActions::default()),
            }
        }
    }
    let mut assign = RowIdGen(0);
    for message in messages {
        let semantics = message
            .data
            .get("semantics")
            .and_then(Value::as_object)
            .cloned();
        let role = message.role;
        if role == "user" {
            let turn_id = message.id.to_string();
            rows.push(ConversationRow::TurnHeader(TurnHeaderRow {
                base: assign.base(
                    turn_id.clone(),
                    message.id.to_string(),
                    message.time_created,
                    message.sequence.unwrap_or(0),
                ),
                kind: TurnHeaderKind::TurnHeader,
                origin: turn_origin(semantics.as_ref()),
                execution_kind: None,
                source_command_id: None,
                history_round_count: None,
                state: TurnState::CompletedSuccess,
                started_at: Number::from(message.time_created),
                ended_at: Some(Number::from(last_time(message.parts))),
                active_ms: None,
                work_segments: None,
                origin_meta: None,
                workflow_launch: None,
                file_changes: None,
            }));
            // 用户正文在 text part 里（message.data 只带 role/semantics 等元数据）。
            let text = message
                .parts
                .iter()
                .filter(|(_, _, _, data)| data.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|(_, _, _, data)| data.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n");
            rows.push(ConversationRow::UserInput(UserInputRow {
                base: assign.base(
                    turn_id.clone(),
                    message.id.to_string(),
                    message.time_created,
                    message.sequence.unwrap_or(0),
                ),
                kind: UserInputKind::UserInput,
                text,
                epilogue_start: None,
                origin: input_origin(semantics.as_ref()),
                origin_meta: None,
                workflow_launch: None,
                guided: None,
                source_command_id: None,
                root_source_command_id: None,
                client_id: None,
                attachments: None,
            }));
            continue;
        }
        for (part_id, part_sequence, part_time, part_data) in message.parts {
            match part_data.get("type").and_then(Value::as_str) {
                Some("text") => {
                    let text = part_data
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    rows.push(ConversationRow::AssistantText(AssistantTextRow {
                        base: assign.base(
                            turn_id_of(messages, message.id),
                            part_id.clone(),
                            *part_time,
                            part_sequence.unwrap_or(0),
                        ),
                        kind: AssistantTextKind::AssistantText,
                        assistant_response_id: Some(message.id.to_string()),
                        text,
                        state: AssistantTextState::Complete,
                        model: None,
                        feedback: None,
                    }));
                }
                Some("tool") => {
                    let state = part_data.get("state").cloned().unwrap_or(Value::Null);
                    let status = match state.get("status").and_then(Value::as_str) {
                        Some("running") | Some("pending") => ToolCallStatus::Running,
                        Some("error") => ToolCallStatus::Error,
                        Some("cancelled") | Some("canceled") => ToolCallStatus::Cancelled,
                        _ => ToolCallStatus::Success,
                    };
                    let output =
                        state
                            .get("output")
                            .and_then(Value::as_str)
                            .map(|text| ToolOutput {
                                text: text.to_string(),
                                display: state.get("display").cloned(),
                                truncated: None,
                            });
                    rows.push(ConversationRow::ToolCall(ToolCallRow {
                        base: assign.base(
                            turn_id_of(messages, message.id),
                            part_id.clone(),
                            *part_time,
                            part_sequence.unwrap_or(0),
                        ),
                        kind: ToolCallKind::ToolCall,
                        assistant_response_id: Some(message.id.to_string()),
                        tool_call_id: state
                            .get("callID")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        tool_name: part_data
                            .get("tool")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        status,
                        input_text: state
                            .get("input")
                            .map(|input| input.to_string())
                            .unwrap_or_default(),
                        input: state.get("input").cloned(),
                        cua_app: None,
                        output,
                        display: None,
                        error: None,
                        progress: None,
                        output_preview: None,
                        approval_interaction_id: None,
                        backgrounded: None,
                        work_id: None,
                        started_at: Some(Number::from(*part_time)),
                        ended_at: Some(Number::from(*part_time)),
                    }));
                }
                _ => {}
            }
        }
    }
    // C4 T6：turnHeader 的 fileChanges 摘要（oracle 观察到 `{additions,deletions,files,state}`）。
    for row in &mut rows {
        if let ConversationRow::TurnHeader(header) = row {
            let changes = file_changes_for_turn(messages, &header.base.turn_id);
            if changes.files > 0 {
                header.file_changes = Some(TurnFileChanges {
                    additions: Number::from(changes.additions),
                    deletions: Number::from(changes.deletions),
                    files: Number::from(changes.files),
                    state: Some(TurnFileChangeState::Active),
                });
            }
        }
    }
    rows
}

/// 一个 turn 内 Write/Edit 的文件变更投影（`fileChanges` 查询与 turnHeader 摘要共用）。
///
/// hunk 行号是近似值（DB 没有基线快照；登记差异）；新增/删除行数按工具入参文本行数计。
pub fn file_changes_for_turn(
    messages: &[ProjectedMessage<'_>],
    turn_id: &str,
) -> FileChangesResult {
    struct Acc {
        path: String,
        additions: u64,
        deletions: u64,
        write_count: u64,
        tool_names: Vec<String>,
        patches: Vec<FileDiffHunk>,
    }
    // 行上的 `turnId` 是产生该 turn 的 user message id（模块注释）；工具 part 的
    // `anchor.turnId` 是运行时 turn id，先用 user 行的 anchor 做一次映射。
    let anchor_turn = messages
        .iter()
        .find(|message| message.id == turn_id)
        .and_then(|message| message.data.get("anchor"))
        .and_then(|anchor| anchor.get("turnId"))
        .and_then(Value::as_str)
        .unwrap_or(turn_id);
    let mut order: Vec<String> = Vec::new();
    let mut by_path: BTreeMap<String, Acc> = BTreeMap::new();
    for message in messages {
        if message
            .data
            .get("anchor")
            .and_then(|anchor| anchor.get("turnId"))
            .and_then(Value::as_str)
            != Some(anchor_turn)
        {
            continue;
        }
        for (_part_id, _sequence, _time, data) in message.parts {
            if data.get("type").and_then(Value::as_str) != Some("tool") {
                continue;
            }
            let tool = data.get("tool").and_then(Value::as_str).unwrap_or_default();
            if tool != "Write" && tool != "Edit" {
                continue;
            }
            let Some(state) = data.get("state") else {
                continue;
            };
            // 只有成功落盘的工具调用产生文件变更；running/error/cancelled 不计。
            if state
                .get("status")
                .and_then(Value::as_str)
                .is_some_and(|status| status != "completed")
            {
                continue;
            }
            let input = state.get("input").cloned().unwrap_or(Value::Null);
            let Some(path) = input.get("file_path").and_then(Value::as_str) else {
                continue;
            };
            let entry = by_path.entry(path.to_string()).or_insert_with(|| {
                order.push(path.to_string());
                Acc {
                    path: path.to_string(),
                    additions: 0,
                    deletions: 0,
                    write_count: 0,
                    tool_names: Vec::new(),
                    patches: Vec::new(),
                }
            });
            entry.write_count += 1;
            if !entry.tool_names.iter().any(|name| name == tool) {
                entry.tool_names.push(tool.to_string());
            }
            if tool == "Write" {
                let content = input
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let lines: Vec<&str> = content.lines().collect();
                entry.additions += lines.len() as u64;
                if !lines.is_empty() {
                    entry.patches.push(FileDiffHunk {
                        old_start: Number::from(1),
                        old_lines: Number::from(0),
                        new_start: Number::from(1),
                        new_lines: Number::from(lines.len()),
                        lines: lines.iter().map(|line| format!("+{line}")).collect(),
                    });
                }
            } else {
                let old = input
                    .get("old_string")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let new = input
                    .get("new_string")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let old_lines: Vec<&str> = old.lines().collect();
                let new_lines: Vec<&str> = new.lines().collect();
                entry.additions += new_lines.len() as u64;
                entry.deletions += old_lines.len() as u64;
                if !old_lines.is_empty() || !new_lines.is_empty() {
                    let mut lines: Vec<String> =
                        old_lines.iter().map(|line| format!("-{line}")).collect();
                    lines.extend(new_lines.iter().map(|line| format!("+{line}")));
                    entry.patches.push(FileDiffHunk {
                        old_start: Number::from(1),
                        old_lines: Number::from(old_lines.len()),
                        new_start: Number::from(1),
                        new_lines: Number::from(new_lines.len()),
                        lines,
                    });
                }
            }
        }
    }
    let items: Vec<FileChangeItem> = order
        .into_iter()
        .filter_map(|path| by_path.remove(&path))
        .map(|acc| FileChangeItem {
            path: acc.path,
            additions: acc.additions,
            deletions: acc.deletions,
            write_count: acc.write_count,
            tool_names: acc.tool_names,
            patches: acc.patches,
        })
        .collect();
    FileChangesResult {
        files: items.len() as u64,
        additions: items.iter().map(|item| item.additions).sum(),
        deletions: items.iter().map(|item| item.deletions).sum(),
        state: None,
        items,
    }
}

fn turn_id_of<'a>(messages: &'a [ProjectedMessage<'a>], message_id: &str) -> String {
    // assistant 行的 turnId 是产生它的 user message id：取它**前面最近**的一条
    // user 行（不能取第一条，否则整段历史都会被并进第一个 turn）。
    let mut current = message_id.to_string();
    for message in messages {
        if message.id == message_id {
            return current;
        }
        if message.role == "user" {
            current = message.id.to_string();
        }
    }
    message_id.to_string()
}

fn last_time(parts: &[(String, Option<i64>, i64, Value)]) -> i64 {
    parts
        .last()
        .map(|(_, _, time, _)| *time)
        .unwrap_or_default()
}

fn turn_origin(semantics: Option<&serde_json::Map<String, Value>>) -> TurnOrigin {
    match semantics
        .and_then(|map| map.get("kind"))
        .and_then(Value::as_str)
    {
        Some("background_notification") => TurnOrigin::BackgroundResult,
        Some("goal_continuation") => TurnOrigin::GoalContinuation,
        _ => TurnOrigin::UserInput,
    }
}

fn input_origin(semantics: Option<&serde_json::Map<String, Value>>) -> UserInputOrigin {
    match semantics
        .and_then(|map| map.get("kind"))
        .and_then(Value::as_str)
    {
        Some("background_notification") => UserInputOrigin::BackgroundResult,
        Some("goal_continuation") => UserInputOrigin::GoalContinuation,
        _ => UserInputOrigin::RealUser,
    }
}

/// 快照 state 部分（rows 之外）的输入。
pub struct SnapshotStateFacts<'a> {
    pub session_id: &'a str,
    pub log_epoch: &'a str,
    pub seq: u64,
    pub revision: u64,
    /// 快照 `queue.items`（待执行输入，admission 顺序）。
    pub queue_items: Vec<agent_protocol::v4_snapshot::QueueItem>,
    /// 快照 `queue.autoDrain`（`setAutoDrain`）。
    pub auto_drain: bool,
    /// 快照 `config.followupMode`（`setFollowupMode`）。
    pub followup_mode: agent_protocol::v4_snapshot::FollowupMode,
    pub title: &'a str,
    pub title_source: &'a str,
    pub mode: &'a str,
    pub provider: &'a str,
    pub model: &'a str,
    pub running: bool,
    pub goal: Option<GoalState>,
    pub subagents: SubagentProjectionState,
    pub workflow_runs: Option<agent_protocol::v4_workflow_runs::WorkflowRunsState>,
    pub rows: Vec<ConversationRow>,
    /// 冷会话没有 contextWindow 事实（oracle 暖会话有；登记）。
    pub context_window: Option<ContextWindowUsage>,
    /// 最近一次失败的投影（`control.lastError`）。`None` = 无失败事实。
    ///
    /// 来源两条：live runtime 的 `Live.last_error`（暖会话），或 DB
    /// `turn_usage.status='error'` 的最后一行（冷会话重开也要能带回原因——
    /// 否则「重启后错误消失」会让用户以为问题解决了）。口径见 §5.9a。
    pub last_error: Option<agent_protocol::v4_snapshot::SessionErrorInfo>,
    /// 待处理审批/输入交互（`pendingInteractions`）。口径见 §5.9d。
    ///
    /// 冷会话恒空：待审批项只存在于进程内的 runtime 里，进程退出即失效
    /// （对应反向请求也会随连接消失）。
    pub pending_interactions: Vec<agent_protocol::v4_snapshot::PendingInteraction>,
}

/// 组装完整快照（21 键全量；per-key 的登记差异见契约 §5.9）。
#[allow(clippy::too_many_arguments)]
pub fn build_snapshot(
    facts: SnapshotStateFacts<'_>,
) -> agent_protocol::v4_snapshot::ConversationSnapshot {
    let running = facts.running;
    let phase = if running {
        SessionPhase::Running
    } else {
        SessionPhase::Draft
    };
    let goal_status = facts.goal.as_ref().map(|goal| goal.status);
    let total_rows = facts.rows.len() as u64;
    agent_protocol::v4_snapshot::ConversationSnapshot {
        protocol_version: 1,
        session_id: facts.session_id.to_string(),
        log_epoch: facts.log_epoch.to_string(),
        seq: Number::from(facts.seq),
        revision: Number::from(facts.revision),
        control: SessionControl {
            phase,
            session_ended: false,
            can_stop: running,
            stop_state: if running {
                StopState::Stoppable
            } else {
                StopState::Idle
            },
            stop_target_kind: if running {
                StopTargetKind::Assistant
            } else {
                StopTargetKind::Unknown
            },
            active_works: Vec::new(),
            last_error: facts.last_error,
            api_retry: None,
        },
        availability: SessionActionAvailability {
            fork: ActionAvailability::Denied(DeniedAction {
                allowed: LiteralFalse,
                reason_code: "forkTargetNotStable".to_string(),
            }),
            compact: ActionAvailability::Denied(DeniedAction {
                allowed: LiteralFalse,
                reason_code: "idleCannotCompact".to_string(),
            }),
            switch_model_config: ActionAvailability::Allowed(
                agent_protocol::v4_snapshot::AllowedAction {
                    allowed: LiteralTrue,
                },
            ),
            set_followup_mode: ActionAvailability::Allowed(
                agent_protocol::v4_snapshot::AllowedAction {
                    allowed: LiteralTrue,
                },
            ),
            queue_edit: ActionAvailability::Allowed(agent_protocol::v4_snapshot::AllowedAction {
                allowed: LiteralTrue,
            }),
            send_queued_now: if running {
                ActionAvailability::Allowed(agent_protocol::v4_snapshot::AllowedAction {
                    allowed: LiteralTrue,
                })
            } else {
                ActionAvailability::Denied(DeniedAction {
                    allowed: LiteralFalse,
                    reason_code: "sendQueuedNowRequiresRunning".to_string(),
                })
            },
            pause_goal: goal_status
                .map(|status| match status {
                    GoalStatus::Active | GoalStatus::Verifying => {
                        ActionAvailability::Allowed(agent_protocol::v4_snapshot::AllowedAction {
                            allowed: LiteralTrue,
                        })
                    }
                    _ => ActionAvailability::Denied(DeniedAction {
                        allowed: LiteralFalse,
                        reason_code: "noGoalToPause".to_string(),
                    }),
                })
                .unwrap_or_else(|| {
                    ActionAvailability::Denied(DeniedAction {
                        allowed: LiteralFalse,
                        reason_code: "noGoalToPause".to_string(),
                    })
                }),
            resume_goal: goal_status
                .map(|status| match status {
                    GoalStatus::Paused => {
                        ActionAvailability::Allowed(agent_protocol::v4_snapshot::AllowedAction {
                            allowed: LiteralTrue,
                        })
                    }
                    _ => ActionAvailability::Denied(DeniedAction {
                        allowed: LiteralFalse,
                        reason_code: "noGoalToResume".to_string(),
                    }),
                })
                .unwrap_or_else(|| {
                    ActionAvailability::Denied(DeniedAction {
                        allowed: LiteralFalse,
                        reason_code: "noGoalToResume".to_string(),
                    })
                }),
        },
        input_routing: InputRouting {
            mode: if running {
                InputRoutingMode::Enqueue
            } else {
                InputRoutingMode::StartNow
            },
            reason_code: None,
        },
        meta: SessionMetaState {
            title: facts.title.to_string(),
            title_source: match facts.title_source {
                "generated" => TitleSource::Generated,
                "custom" => TitleSource::Custom,
                _ => TitleSource::Default,
            },
        },
        shared_context_import: None,
        config: agent_protocol::v4_snapshot::SessionConfigState {
            model_selection: None,
            provider: facts.provider.to_string(),
            model: facts.model.to_string(),
            thought: String::new(),
            thought_levels: Vec::new(),
            followup_mode: facts.followup_mode,
            mode: facts.mode.to_string(),
            plan_enabled: None,
            permission_grant: None,
            plan_transition: None,
        },
        // 快照 21 键里 modelTransition / workspaceHookAdmission 键必在（null 表示无迁移）。
        model_transition: Some(None),
        usage: SessionUsageState {
            context_window: facts.context_window,
            cumulative: CumulativeUsage {
                input_tokens: Number::from(0u64),
                output_tokens: Number::from(0u64),
                cache_read_tokens: Number::from(0u64),
                cache_write_tokens: Number::from(0u64),
            },
        },
        queue: QueueState {
            items: facts.queue_items,
            auto_drain: facts.auto_drain,
            pause_reason: None,
        },
        pending_interactions: facts.pending_interactions,
        pending_commands: Vec::new(),
        background_works: Vec::new(),
        subagents: Some(facts.subagents),
        workflow_runs: facts.workflow_runs,
        goal: facts.goal,
        plan: Some(PlanState {
            items: Vec::new(),
            updated_at: Number::from(0u64),
        }),
        workspace_hook_admission: Some(None),
        rows: RowsWindow {
            window: facts.rows,
            total_count: Number::from(total_rows),
            first_row_id: if total_rows > 0 {
                Some(Number::from(1u64))
            } else {
                None
            },
        },
    }
}

/// 当前 live turn 的头部行与 userInput 行号。
///
/// **保存整行而不是仅 rowId**：v4 的 `row.upserted` 是整行替换（`apply.ts` 直接覆盖
/// 数组槽位）。完成/失败/状态转换时必须提交完整行，否则把流式期间已经显示在界面上的
/// 正文/入参清空（此前 `row_upserted_assistant_complete` 提交 `text:""`，实时流结束后
/// 回答消失）。
#[derive(Clone)]
pub struct LiveTurnRows {
    pub turn_id: String,
    pub header: TurnHeaderRow,
    pub input_row_id: u64,
}

/// live 增量映射器的会话侧状态（保存完整行，供状态转换时整行 upsert）。
#[derive(Default)]
pub struct LiveDeltaState {
    pub next_row_id: u64,
    /// 当前 assistant 文本行（assistantMessageId → 行）。
    pub text_rows: BTreeMap<String, AssistantTextRow>,
    /// 当前思考过程行（assistantMessageId → 行）。
    ///
    /// 与 `text_rows` 分开：同一条 assistant 消息可能先有 reasoning 再有 text，
    /// 两者是不同的 ConversationRow，共用一个 key 会互相覆盖。
    pub reasoning_rows: BTreeMap<String, ReasoningRow>,
    /// 当前 turn 的头部行与 userInput 行号。
    pub turn_rows: Option<LiveTurnRows>,
    /// 工具行（toolCallId → 行）。
    pub tool_rows: BTreeMap<String, ToolCallRow>,
    /// 待处理的审批/输入交互（interactionId → 投影项）。
    ///
    /// v4 UI 的审批弹窗只读 `snapshot.pendingInteractions`（见 §5.9d），
    /// 这里缺失会让「需要审批的工具」永远等不到用户答复。用 BTreeMap 而不是
    /// Vec 是为了按 interactionId 幂等增删；输出时按 `created_at` 排序。
    pub pending_interactions: BTreeMap<String, agent_protocol::v4_snapshot::PendingInteraction>,
}

impl LiveDeltaState {
    pub fn from_snapshot(rows_total: u64) -> Self {
        Self {
            next_row_id: rows_total + 1,
            text_rows: BTreeMap::new(),
            reasoning_rows: BTreeMap::new(),
            turn_rows: None,
            tool_rows: BTreeMap::new(),
            pending_interactions: BTreeMap::new(),
        }
    }

    /// 用刚发出的快照行初始化 live 状态：rowId 续接快照，且把仍在流式中的
    /// assistant/tool 行登记进映射，后续 `row.delta` 才会更新原行而不是新建重复行。
    pub fn from_snapshot_rows(rows_total: u64, rows: &[ConversationRow]) -> Self {
        let mut state = Self::from_snapshot(rows_total);
        let mut pending_turn: Option<TurnHeaderRow> = None;
        for row in rows {
            match row {
                ConversationRow::TurnHeader(header) => {
                    let row_id = header.base.row_id.as_u64().unwrap_or(0);
                    state.next_row_id = state.next_row_id.max(row_id.saturating_add(1));
                    pending_turn = Some(header.clone());
                    state.turn_rows = None;
                }
                ConversationRow::UserInput(input) => {
                    if let Some(header) = pending_turn.take() {
                        state.turn_rows = Some(LiveTurnRows {
                            turn_id: header.base.turn_id.clone(),
                            header,
                            input_row_id: input.base.row_id.as_u64().unwrap_or(0),
                        });
                    }
                }
                ConversationRow::AssistantText(text) => {
                    let row_id = text.base.row_id.as_u64().unwrap_or(0);
                    state.next_row_id = state.next_row_id.max(row_id.saturating_add(1));
                    let key = text
                        .assistant_response_id
                        .clone()
                        .or_else(|| text.base.entity_id.clone())
                        .unwrap_or_default();
                    if !key.is_empty() {
                        state.text_rows.insert(key, text.clone());
                    }
                }
                ConversationRow::Reasoning(reasoning) => {
                    let row_id = reasoning.base.row_id.as_u64().unwrap_or(0);
                    state.next_row_id = state.next_row_id.max(row_id.saturating_add(1));
                    let key = reasoning
                        .assistant_response_id
                        .clone()
                        .or_else(|| reasoning.base.entity_id.clone())
                        .unwrap_or_default();
                    if !key.is_empty() {
                        state.reasoning_rows.insert(key, reasoning.clone());
                    }
                }
                ConversationRow::ToolCall(tool) => {
                    let row_id = tool.base.row_id.as_u64().unwrap_or(0);
                    state.next_row_id = state.next_row_id.max(row_id.saturating_add(1));
                    if !tool.tool_call_id.is_empty() {
                        state.tool_rows.insert(tool.tool_call_id.clone(), tool.clone());
                    }
                }
                _ => {}
            }
        }
        state
    }

    fn base(&mut self, turn_id: &str, entity_id: String, at: i64) -> RowBase {
        let row_id = self.next_row_id;
        self.next_row_id += 1;
        RowBase {
            row_id: Number::from(row_id),
            turn_id: turn_id.to_string(),
            entity_id: Some(entity_id),
            product_turn_id: None,
            visibility: Some(agent_protocol::v4_rows::RowVisibility::Visible),
            created_at: Number::from(at),
            created_at_seq: Number::from(at),
            actions: Some(agent_protocol::v4_rows::RowActions::default()),
        }
    }
}

/// 会话事件 → v4 增量（本波覆盖 turn/流式文本/工具/标题/goal 五族；其余登记）。
pub fn event_to_deltas(event: &SessionEvent, state: &mut LiveDeltaState) -> Vec<ConversationDelta> {
    let mut deltas = Vec::new();
    let at = event.timestamp;
    match event.event_type {
        SessionEventType::TurnStarted => {
            if let Ok(Some(payload)) =
                event.payload_as::<agent_protocol::session_event::TurnStartedPayload>()
            {
                let turn_id = payload
                    .message_id
                    .clone()
                    .unwrap_or_else(|| format!("turn-{}", event.seq));
                let header_id = format!("{turn_id}:header");
                let input_id = format!("{turn_id}:input");
                let header_row = TurnHeaderRow {
                    base: state.base(&turn_id, header_id, at),
                    kind: TurnHeaderKind::TurnHeader,
                    origin: TurnOrigin::UserInput,
                    execution_kind: None,
                    source_command_id: payload.input_id.clone(),
                    history_round_count: None,
                    state: TurnState::Running,
                    started_at: Number::from(at),
                    ended_at: None,
                    active_ms: None,
                    work_segments: None,
                    origin_meta: None,
                    workflow_launch: None,
                    file_changes: None,
                };
                deltas.push(row_appended(ConversationRow::TurnHeader(header_row.clone())));
                let input_row = UserInputRow {
                    base: state.base(&turn_id, input_id, at),
                    kind: UserInputKind::UserInput,
                    text: payload.input.clone(),
                    epilogue_start: None,
                    origin: UserInputOrigin::RealUser,
                    origin_meta: None,
                    workflow_launch: None,
                    guided: None,
                    source_command_id: payload.input_id.clone(),
                    root_source_command_id: None,
                    client_id: None,
                    attachments: None,
                };
                let input_row_id = input_row.base.row_id.as_u64().unwrap_or(0);
                deltas.push(row_appended(ConversationRow::UserInput(input_row)));
                state.turn_rows = Some(LiveTurnRows {
                    turn_id,
                    header: header_row,
                    input_row_id,
                });
                deltas.push(state_updated_delta(StatePatch {
                    control: Some(SessionControl {
                        phase: SessionPhase::Running,
                        session_ended: false,
                        can_stop: true,
                        stop_state: StopState::Stoppable,
                        stop_target_kind: StopTargetKind::Assistant,
                        active_works: Vec::new(),
                        last_error: None,
                        api_retry: None,
                    }),
                    input_routing: Some(InputRouting {
                        mode: InputRoutingMode::Enqueue,
                        reason_code: None,
                    }),
                    ..empty_patch()
                }));
            }
        }
        SessionEventType::ModelStreaming => {
            if let Ok(Some(payload)) =
                event.payload_as::<agent_protocol::session_event::ModelStreamingPayload>()
            {
                let turn_id = state
                    .turn_rows
                    .as_ref()
                    .map(|turn| turn.turn_id.clone())
                    .unwrap_or_else(|| format!("turn-{}", event.seq));
                // 推理流没有 ReasoningEnd 事件：下一个非推理 content 到达即视为思考结束，
                // 把仍为 streaming 的思考行整行 upsert 成 complete（与 oracle 行为对齐）。
                if !matches!(payload.kind, ModelStreamingKind::ReasoningDelta) {
                    for row in state.reasoning_rows.values_mut() {
                        if matches!(row.state, ReasoningState::Streaming) {
                            row.state = ReasoningState::Complete;
                            deltas.push(row_upserted(ConversationRow::Reasoning(row.clone())));
                        }
                    }
                }
                match payload.kind {
                    ModelStreamingKind::TextDelta => {
                        let message_id = payload
                            .assistant_message_id
                            .clone()
                            .unwrap_or_else(|| "assistant".to_string());
                        let delta_text = payload.delta.clone().unwrap_or_default();
                        if let Some(row) = state.text_rows.get_mut(&message_id) {
                            row.text.push_str(&delta_text);
                            let row_id = row.base.row_id.as_u64().unwrap_or_default();
                            deltas.push(ConversationDelta::RowDelta(RowDeltaDelta {
                                op: agent_protocol::v4_delta::RowDeltaOp::RowDelta,
                                row_id: Number::from(row_id),
                                path: StreamablePath::Text,
                                append: delta_text,
                            }));
                        } else {
                            let row = AssistantTextRow {
                                base: state.base(&turn_id, message_id.clone(), at),
                                kind: AssistantTextKind::AssistantText,
                                assistant_response_id: Some(message_id.clone()),
                                text: delta_text,
                                state: AssistantTextState::Streaming,
                                model: None,
                                feedback: None,
                            };
                            deltas.push(row_appended(ConversationRow::AssistantText(row.clone())));
                            state.text_rows.insert(message_id, row);
                        }
                    }
                    // 思考过程：与 `TextDelta` 同构，但落成独立的 `Reasoning` 行。
                    // 同一条 assistant 消息可能先 reasoning 后 text，用各自的 map 跟踪行。
                    ModelStreamingKind::ReasoningDelta => {
                        let message_id = payload
                            .assistant_message_id
                            .clone()
                            .unwrap_or_else(|| "assistant".to_string());
                        let delta_text = payload.delta.clone().unwrap_or_default();
                        if !delta_text.is_empty() {
                            if let Some(row) = state.reasoning_rows.get_mut(&message_id) {
                                row.text.push_str(&delta_text);
                                let row_id = row.base.row_id.as_u64().unwrap_or_default();
                                deltas.push(ConversationDelta::RowDelta(RowDeltaDelta {
                                    op: agent_protocol::v4_delta::RowDeltaOp::RowDelta,
                                    row_id: Number::from(row_id),
                                    path: StreamablePath::Text,
                                    append: delta_text,
                                }));
                            } else {
                                let row = ReasoningRow {
                                    base: state.base(&turn_id, message_id.clone(), at),
                                    kind: ReasoningKind::Reasoning,
                                    assistant_response_id: Some(message_id.clone()),
                                    text: delta_text,
                                    state: ReasoningState::Streaming,
                                    duration_ms: None,
                                };
                                deltas.push(row_appended(ConversationRow::Reasoning(row.clone())));
                                state.reasoning_rows.insert(message_id, row);
                            }
                        }
                    }
                    ModelStreamingKind::ToolInputStart => {
                        if let (Some(tool_call_id), Some(tool_name)) =
                            (&payload.tool_call_id, &payload.tool_name)
                        {
                            if !state.tool_rows.contains_key(tool_call_id) {
                                let row = ToolCallRow {
                                    base: state.base(&turn_id, format!("{tool_call_id}:row"), at),
                                    kind: ToolCallKind::ToolCall,
                                    assistant_response_id: payload.assistant_message_id.clone(),
                                    tool_call_id: tool_call_id.clone(),
                                    tool_name: tool_name.clone(),
                                    status: ToolCallStatus::InputStreaming,
                                    input_text: String::new(),
                                    input: None,
                                    cua_app: None,
                                    output: None,
                                    display: None,
                                    error: None,
                                    progress: None,
                                    output_preview: None,
                                    approval_interaction_id: None,
                                    backgrounded: None,
                                    work_id: None,
                                    started_at: Some(Number::from(at)),
                                    ended_at: None,
                                };
                                deltas.push(row_appended(ConversationRow::ToolCall(row.clone())));
                                state.tool_rows.insert(tool_call_id.clone(), row);
                            }
                        }
                    }
                    ModelStreamingKind::ToolInputDelta => {
                        if let Some(tool_call_id) = &payload.tool_call_id {
                            let delta_text = payload.delta.clone().unwrap_or_default();
                            if !delta_text.is_empty() {
                                if let Some(row) = state.tool_rows.get_mut(tool_call_id) {
                                    row.input_text.push_str(&delta_text);
                                    let row_id = row.base.row_id.as_u64().unwrap_or_default();
                                    deltas.push(ConversationDelta::RowDelta(RowDeltaDelta {
                                        op: agent_protocol::v4_delta::RowDeltaOp::RowDelta,
                                        row_id: Number::from(row_id),
                                        path: StreamablePath::InputText,
                                        append: delta_text,
                                    }));
                                }
                            }
                        }
                    }
                    ModelStreamingKind::ToolCall => {
                        if let (Some(tool_call_id), Some(tool_name)) =
                            (&payload.tool_call_id, &payload.tool_name)
                        {
                            let input_text = payload
                                .input
                                .as_ref()
                                .map(|input| input.to_string())
                                .unwrap_or_default();
                            if let Some(row) = state.tool_rows.get_mut(tool_call_id) {
                                row.tool_name = tool_name.clone();
                                row.input_text = input_text;
                                row.input = payload.input.clone();
                                row.status = ToolCallStatus::InputStreaming;
                                if row.assistant_response_id.is_none() {
                                    row.assistant_response_id =
                                        payload.assistant_message_id.clone();
                                }
                                let updated = row.clone();
                                deltas.push(row_upserted(ConversationRow::ToolCall(updated)));
                            } else {
                                let row = ToolCallRow {
                                    base: state.base(&turn_id, format!("{tool_call_id}:row"), at),
                                    kind: ToolCallKind::ToolCall,
                                    assistant_response_id: payload.assistant_message_id.clone(),
                                    tool_call_id: tool_call_id.clone(),
                                    tool_name: tool_name.clone(),
                                    status: ToolCallStatus::InputStreaming,
                                    input_text,
                                    input: payload.input.clone(),
                                    cua_app: None,
                                    output: None,
                                    display: None,
                                    error: None,
                                    progress: None,
                                    output_preview: None,
                                    approval_interaction_id: None,
                                    backgrounded: None,
                                    work_id: None,
                                    started_at: Some(Number::from(at)),
                                    ended_at: None,
                                };
                                deltas.push(row_appended(ConversationRow::ToolCall(row.clone())));
                                state.tool_rows.insert(tool_call_id.clone(), row);
                            }
                        }
                    }
                    // ToolInputEnd / Start / Finish / Error 等：没有行字段变化，
                    // 仍被 seq 区间覆盖（不单独成帧，但不制造空洞）。
                    _ => {}
                }
            }
        }
        SessionEventType::ToolUpdated => {
            if let Ok(Some(payload)) = event.payload_as::<ToolUpdatedPayload>() {
                match payload {
                    ToolUpdatedPayload::Started(started) => {
                        if let Some(row) = state.tool_rows.get_mut(&started.call.tool_call_id) {
                            if let Some(tool_name) = &started.tool_name {
                                row.tool_name = tool_name.clone();
                            }
                            row.status = ToolCallStatus::Running;
                            row.started_at = Some(Number::from(at));
                            let updated = row.clone();
                            deltas.push(row_upserted(ConversationRow::ToolCall(updated)));
                        }
                    }
                    ToolUpdatedPayload::Result(result) => {
                        let text = result
                            .result
                            .content
                            .as_ref()
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        if let Some(row) = state.tool_rows.get_mut(&result.call.tool_call_id) {
                            if let Some(tool_name) = &result.tool_name {
                                row.tool_name = tool_name.clone();
                            }
                            row.status = ToolCallStatus::Success;
                            row.ended_at = Some(Number::from(at));
                            row.output = Some(ToolOutput {
                                text,
                                display: result.result.extra.get("display").cloned(),
                                truncated: None,
                            });
                            let updated = row.clone();
                            deltas.push(row_upserted(ConversationRow::ToolCall(updated)));
                        }
                    }
                    ToolUpdatedPayload::Error(error) => {
                        if let Some(row) = state.tool_rows.get_mut(&error.call.tool_call_id) {
                            if let Some(tool_name) = &error.tool_name {
                                row.tool_name = tool_name.clone();
                            }
                            row.status = ToolCallStatus::Error;
                            row.ended_at = Some(Number::from(at));
                            row.error = Some(ToolCallError {
                                code: "TOOL_EXECUTION_FAILED".to_string(),
                                message: error.error.message.clone(),
                            });
                            let updated = row.clone();
                            deltas.push(row_upserted(ConversationRow::ToolCall(updated)));
                        }
                    }
                    _ => {}
                }
            }
        }
        SessionEventType::TurnCompleted => {
            if let Ok(Some(payload)) = event.payload_as::<TurnCompletedPayload>() {
                let interrupted = payload.result_type == TurnResultType::Cancelled;
                if let Some(turn) = state.turn_rows.clone() {
                    let mut header = turn.header;
                    header.state = if interrupted {
                        TurnState::CompletedInterrupted
                    } else {
                        TurnState::CompletedSuccess
                    };
                    header.ended_at = Some(Number::from(at));
                    header.active_ms = Some(Number::from(
                        at.saturating_sub(header.started_at.as_i64().unwrap_or(at))
                            .max(0),
                    ));
                    deltas.push(row_upserted(ConversationRow::TurnHeader(header)));
                }
                // 整行 upsert 必须带完整正文：UI 的 row.upserted 是整行替换。
                for row in state.text_rows.values_mut() {
                    row.state = AssistantTextState::Complete;
                    deltas.push(row_upserted(ConversationRow::AssistantText(row.clone())));
                }
                state.text_rows.clear();
                for row in state.reasoning_rows.values_mut() {
                    row.state = ReasoningState::Complete;
                    deltas.push(row_upserted(ConversationRow::Reasoning(row.clone())));
                }
                state.reasoning_rows.clear();
                state.tool_rows.clear();
                state.turn_rows = None;
                deltas.push(state_updated_delta(StatePatch {
                    control: Some(SessionControl {
                        phase: SessionPhase::Draft,
                        session_ended: false,
                        can_stop: false,
                        stop_state: StopState::Idle,
                        stop_target_kind: StopTargetKind::Unknown,
                        active_works: Vec::new(),
                        last_error: None,
                        api_retry: None,
                    }),
                    input_routing: Some(InputRouting {
                        mode: InputRoutingMode::StartNow,
                        reason_code: None,
                    }),
                    ..empty_patch()
                }));
            }
        }
        SessionEventType::TurnFailed => {
            if let Some(turn) = state.turn_rows.clone() {
                let mut header = turn.header;
                header.state = TurnState::Failed;
                header.ended_at = Some(Number::from(at));
                header.active_ms = Some(Number::from(
                    at.saturating_sub(header.started_at.as_i64().unwrap_or(at))
                        .max(0),
                ));
                deltas.push(row_upserted(ConversationRow::TurnHeader(header)));
            }
            state.turn_rows = None;
            // 失败必须带出可读原因：UI 的 composerError 只读 `control.lastError`，
            // 留 None 会让失败完全静默（见 §5.9a）。
            let last_error = event
                .payload_as::<agent_protocol::session_event::TurnFailedPayload>()
                .ok()
                .flatten()
                .map(|payload| turn_failed_to_session_error(&payload, at));
            deltas.push(state_updated_delta(StatePatch {
                control: Some(SessionControl {
                    phase: SessionPhase::Error,
                    session_ended: false,
                    can_stop: false,
                    stop_state: StopState::Idle,
                    stop_target_kind: StopTargetKind::Unknown,
                    active_works: Vec::new(),
                    last_error,
                    api_retry: None,
                }),
                // 失败终态必须同步退出 running 的 enqueue 输入路由；只改 control 会让 UI
                // 继续把下一条消息当“加入队列”，看起来发送很慢或卡住不动。
                input_routing: Some(InputRouting {
                    mode: InputRoutingMode::StartNow,
                    reason_code: None,
                }),
                ..empty_patch()
            }));
        }
        // 审批交互（§5.9d）：v4 UI 的弹窗只读 `pendingInteractions`，不接这两个
        // 事件的话「需要审批的工具」在桌面端永远等不到用户答复。
        SessionEventType::PermissionRequested => {
            if let Some(payload) = event.payload.as_ref() {
                if let Some(pending) = permission_requested_to_pending(payload, at) {
                    state
                        .pending_interactions
                        .insert(pending.interaction_id.clone(), pending);
                    deltas.push(state_updated_delta(StatePatch {
                        pending_interactions: Some(pending_interactions_sorted(state)),
                        ..empty_patch()
                    }));
                }
            }
        }
        SessionEventType::PermissionResolved => {
            // payload 的 `requestId` 与 requested 的 `requestId` 同源。
            if let Some(request_id) = event
                .payload
                .as_ref()
                .and_then(|payload| payload.get("requestId"))
                .and_then(Value::as_str)
            {
                state.pending_interactions.remove(request_id);
                deltas.push(state_updated_delta(StatePatch {
                    pending_interactions: Some(pending_interactions_sorted(state)),
                    ..empty_patch()
                }));
            }
        }
        SessionEventType::SessionTitleUpdated => {
            if let Ok(Some(payload)) =
                event.payload_as::<agent_protocol::session_event::SessionTitleUpdatedPayload>()
            {
                deltas.push(state_updated_delta(StatePatch {
                    meta: Some(SessionMetaState {
                        title: payload.title.clone(),
                        title_source: TitleSource::Default,
                    }),
                    ..empty_patch()
                }));
            }
        }
        _ => {}
    }
    deltas
}

/// StatePatch 无 Default（协议镜像未派生）；这里给全 None 的基线。
fn empty_patch() -> StatePatch {
    StatePatch {
        revision: None,
        control: None,
        shared_context_import: None,
        availability: None,
        input_routing: None,
        meta: None,
        config: None,
        // 快照 21 键里 modelTransition / workspaceHookAdmission 键必在（null 表示无迁移）。
        model_transition: Some(None),
        usage: None,
        queue: None,
        pending_interactions: None,
        pending_commands: None,
        background_works: None,
        subagents: None,
        workflow_runs: None,
        goal: None,
        plan: None,
        workspace_hook_admission: Some(None),
    }
}

fn row_appended(row: ConversationRow) -> ConversationDelta {
    ConversationDelta::RowAppended(RowAppendedDelta {
        op: agent_protocol::v4_delta::RowAppendedOp::RowAppended,
        row,
    })
}

fn row_upserted(row: ConversationRow) -> ConversationDelta {
    ConversationDelta::RowUpserted(RowUpsertedDelta {
        op: agent_protocol::v4_delta::RowUpsertedOp::RowUpserted,
        row,
    })
}

fn state_updated_delta(patch: StatePatch) -> ConversationDelta {
    ConversationDelta::StateUpdated(Box::new(StateUpdatedDelta {
        op: agent_protocol::v4_delta::StateUpdatedOp::StateUpdated,
        patch,
    }))
}

/// `turn.failed` → `control.lastError`（2026-12-16 修复；规范见
/// `docs/specs/agent-c4-contract.md` §5.9a）。
///
/// 背景：`TurnFailed` 分支以前发 `phase: "error"` 但 `last_error: None`，而 UI 的
/// `composerError` 只读 `snapshot.control.lastError`，于是失败后界面零提示、零重试
/// 按钮——用户只看到自己那条消息悬着。`SessionErrorInfo` 在此之前整个 `crates/`
/// 从未被构造过。
///
/// 字段口径：
/// - `code`：`error.code` → `error.type` → `"runtime_error"`（与 `emit_turn_failed`
///   的既有 `runtime_error` 同口径）。
/// - `message`：`error.message`，空串兜底固定文案（空串会被 UI 渲染成空白提示）。
/// - `source`：`attribution.source` 或「有 provider 追踪事实」→ `provider`，否则 `runtime`。
/// - `recoverable`：`error.retryable` 或 `attribution.retryable` 为 true。
pub fn turn_failed_to_session_error(
    payload: &agent_protocol::session_event::TurnFailedPayload,
    at: i64,
) -> agent_protocol::v4_snapshot::SessionErrorInfo {
    use agent_protocol::v4_snapshot::{ErrorSource, SessionErrorInfo};

    let error = &payload.error;
    // attribution 是自由 JSON（`ProtocolErrorDetail.attribution: Option<Value>`），
    // 按需读两个键，不整包反序列化——provider 侧可能带额外字段。
    let attribution = error.attribution.as_ref().and_then(Value::as_object);
    let attribution_source = attribution
        .and_then(|map| map.get("source"))
        .and_then(Value::as_str);
    let attribution_retryable = attribution
        .and_then(|map| map.get("retryable"))
        .and_then(Value::as_bool);
    let has_provider_facts = attribution.is_some_and(|map| {
        map.get("providerId").is_some()
            || map.get("modelId").is_some()
            || map.get("statusCode").is_some()
            || map.get("providerKind").is_some()
    });
    let source = match attribution_source {
        Some("provider") => ErrorSource::Provider,
        Some("tool") => ErrorSource::Tool,
        Some("network") => ErrorSource::Network,
        _ if has_provider_facts => ErrorSource::Provider,
        _ => ErrorSource::Runtime,
    };
    let code = error
        .code
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            let trimmed = error.error_type.trim();
            (!trimmed.is_empty()).then_some(trimmed)
        })
        .unwrap_or("runtime_error")
        .to_string();
    let message = {
        let trimmed = error.message.trim();
        if trimmed.is_empty() {
            "session turn failed".to_string()
        } else {
            trimmed.to_string()
        }
    };
    let attribution = error
        .attribution
        .as_ref()
        .and_then(|value| serde_json::from_value(value.clone()).ok());
    SessionErrorInfo {
        code,
        message,
        recoverable: error.retryable.unwrap_or(false) || attribution_retryable.unwrap_or(false),
        at: Number::from(at),
        source,
        trace_id: None,
        detail: error.detail.clone(),
        underlying_error_message: error.underlying_error_message.clone(),
        underlying_error_detail: error.underlying_error_detail.clone(),
        attribution,
    }
}

/// `permission.requested` 事件 payload → `PendingInteraction`（§5.9d）。
///
/// 事件 payload 是 `agent_core::PermissionRequest` 的序列化（`permission_event_payload`
/// 剔掉了 sessionId/turnId 并加了 `fullAccessSupported`）。这里按需读字段而不是
/// 整包反序列化成 `PermissionRequest`：事件里 `sessionId` 已被剔除，强类型会失败。
pub fn permission_requested_to_pending(
    payload: &Value,
    at: i64,
) -> Option<agent_protocol::v4_snapshot::PendingInteraction> {
    use agent_protocol::v4_snapshot::{
        PendingInteraction, PendingInteractionKind, PendingInteractionPayload,
        PermissionRequestKind, PermissionRequestPayload, V4PermissionOption, V4PermissionOptionKind,
    };

    let interaction_id = payload
        .get("requestId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())?
        .to_string();
    let tool_call_id = payload
        .get("toolCallId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let tool_name = payload
        .get("toolName")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    // `summary` 用事件的 `reason`（`Tool has side effects and requires approval`
    // 之类）；空串兜底成工具名，避免弹窗标题空白。
    let summary = payload
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("{tool_name} requires approval"));
    let detail = payload.get("input").cloned().unwrap_or(Value::Null);
    let options = payload
        .get("options")
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| {
                    let object = entry.as_object()?;
                    let option_id = object.get("optionId").and_then(Value::as_str)?;
                    let name = object.get("name").and_then(Value::as_str)?;
                    // 事件的 `kind` 是 PermissionOptionKind（`allow_once` /
                    // `allow_project` / `deny`），v4 侧是 `allowOnce`/`allowAlways`/`deny`。
                    // 两套标签不同，必须显式映射——直接 serde 会全部落到兜底值。
                    let kind = match object.get("kind").and_then(Value::as_str) {
                        Some("allow_project") => V4PermissionOptionKind::AllowAlways,
                        Some("deny") => V4PermissionOptionKind::Deny,
                        Some("allow_once") => V4PermissionOptionKind::AllowOnce,
                        _ => V4PermissionOptionKind::AllowOnce,
                    };
                    Some(V4PermissionOption {
                        option_id: option_id.to_string(),
                        // v4 侧字段叫 `label`（不是事件的 `name`）。
                        label: name.to_string(),
                        kind,
                        // `response` 是回传运行时的完整答复；事件里已有该对象，
                        // 原样透传（缺省时由 UI 按 optionId 提交，不影响弹窗）。
                        response: object
                            .get("response")
                            .and_then(|raw| serde_json::from_value(raw.clone()).ok()),
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    Some(PendingInteraction {
        interaction_id,
        kind: PendingInteractionKind::Permission,
        // 工具行与审批项的关联需要 tool row 索引（本切片不做，登记在 §5.9d）。
        anchor_row_id: None,
        created_at: Number::from(at),
        auto_resolution: None,
        payload: PendingInteractionPayload::Permission(PermissionRequestPayload {
            kind: PermissionRequestKind::Permission,
            tool_call_id,
            tool_name,
            summary,
            detail,
            free_text: None,
            // `origin` 只表示「子智能体发起」（`InteractionOrigin` 带 childSessionId
            // 等字段）；主 turn 的审批没有该事实，保持 None。
            origin: None,
            display: None,
            full_access_option: None,
            options,
        }),
    })
}

/// 待处理交互的全量列表（协议该字段是数组替换语义，不是增量追加）。
pub fn pending_interactions_sorted(
    state: &LiveDeltaState,
) -> Vec<agent_protocol::v4_snapshot::PendingInteraction> {
    let mut items: Vec<_> = state.pending_interactions.values().cloned().collect();
    items.sort_by_key(|item| (item.created_at.as_i64().unwrap_or(0), item.interaction_id.clone()));
    items
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 回归：思考过程必须落成独立的 `Reasoning` 行。
    ///
    /// 此前 `event_to_deltas` 只映射 `TextDelta` / `ToolCall`，provider 即使产出
    /// `reasoning_delta` 也会被丢弃——界面表现为「回复没有思考过程」。
    #[test]
    fn reasoning_delta_creates_reasoning_rows() {
        let event = |seq: u64, delta: &str| {
            serde_json::from_value::<SessionEvent>(json!({
                "eventId": format!("evt_{seq}"),
                "sessionId": "sess_1",
                "seq": seq,
                "timestamp": 1000 + seq as i64,
                "type": "model.streaming",
                "payload": {
                    "assistantMessageId": "msg_a",
                    "kind": "reasoning_delta",
                    "delta": delta,
                    "done": false
                }
            }))
            .expect("model.streaming 事件")
        };

        let mut state = LiveDeltaState::from_snapshot(0);
        let first = event_to_deltas(&event(1, "先想一想"), &mut state);
        // 首个 delta 建行；同一 assistant 消息的后续 delta 追加到同一行。
        let appended_row = match first.as_slice() {
            [ConversationDelta::RowAppended(appended)] => {
                match &appended.row {
                    ConversationRow::Reasoning(row) => {
                        assert_eq!(row.text, "先想一想");
                        assert!(matches!(row.state, ReasoningState::Streaming));
                        Some(row.base.row_id.clone())
                    }
                    other => panic!("期望 Reasoning 行，实际 {other:?}"),
                }
            }
            other => panic!("期望一条 row.appended，实际 {other:?}"),
        };
        let row_id = appended_row.expect("reasoning 行必须有 row_id");

        let second = event_to_deltas(&event(2, "，再回答"), &mut state);
        match second.as_slice() {
            [ConversationDelta::RowDelta(delta)] => {
                assert_eq!(delta.row_id, row_id, "第二个 delta 必须追加到同一行");
                assert_eq!(delta.path, StreamablePath::Text);
                assert_eq!(delta.append, "，再回答");
            }
            other => panic!("期望一条 row.delta，实际 {other:?}"),
        }
        // 思考行与文本行互不干扰。
        assert!(state.text_rows.is_empty(), "reasoning 不应占用 text_rows");
    }

    #[test]
    fn file_changes_for_turn_projects_write_parts() {
        let user_data = json!({ "anchor": { "turnId": "turn_1" }, "role": "user" });
        let assistant_data = json!({ "anchor": { "turnId": "turn_1" }, "role": "assistant" });
        let write_part = json!({
            "type": "tool",
            "tool": "Write",
            "callID": "call_1",
            "state": {
                "input": { "file_path": "C:/ws/a.txt", "content": "line one\nline two\n" },
                "status": "completed"
            }
        });
        let user_parts: Vec<(String, Option<i64>, i64, Value)> = Vec::new();
        let assistant_parts = vec![("part_1".to_string(), Some(0), 2, write_part)];
        let messages = vec![
            ProjectedMessage {
                id: "msg_1",
                role: "user",
                sequence: Some(0),
                time_created: 1,
                data: &user_data,
                parts: &user_parts,
            },
            ProjectedMessage {
                id: "msg_2",
                role: "assistant",
                sequence: Some(1),
                time_created: 2,
                data: &assistant_data,
                parts: &assistant_parts,
            },
        ];
        let changes = file_changes_for_turn(&messages, "turn_1");
        assert_eq!(changes.files, 1);
        assert_eq!(changes.additions, 2);
        assert_eq!(changes.deletions, 0);
        assert_eq!(changes.items[0].path, "C:/ws/a.txt");
        assert_eq!(changes.items[0].write_count, 1);
        assert_eq!(changes.items[0].tool_names, vec!["Write"]);
        assert_eq!(changes.items[0].patches[0].old_lines.as_u64(), Some(0));
        assert_eq!(changes.items[0].patches[0].new_lines.as_u64(), Some(2));
        assert_eq!(
            changes.items[0].patches[0].lines,
            vec!["+line one", "+line two"]
        );

        // turnHeader 行带摘要（与 `v4/conversation/rowsRange` 的观察一致）。
        let rows = project_rows(&messages);
        let header = rows
            .iter()
            .find_map(|row| match row {
                ConversationRow::TurnHeader(header) => Some(header),
                _ => None,
            })
            .expect("turnHeader");
        let summary = header.file_changes.clone().expect("fileChanges");
        assert_eq!(summary.additions.as_u64(), Some(2));
        assert_eq!(summary.files.as_u64(), Some(1));
    }

    #[test]
    fn turn_ids_use_the_nearest_user_message_and_tool_status_is_preserved() {
        let user1 = json!({ "role": "user", "anchor": { "turnId": "t1" } });
        let user2 = json!({ "role": "user", "anchor": { "turnId": "t2" } });
        let assistant = json!({ "role": "assistant" });
        let text1 = json!({ "type": "text", "text": "a1" });
        let text2 = json!({ "type": "text", "text": "a2" });
        let failed_tool = json!({
            "type": "tool",
            "tool": "Read",
            "state": { "callID": "call_2", "status": "error", "input": {} }
        });
        let empty: Vec<(String, Option<i64>, i64, Value)> = Vec::new();
        let parts1 = vec![("p1".to_string(), Some(0), 2, text1)];
        let parts2 = vec![
            ("p2".to_string(), Some(0), 4, text2),
            ("p3".to_string(), Some(1), 5, failed_tool),
        ];
        let messages = vec![
            ProjectedMessage {
                id: "msg_1",
                role: "user",
                sequence: Some(0),
                time_created: 1,
                data: &user1,
                parts: &empty,
            },
            ProjectedMessage {
                id: "msg_2",
                role: "assistant",
                sequence: Some(1),
                time_created: 2,
                data: &assistant,
                parts: &parts1,
            },
            ProjectedMessage {
                id: "msg_3",
                role: "user",
                sequence: Some(2),
                time_created: 3,
                data: &user2,
                parts: &empty,
            },
            ProjectedMessage {
                id: "msg_4",
                role: "assistant",
                sequence: Some(3),
                time_created: 4,
                data: &assistant,
                parts: &parts2,
            },
        ];
        let rows = project_rows(&messages);
        let texts: Vec<(String, String)> = rows
            .iter()
            .filter_map(|row| match row {
                ConversationRow::AssistantText(text) => {
                    Some((text.base.turn_id.clone(), text.text.clone()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            texts,
            vec![
                ("msg_1".to_string(), "a1".to_string()),
                ("msg_3".to_string(), "a2".to_string())
            ]
        );
        let tool = rows
            .iter()
            .find_map(|row| match row {
                ConversationRow::ToolCall(tool) => Some(tool),
                _ => None,
            })
            .expect("tool row");
        assert_eq!(tool.status, ToolCallStatus::Error);
        assert_eq!(tool.base.turn_id, "msg_3");
    }

    #[test]
    fn live_state_continues_snapshot_row_ids_and_registers_rows() {
        let user1 = json!({ "role": "user", "anchor": { "turnId": "t1" } });
        let user2 = json!({ "role": "user", "anchor": { "turnId": "t2" } });
        let assistant = json!({ "role": "assistant" });
        let text = json!({ "type": "text", "text": "hello" });
        let tool = json!({
            "type": "tool",
            "tool": "Bash",
            "state": { "callID": "call_live", "status": "running", "input": {} }
        });
        let empty: Vec<(String, Option<i64>, i64, Value)> = Vec::new();
        let parts1 = vec![("p1".to_string(), Some(0), 2, text.clone())];
        let parts2 = vec![
            ("p2".to_string(), Some(0), 4, text),
            ("p3".to_string(), Some(1), 5, tool),
        ];
        let messages = vec![
            ProjectedMessage {
                id: "msg_1",
                role: "user",
                sequence: Some(0),
                time_created: 1,
                data: &user1,
                parts: &empty,
            },
            ProjectedMessage {
                id: "msg_2",
                role: "assistant",
                sequence: Some(1),
                time_created: 2,
                data: &assistant,
                parts: &parts1,
            },
            ProjectedMessage {
                id: "msg_3",
                role: "user",
                sequence: Some(2),
                time_created: 3,
                data: &user2,
                parts: &empty,
            },
            ProjectedMessage {
                id: "msg_4",
                role: "assistant",
                sequence: Some(3),
                time_created: 4,
                data: &assistant,
                parts: &parts2,
            },
        ];
        let rows = project_rows(&messages);
        let total = rows.len() as u64;
        let state = LiveDeltaState::from_snapshot_rows(total, &rows);
        assert_eq!(state.next_row_id, total + 1);
        // 两个 assistant 文本行都登记到 messageId，后续 delta 复用而不是新建。
        assert_eq!(
            state
                .text_rows
                .get("msg_2")
                .and_then(|row| row.base.row_id.as_u64()),
            Some(3)
        );
        assert_eq!(
            state
                .text_rows
                .get("msg_4")
                .and_then(|row| row.base.row_id.as_u64()),
            Some(6)
        );
        assert_eq!(
            state
                .tool_rows
                .get("call_live")
                .and_then(|row| row.base.row_id.as_u64()),
            Some(7)
        );
        let turn = state.turn_rows.as_ref().expect("turn rows");
        assert_eq!(turn.turn_id, "msg_3");
        assert_eq!(turn.header.base.row_id.as_u64(), Some(4));
        assert_eq!(turn.input_row_id, 5);
    }
}

#[cfg(test)]
mod pending_interaction_tests {
    use super::*;
    use agent_protocol::session_event::{SessionEvent, SessionEventType};

    fn permission_event(request_id: &str, tool_name: &str) -> SessionEvent {
        SessionEvent {
            event_id: format!("evt-{request_id}"),
            session_id: "sess_probe".to_string(),
            turn_id: Some("turn_0".to_string()),
            seq: 1,
            trace_id: None,
            timestamp: 1_700_000_000_000,
            delivery_kind: None,
            event_type: SessionEventType::PermissionRequested,
            payload: Some(serde_json::json!({
                "input": { "file_path": "a.txt", "content": "hello" },
                "reason": "Tool has side effects and requires approval",
                "requestId": request_id,
                "riskLevel": "medium",
                "options": [
                    { "kind": "allow_once", "name": "Allow once", "optionId": "allow_once" },
                    { "kind": "allow_project", "name": "Allow for project", "optionId": "allow_project" },
                    { "kind": "deny", "name": "Deny", "optionId": "deny" }
                ],
                "toolCallId": "call_1",
                "toolName": tool_name,
                "fullAccessSupported": true
            })),
        }
    }

    #[test]
    fn permission_requested_projects_to_pending_permission() {
        // §5.9d：这条链路缺失时，v4 UI 的审批弹窗永不出现（P0 缺陷）。
        let event = permission_event("req_1", "Write");
        let payload = event.payload.as_ref().expect("payload");
        let pending = permission_requested_to_pending(payload, 42).expect("必须投影出 pending");

        assert_eq!(pending.interaction_id, "req_1");
        assert_eq!(
            pending.kind,
            agent_protocol::v4_snapshot::PendingInteractionKind::Permission
        );
        assert_eq!(pending.created_at.as_i64(), Some(42));
        // anchorRowId 本切片不做（登记在 §5.9d）。
        assert!(pending.anchor_row_id.is_none());

        match &pending.payload {
            agent_protocol::v4_snapshot::PendingInteractionPayload::Permission(permission) => {
                assert_eq!(permission.tool_call_id, "call_1");
                assert_eq!(permission.tool_name, "Write");
                // summary 取事件的 reason，不是空串。
                assert_eq!(
                    permission.summary,
                    "Tool has side effects and requires approval"
                );
                assert_eq!(permission.detail["file_path"], "a.txt");
                // 三个选项都要在，且 kind 标签**跨协议映射**正确
                // （事件 allow_once/allow_project/deny → v4 allowOnce/allowAlways/deny）。
                assert_eq!(permission.options.len(), 3);
                assert_eq!(
                    permission.options[0].kind,
                    agent_protocol::v4_snapshot::V4PermissionOptionKind::AllowOnce
                );
                assert_eq!(
                    permission.options[1].kind,
                    agent_protocol::v4_snapshot::V4PermissionOptionKind::AllowAlways,
                    "allow_project 必须映射成 allowAlways，不是兜底的 allowOnce"
                );
                assert_eq!(
                    permission.options[2].kind,
                    agent_protocol::v4_snapshot::V4PermissionOptionKind::Deny
                );
                // label 取事件的 name。
                assert_eq!(permission.options[0].label, "Allow once");
                // 主 turn 的审批没有子智能体 origin。
                assert!(permission.origin.is_none());
            }
            other => panic!("payload 必须是 permission，实际 {other:?}"),
        }
    }

    #[test]
    fn permission_event_without_request_id_is_ignored() {
        // 没有 requestId 就无法与 PermissionResolved 配对，投影成 None 而不是
        // 造一个空 id 的弹窗（空 id 会让用户的答复无处可去）。
        let payload = serde_json::json!({ "toolName": "Write", "reason": "x" });
        assert!(permission_requested_to_pending(&payload, 1).is_none());
    }

    #[test]
    fn permission_requested_emits_state_update_with_pending_list() {
        let event = permission_event("req_1", "Write");
        let mut state = LiveDeltaState::from_snapshot(0);
        let deltas = event_to_deltas(&event, &mut state);

        // 必须发一帧 state.updated，且 pendingInteractions 是「当前全部待处理项」
        // 的全量列表（协议是数组替换语义）。
        let patch = deltas
            .iter()
            .find_map(|delta| match delta {
                ConversationDelta::StateUpdated(update) => Some(&update.patch),
                _ => None,
            })
            .expect("PermissionRequested 必须产出 state.updated");
        let items = patch
            .pending_interactions
            .as_ref()
            .expect("patch 必须带 pendingInteractions");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].interaction_id, "req_1");
        // 状态里也留下了（下一次全量发送要包含它）。
        assert_eq!(state.pending_interactions.len(), 1);
    }

    #[test]
    fn permission_resolved_removes_the_pending_item() {
        let mut state = LiveDeltaState::from_snapshot(0);
        let requested = permission_event("req_1", "Write");
        let _ = event_to_deltas(&requested, &mut state);
        assert_eq!(state.pending_interactions.len(), 1);

        let resolved = SessionEvent {
            event_id: "evt-resolved".to_string(),
            session_id: "sess_probe".to_string(),
            turn_id: Some("turn_0".to_string()),
            seq: 2,
            trace_id: None,
            timestamp: 1_700_000_001_000,
            delivery_kind: None,
            event_type: SessionEventType::PermissionResolved,
            payload: Some(serde_json::json!({
                "requestId": "req_1",
                "toolCallId": "call_1",
                "decision": "allow_once"
            })),
        };
        let deltas = event_to_deltas(&resolved, &mut state);
        let patch = deltas
            .iter()
            .find_map(|delta| match delta {
                ConversationDelta::StateUpdated(update) => Some(&update.patch),
                _ => None,
            })
            .expect("PermissionResolved 必须产出 state.updated");
        // 列表变空（UI 据此关弹窗）。
        assert_eq!(patch.pending_interactions.as_deref(), Some(&[][..]));
        assert!(state.pending_interactions.is_empty());
    }

    #[test]
    fn turn_failed_resets_input_routing_to_start_now() {
        let started = SessionEvent {
            event_id: "evt-turn-started".to_string(),
            session_id: "sess_probe".to_string(),
            turn_id: Some("turn_1".to_string()),
            seq: 1,
            trace_id: None,
            timestamp: 1_700_000_000_000,
            delivery_kind: None,
            event_type: SessionEventType::TurnStarted,
            payload: Some(serde_json::json!({
                "turnNumber": 1,
                "input": "hi",
                "messageId": "turn_1"
            })),
        };
        let mut state = LiveDeltaState::from_snapshot(0);
        let started_deltas = event_to_deltas(&started, &mut state);
        let running_patch = started_deltas
            .iter()
            .find_map(|delta| match delta {
                ConversationDelta::StateUpdated(update) => Some(&update.patch),
                _ => None,
            })
            .expect("TurnStarted 必须产出 state.updated");
        assert_eq!(
            running_patch.input_routing.as_ref().map(|routing| &routing.mode),
            Some(&InputRoutingMode::Enqueue),
            "running 时输入路由为 enqueue"
        );

        let failed = SessionEvent {
            event_id: "evt-turn-failed".to_string(),
            session_id: "sess_probe".to_string(),
            turn_id: Some("turn_1".to_string()),
            seq: 2,
            trace_id: None,
            timestamp: 1_700_000_001_000,
            delivery_kind: None,
            event_type: SessionEventType::TurnFailed,
            payload: Some(serde_json::json!({
                "turnPhase": "error",
                "error": {
                    "type": "provider_error",
                    "message": "boom",
                    "code": "provider_error"
                }
            })),
        };
        let failed_deltas = event_to_deltas(&failed, &mut state);
        let failed_patch = failed_deltas
            .iter()
            .find_map(|delta| match delta {
                ConversationDelta::StateUpdated(update) => Some(&update.patch),
                _ => None,
            })
            .expect("TurnFailed 必须产出 state.updated");
        assert_eq!(
            failed_patch.input_routing.as_ref().map(|routing| &routing.mode),
            Some(&InputRoutingMode::StartNow),
            "失败终态必须把 inputRouting 复位为 startNow，否则 UI 卡在加入队列"
        );
        assert_eq!(failed_patch.control.as_ref().map(|control| control.can_stop), Some(false));
    }
}
