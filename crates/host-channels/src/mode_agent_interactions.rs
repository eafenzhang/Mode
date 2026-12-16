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
}

/// 待回执交互的唯一所有者。
#[derive(Default)]
pub struct PendingInteractions {
    entries: Mutex<HashMap<InteractionKey, PendingInteraction>>,
}

impl PendingInteractions {
    pub fn new() -> Self {
        Self::default()
    }

    /// 登记一条待回执交互；返回 `true` 表示这是新交互（应当广播给 UI）。
    ///
    /// 已存在同 key 时**只刷新** ReplyHandle，不重复广播（agent 恢复丢失 protocol id
    /// 时会重发同一业务 requestId）。
    fn insert(&self, key: InteractionKey, reply: ReplyHandle) -> bool {
        let mut entries = self.lock();
        let is_new = !entries.contains_key(&key);
        entries.insert(key, PendingInteraction { reply });
        is_new
    }

    /// 取走一条待回执交互；未命中返回 None（晚到/重复回执走 noop）。
    pub fn take(&self, session_id: &str, interaction_id: &str) -> Option<ReplyHandle> {
        let key = InteractionKey {
            session_id: session_id.to_string(),
            interaction_id: interaction_id.to_string(),
        };
        self.lock().remove(&key).map(|entry| entry.reply)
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
/// 直接原样回传 `payload.answer`：字段集合由 TS schema 定义（`optionId` /
/// `freeText` / `action` / `content`），Rust 侧不重复建模，避免两处定义漂移。
pub fn interaction_answer_result(payload: &Value) -> Value {
    payload.get("answer").cloned().unwrap_or(Value::Null)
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
        let is_new = pending.insert(key, reply);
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
        pending.insert(key(session, id), ReplyHandle::detached_for_test())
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
