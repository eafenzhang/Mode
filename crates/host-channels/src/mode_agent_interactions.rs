//! Agent 反向审批请求的宿主侧接线（`interaction/requestPermission` /
//! `interaction/requestUserInput`）。
//!
//! ## 为什么需要
//!
//! Rust `agent-server` 为每个会话都装了 `ProtocolPermissionHandler`（见
//! `methods/create.rs`），因此**运行时一定会**发出这两类反向请求并阻塞等应答。
//! 宿主若没有处理器，协议层会回 `-32601 Method not found`，而 agent 侧
//! `reverse.rs` 把任何错误应答一律当 **deny** —— 用户看不到弹窗，工具调用直接被拒。
//!
//! ## 事件顺序（唯一所有者 = 本模块的 pending 表）
//!
//! ```text
//! agent ──request──▶ handler ──存入 pending(protocolRequestId)──▶ 广播事件给 renderer
//! renderer ──resolveInteraction{sessionId, interactionId, answer}──▶ take(pending)
//!          └─ 命中：ReplyHandle.respond(result) → agent 继续
//!          └─ 未命中：ACK 为 noop（晚到/重复，幂等）
//! ```
//!
//! 幂等边界：同一 `(sessionId, interactionId)` 只允许回执一次；agent 重发同一业务
//! `requestId` 时刷新 protocolRequestId 但**不重复广播**（否则多问题 AskUserQuestion
//! 会在用户翻页时被重置回第一页——与 Node 侧同一判定）。
//!
//! 超时：agent 侧自己有 `reply_timeout`，到点 en dash 由它 deny；这里不重复计时，
//! 但连接关闭时必须清空 pending，避免 ReplyHandle 泄漏到下一次连接。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use agent_process::{ReplyHandle, RequestHandler, RequestReply};
use serde_json::Value;

/// `interaction/requestPermission`
pub const REQUEST_PERMISSION_METHOD: &str = "interaction/requestPermission";
/// `interaction/requestUserInput`
pub const REQUEST_USER_INPUT_METHOD: &str = "interaction/requestUserInput";

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct InteractionKey {
    session_id: String,
    interaction_id: String,
}

#[derive(Clone)]
struct PendingInteraction {
    reply: ReplyHandle,
    /// 原始请求 payload（`interaction/requestPermission` 的 params）。
    ///
    /// 保留它是因为**答复的语义不能脱离请求解释**：UI 只送 `optionId`，而 agent
    /// 需要规范的 `PermissionResponse`（`{decision,...}`）。`optionId` 是请求侧
    /// `options[]` 里的键，只有和请求放在一起才能翻译（§5.9f）。
    request: Value,
}

/// 取走的登记项：回执句柄 + 当时的原始请求（§5.9f 的翻译输入）。
pub struct PendingEntry {
    pub reply: ReplyHandle,
    pub request: Value,
}

/// 待回执交互的唯一所有者。
#[derive(Default)]
pub struct PendingInteractions {
    entries: Mutex<HashMap<InteractionKey, PendingInteraction>>,
    /// 请求处理器是否已注册（去重）。多个频道共享同一张表时只能挂一个
    /// `interaction_request_handler`——否则「谁先处理」取决于构造顺序
    /// （见 agent-c4-contract.md §5.9g）。
    handler_registered: std::sync::atomic::AtomicBool,
}

impl PendingInteractions {
    pub fn new() -> Self {
        Self::default()
    }

    /// 申请注册请求处理器；只有第一次返回 `true`（§5.9g）。
    pub fn register_handler_once(&self) -> bool {
        !self
            .handler_registered
            .swap(true, std::sync::atomic::Ordering::SeqCst)
    }

    /// 登记一条待回执交互；返回 `true` 表示这是新交互（应当广播给 UI）。
    ///
    /// 已存在同 key 时**只刷新** ReplyHandle，不重复广播（agent 恢复丢失 protocol id
    /// 时会重发同一业务 requestId）。
    fn insert(&self, key: InteractionKey, reply: ReplyHandle, request: Value) -> bool {
        let mut entries = self.lock();
        let is_new = !entries.contains_key(&key);
        entries.insert(key, PendingInteraction { reply, request });
        is_new
    }

