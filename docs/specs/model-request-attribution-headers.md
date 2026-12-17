# Spec：模型请求的归因 header（跨实现对齐）

状态：2026-12-17 首版（因 OpenCode Go 的 400 报错立项）。
真源：`apps/mode-cli/packages/adapters/src/model/runner-attribution.ts`（Node runner）。

## 1. 问题

Node runner 在每次模型请求上附加归因 header：

| header | 值 | 条件 |
| --- | --- | --- |
| `x-request-id` | `requestId` | 恒发 |
| `x-mode-session-type` | `main` / `subagent` / `other` | 恒发 |
| `x-mode-trace-id` | `traceId` | 恒发 |
| `x-query-id` | `queryId` 剥 `query_` 前缀 | 有值才发 |
| `x-session-id` | `sessionId` 剥 `sess_` / `subagent_agent_` 前缀 | 有值才发 |
| **`x-opencode-session`** | 同 `x-session-id` 的值 | **仅当 baseUrl 是 `*.opencode.ai` 且 path 恰为 `/zen/go/v1`** |

**Rust agent-server 一个都不发。** 桌面端默认跑 Rust agent
（`spawn runtime=rust`），所以这些 header 在桌面上全部缺失。

`x-opencode-session` 缺失的后果不是「观测数据少一点」而是**请求被拒**：

```
HTTP 400: Request is missing x-opencode-session and cannot be routed efficiently.
```

OpenCode 官方文档：客户端应为每个会话发送稳定的 session ID，用于路由优化与
prompt 缓存。这是**功能性必需**，不是可选遥测。

## 2. 规则

Rust 侧（`crates/agent-server`）在构造 provider 请求时补齐上表全部 header，
取值口径与 Node runner 逐条对齐：

- `x-opencode-session` 只在**同一条 baseUrl 判定**下附加：host 为
  `opencode.ai` 或其子域，且 path 归一（去尾斜杠、小写）后等于 `/zen/go/v1`。
- 值取 sessionId，剥掉内部前缀 `sess_`、`subagent_agent_`（两者都试，剥完为空
  则保留原值）。理由与 Node 侧注释一致：这些前缀是 CLI 存储/事件归因的实现
  细节，不应跨网络边界暴露给上游。
- 无 sessionId 时不发该 header（Node 侧同样行为）。

**已知缺口（本切片不做，登记）**：`/zen/v1`（Zen 付费模板）的 Node 侧不发
`x-opencode-session`。若该端点在服务端同样强制，需要两侧一起改判定条件——先
以 Node 行为为准，不单方面扩展。

## 3. 实现位置

- 判定函数与 header 组装放在 `crates/agent-server/src/provider_config.rs`
  （`ResolvedProvider` → `extra_headers` 的唯一出口），不改三个 HTTP 适配器。
- `extra_headers` 对默认头是**替换**语义（见 `AnthropicMessagesConfig` 文档），
  因此这些 header 不会与用户配置的 `api.headers` 冲突两次——同名只留一条。

## 4. 验收

- 单元测试：baseUrl 判定（`/zen/go/v1` 命中；`/zen/v1`、`/v1`、非 opencode
  域名不命中）与 sessionId 前缀剥离（`sess_x` → `x`，无前缀原样）。
- 真实请求：配置 opencode-go 模板后发一轮对话，请求头包含
  `x-opencode-session` 且值与会话 id 一致，不再返回 400。