    /// 取走一条待回执交互；未命中返回 None（晚到/重复回执走 noop）。
    pub fn take(&self, session_id: &str, interaction_id: &str) -> Option<ReplyHandle> {
        self.take_entry(session_id, interaction_id)
            .map(|entry| entry.reply)
    }

    /// 取走登记项（含原始请求）；答复需要按请求翻译时用这个（§5.9f）。
    pub fn take_entry(&self, session_id: &str, interaction_id: &str) -> Option<PendingEntry> {
        let key = InteractionKey {
            session_id: session_id.to_string(),
            interaction_id: interaction_id.to_string(),
        };
        self.lock()
            .remove(&key)
            .map(|entry| PendingEntry {
                reply: entry.reply,
                request: entry.request,
            })
    }

    /// 连接关闭时清空：ReplyHandle 已随连接失效，继续持有只会延迟释放。
    pub fn clear(&self) {
        self.lock().clear();
    }

    pub fn len(&self) -> usize {
        self.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<InteractionKey, PendingInteraction>> {
        self.entries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }
}

/// 广播给 renderer 的交互事件应答体（与 Node 侧 `permission.request` /
/// `userInput.request` 同名，UI 已有消费方）。
fn broadcast(event: &str, request: &Value, session_id: &str) -> Value {
    serde_json::json!({
        "type": event,
        "sessionId": session_id,
        "request": request,
    })
}

/// 从 `resolveInteraction` 信封里取业务 interactionId（= 请求的 `requestId`）。
pub fn interaction_id_of(payload: &Value) -> Option<String> {
    payload
        .get("interactionId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// 回执体：agent 侧 `PermissionResponse` / userInput 应答读的是 `answer` 对象。
///
/// 字段集合由 TS schema 定义（`optionId` / `freeText` / `action` / `content`）。
pub fn interaction_answer_result(payload: &Value) -> Value {
    payload.get("answer").cloned().unwrap_or(Value::Null)
}

/// 回执体，按原始请求把 `optionId` 翻成 `PermissionResponse`（§5.9f）。
///
/// 为什么必须翻译：UI 送的是 `{optionId:"allow_once"}`，而 agent 侧
/// `ProtocolPermissionHandler` 期待 `{decision:"allow",...}`。原样回传会让
/// agent 反序列化失败并按 `denied` 处理——工具静默不执行（实测：审批点「允许」
/// 后 `tool_usage` 停在 running、文件没写出来）。
///
/// 分工：
/// - `answer` 已带 `decision` → 原样使用（新客户端/手工构造）；
/// - 否则用 `optionId` 在请求的 `options[]` 里查 `response` 回传；
/// - 查不到（含没给 optionId）→ `denied`，绝不放行未知答复。
pub fn interaction_answer_with_request(payload: &Value, request: &Value) -> Value {
    let answer = payload.get("answer").cloned().unwrap_or(Value::Null);
    if answer.get("decision").is_some() {
        return answer;
    }
    let option_id = answer
        .get("optionId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let Some(option_id) = option_id else {
        return denied_permission_response("no optionId in answer");
    };
    let matched = request
        .get("options")
        .and_then(Value::as_array)
        .and_then(|options| {
            options.iter().find(|option| {
                option.get("optionId").and_then(Value::as_str) == Some(option_id)
            })
        })
        .and_then(|option| option.get("response"))
        .cloned();
    match matched {
        Some(response) if response.get("decision").is_some() => response,
        _ => denied_permission_response("unknown optionId"),
    }
}

/// 与 `agent_core` 的 `denied()` 同形的拒绝答复（该模块不对外暴露构造函数）。
fn denied_permission_response(reason: &str) -> Value {
    serde_json::json!({ "decision": "deny", "reason": reason })
}

/// 构造覆盖两类审批请求的 `RequestHandler`，追加到既有处理器之后。
///
/// `emit` 负责把事件投给 renderer（由频道的事件订阅面提供）；
/// 返回 `false` 表示当前没有订阅者 —— 此时仍保留 pending（renderer 可能稍后挂上），
/// 但不上报，避免把「无 UI」误当成「已展示」。
pub fn interaction_request_handler(
    pending: Arc<PendingInteractions>,
    emit: impl Fn(Value) -> bool + Send + Sync + 'static,
) -> RequestHandler {
    Arc::new(move |request: &Value, reply: ReplyHandle| {
        let method = request.get("method").and_then(Value::as_str).unwrap_or("");
        let event = match method {
            REQUEST_PERMISSION_METHOD => "permission.request",
            REQUEST_USER_INPUT_METHOD => "userInput.request",
            _ => return RequestReply::NotHandled,
        };
        let params = match request.get("params") {
            Some(params @ Value::Object(_)) => params.clone(),
            _ => {
                return RequestReply::Error {
                    code: -32602,
                    message: "Invalid interaction request params".to_string(),
                };
            }
        };
        // 业务键从 params 读；缺失时无法与回执配对，直接按协议错误拒绝，
        // 而不是挂一条永远等不到回执的 pending。
        let session_id = params
            .get("sessionId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let interaction_id = params
            .get("requestId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if session_id.is_empty() || interaction_id.is_empty() {
            return RequestReply::Error {
                code: -32602,
                message: "Interaction request is missing sessionId/requestId".to_string(),
            };
        }
        let key = InteractionKey {
            session_id: session_id.clone(),
            interaction_id,
        };
        let is_new = pending.insert(key, reply, params.clone());
        if is_new {
            let _ = emit(broadcast(event, &params, &session_id));
        }
        // 回执由 `resolveInteraction` 命令异步送达。
        RequestReply::Deferred
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 只验证「登记 / 去重 / 取走 / 清空」这套状态机。
    ///
    /// `ReplyHandle` 无法在单元测试里构造（它绑定一条真实协议连接），因此 handler
    /// 的端到端行为由集成测试覆盖；这里锁住最容易回归的那部分：幂等与配对键。
    fn key(session: &str, id: &str) -> InteractionKey {
        InteractionKey {
            session_id: session.to_string(),
            interaction_id: id.to_string(),
        }
    }

    fn insert(pending: &PendingInteractions, session: &str, id: &str) -> bool {
        // 用占位句柄验证状态机：这里只关心 key 的存在性，不发送任何帧。
        pending.insert(
            key(session, id),
            ReplyHandle::detached_for_test(),
            Value::Null,
        )
    }

    #[test]
    fn first_insert_is_new_and_repeat_is_not() {
        let pending = PendingInteractions::new();
        assert!(insert(&pending, "s1", "r1"), "首次登记应视为新交互");
        assert!(!insert(&pending, "s1", "r1"), "重发不得重复广播");
        assert_eq!(pending.len(), 1);
    }

    #[test]
    fn take_removes_and_second_take_is_none() {
        let pending = PendingInteractions::new();
        insert(&pending, "s1", "r1");
        assert!(pending.take("s1", "r1").is_some());
        assert!(pending.take("s1", "r1").is_none(), "重复回执必须为空（noop 语义）");
        assert!(pending.is_empty());
    }

    #[test]
    fn keys_are_scoped_by_session() {
        let pending = PendingInteractions::new();
        insert(&pending, "s1", "r1");
        assert!(
            pending.take("s2", "r1").is_none(),
            "不同会话的同名 interactionId 不得互相回执"
        );
    }

    #[test]
    fn clear_drops_everything_on_disconnect() {
        let pending = PendingInteractions::new();
        insert(&pending, "s1", "r1");
        insert(&pending, "s2", "r2");
        assert_eq!(pending.len(), 2);
        pending.clear();
        assert!(pending.is_empty());
    }

    #[test]
    fn broadcast_shape_matches_node_event_names() {
        let request = serde_json::json!({ "sessionId": "s1", "requestId": "r1" });
        let permission = broadcast("permission.request", &request, "s1");
        assert_eq!(permission["type"], "permission.request");
        assert_eq!(permission["sessionId"], "s1");
        assert_eq!(permission["request"]["requestId"], "r1");

        let input = broadcast("userInput.request", &request, "s1");
        assert_eq!(input["type"], "userInput.request");
    }
}

#[cfg(test)]
mod answer_translation_tests {
    use super::*;

    /// 真实请求形状（`PermissionRequest` 序列化后的 params）。
    fn permission_request() -> Value {
        serde_json::json!({
            "requestId": "req_1",
            "toolCallId": "call_1",
            "toolName": "Write",
            "reason": "Tool has side effects and requires approval",
            "input": { "file_path": "a.txt" },
            "options": [
                {
                    "optionId": "allow_once",
                    "kind": "allow_once",
                    "name": "Allow once",
                    "response": { "decision": "allow", "reason": "Approved once" }
                },
                {
                    "optionId": "allow_project",
                    "kind": "allow_project",
                    "name": "Always allow in this project",
                    "response": { "decision": "allow", "reason": "Approved for this project" }
                },
                {
                    "optionId": "deny",
                    "kind": "deny",
                    "name": "Deny",
                    "response": { "decision": "deny", "reason": "Denied" }
                }
            ]
        })
    }

    #[test]
    fn option_id_is_translated_to_the_agent_permission_response() {
        // §5.9f：UI 只送 optionId，agent 要 {decision,...}。不翻译 = 工具静默不执行。
        let request = permission_request();
        let answer = serde_json::json!({ "answer": { "optionId": "allow_once" } });
        let result = interaction_answer_with_request(&answer, &request);
        assert_eq!(result["decision"], "allow");
        assert_eq!(result["reason"], "Approved once");
    }

    #[test]
    fn allow_project_maps_to_its_own_response() {
        let request = permission_request();
        let answer = serde_json::json!({ "answer": { "optionId": "allow_project" } });
        let result = interaction_answer_with_request(&answer, &request);
        // 不能落到 allow_once 的答复上（两条选项语义不同）。
        assert_eq!(result["reason"], "Approved for this project");
    }

    #[test]
    fn deny_option_maps_to_deny() {
        let request = permission_request();
        let answer = serde_json::json!({ "answer": { "optionId": "deny" } });
        assert_eq!(
            interaction_answer_with_request(&answer, &request)["decision"],
            "deny"
        );
    }

    #[test]
    fn unknown_or_missing_option_id_falls_back_to_deny() {
        let request = permission_request();
        // 未知 optionId：绝不放行。
        let unknown = serde_json::json!({ "answer": { "optionId": "allow_everything" } });
        assert_eq!(
            interaction_answer_with_request(&unknown, &request)["decision"],
            "deny"
        );
        // 完全没带 optionId。
        let empty = serde_json::json!({ "answer": {} });
        assert_eq!(
            interaction_answer_with_request(&empty, &request)["decision"],
            "deny"
        );
        // 没有 answer 键。
        let bare = serde_json::json!({});
        assert_eq!(
            interaction_answer_with_request(&bare, &request)["decision"],
            "deny"
        );
    }

    #[test]
    fn already_canonical_answer_passes_through() {
        // 已带 decision 的答复原样使用（未来客户端直接送 PermissionResponse）。
        let request = permission_request();
        let canonical = serde_json::json!({
            "answer": { "decision": "allow", "reason": "custom", "modifiedInput": { "x": 1 } }
        });
        let result = interaction_answer_with_request(&canonical, &request);
        assert_eq!(result["reason"], "custom");
        assert_eq!(result["modifiedInput"]["x"], 1);
    }

    #[test]
    fn pending_entry_keeps_the_original_request() {
        // take_entry 必须带回请求——答复翻译依赖它。
        let pending = PendingInteractions::new();
        let request = permission_request();
        pending.insert(
            InteractionKey {
                session_id: "s1".to_string(),
                interaction_id: "req_1".to_string(),
            },
            agent_process::ReplyHandle::detached_for_test(),
            request.clone(),
        );
        let entry = pending.take_entry("s1", "req_1").expect("登记项");
        assert_eq!(entry.request["requestId"], "req_1");
        assert_eq!(entry.request["options"].as_array().map(Vec::len), Some(3));
        // 取走后不再命中（重复回执走 noop）。
        assert!(pending.take_entry("s1", "req_1").is_none());
    }
}
