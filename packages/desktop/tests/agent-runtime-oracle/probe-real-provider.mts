// 真实 provider 端到端：用**产品构建的 Rust agent**（target/debug/agent/glm/mode-agent.exe）
// 打真实模型端点，验证 发消息 → 思考 → 工具 → 回复 四段。
//
// 用法：
//   node --import tsx packages/desktop/tests/agent-runtime-oracle/probe-real-provider.mts
//
// 与 probe-full-turn 的分工：
// - probe-full-turn：mock provider，验证**运行时逻辑**（确定、可重复、无网络）；
// - 本探针：真实 provider，验证**整条产品链路**（含真实 SSE、鉴权、baseUrl 拼接）。
//
// 为什么要单独写：mock 无法暴露「baseUrl 带 /v1 时 messages_url 拼错」这类缺陷
//（mock 的 baseUrl 由探针自己给，不经归一化逻辑）。真实端点是唯一能证伪它的地方。
//
// 前置：`MODE_PERSONAL_PROVIDER_CONFIG_FILE` 指向含可用凭据的 provider 配置。
// 缺配置时探针会打印明确原因并跳过（exit 0），不伪装成失败。
import { spawn } from "node:child_process";
import { existsSync, readFileSync } from "node:fs";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const REPO_ROOT = fileURLToPath(new URL("../../../../", import.meta.url));
const AGENT_BINARY = join(REPO_ROOT, "target", "debug", "agent", "glm", "mode-agent.exe");

type Frame = { id?: unknown; method?: unknown; params?: unknown; result?: unknown; error?: unknown };

/**
 * 对 agent 的反向请求给出保守应答。
 *
 * 取值来自 `crates/agent-server/src/reverse.rs` 的 `RuntimePreferences::fallback()`
 *（spec §1.3 的宿主应答表）：探针只验证链路，不改产品默认行为。
 * 未知方法回 `{}`——agent 对未建模字段是「宿主怎么答就怎么用」。
 */
function replyToReverseRequest(method: string): Record<string, unknown> | null {
  if (method === "session/requestRuntimePreferences") {
    return {
      askUserQuestionAutoResolutionEnabled: true,
      nativeSearchEnhancementsEnabled: false,
      memoryEnabled: false,
      modelContextBudgetStrategy: "preflight-v1",
    };
  }
  // 其余（providerRuntimeHeaders 等）：给空对象即可，agent 会走自己的默认。
  return {};
}

function readProviderConfig(): { providerId: string; modelId: string; baseUrl: string } | null {
  const explicit = process.env.MODE_PERSONAL_PROVIDER_CONFIG_FILE?.trim();
  const candidate =
    explicit && existsSync(explicit)
      ? explicit
      : process.env.USERPROFILE
        ? join(process.env.USERPROFILE, ".mode", "v2", "provider_config.json")
        : null;
  if (candidate === null || !existsSync(candidate)) return null;
  try {
    // 只读结构，不打印任何凭据字段。
    const raw = JSON.parse(readFileSync(candidate, "utf8")) as {
      config?: {
        providerConfigRules?: { providerRules?: Array<Record<string, unknown>> };
        modelConfigRules?: { providerModelRules?: Array<Record<string, unknown>> };
      };
    };
    const provider = raw.config?.providerConfigRules?.providerRules?.find(
      (rule) => (rule.enabled as boolean | undefined) !== false,
    );
    const model = raw.config?.modelConfigRules?.providerModelRules?.find(
      (rule) => rule.providerId === provider?.providerId,
    );
    if (!provider || !model) return null;
    const api = provider.config as { api?: { baseUrl?: unknown } } | undefined;
    return {
      providerId: String(provider.providerId),
      modelId: String(model.modelId),
      baseUrl: typeof api?.api?.baseUrl === "string" ? api.api.baseUrl : "(unknown)",
    };
  } catch {
    return null;
  }
}

async function main(): Promise<void> {
  const config = readProviderConfig();
  console.log("=== 前置 ===");
  console.log(`agent binary: ${existsSync(AGENT_BINARY) ? "存在" : "缺失"}`);
  if (!existsSync(AGENT_BINARY)) {
    console.log("跳过：请先 `cargo build -p agent-server` 并暂存到 target/debug/agent/glm/。");
    return;
  }
  if (config === null) {
    console.log("跳过：未找到 provider 配置（MODE_PERSONAL_PROVIDER_CONFIG_FILE 或 ~/.mode/v2）。");
    return;
  }
  console.log(`provider: ${config.providerId} / 模型: ${config.modelId}`);
  console.log(`baseUrl: ${config.baseUrl}  ← 这一行用于核对 /v1 归一化`);

  const dataRoot = await mkdtemp(join(tmpdir(), "mode-real-"));
  const cwd = await mkdtemp(join(tmpdir(), "mode-real-ws-"));
  await writeFile(join(cwd, "README.md"), "# Demo\n\n这是真实链路测试工作区。\n", "utf8");

  const child = spawn(AGENT_BINARY, ["app-server", "--stdio"], {
    cwd,
    env: {
      ...process.env,
      MODE_DATA_BASE_DIR: dataRoot,
      MODE_HOME: dataRoot,
      HOME: dataRoot,
      USERPROFILE: dataRoot,
      // 必须显式指向真实配置：上面把 HOME/USERPROFILE 改到了临时目录，
      // 默认查找路径因此失效，provider 会在 turn 里报
      // `缺少 MODE_BUILTIN_PROVIDER_CONFIG_FILE / MODE_PERSONAL_PROVIDER_CONFIG_FILE`。
      ...(process.env.MODE_PERSONAL_PROVIDER_CONFIG_FILE
        ? { MODE_PERSONAL_PROVIDER_CONFIG_FILE: process.env.MODE_PERSONAL_PROVIDER_CONFIG_FILE }
        : {}),
      MODE_BUILTIN_PROVIDER_CONFIG_FILE:
        process.env.MODE_BUILTIN_PROVIDER_CONFIG_FILE ??
        join(REPO_ROOT, "config", "provider", "mode-builtin.json"),
    },
    stdio: ["pipe", "pipe", "pipe"],
  });

  let buffer = "";
  const frames: Frame[] = [];
  let stderr = "";
  const waiters = new Map<number, (frame: Frame) => void>();
  let seq = 0;

  const send = (payload: Record<string, unknown>): Promise<Frame> => {
    const id = ++seq;
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error(`请求超时: ${String(payload.method)}`)), 120_000);
      waiters.set(id, (frame) => {
        clearTimeout(timer);
        resolve(frame);
      });
      // 帧形状与 driver 一致：`{id, method, params}`，**不带** `jsonrpc: "2.0"`。
      // 协议客户端对信封做严格解析（未知字段会整帧拒收），多写一个字段就会
      // 表现为「没有应答」而不是报错——那是本探针第一版的真实故障。
      child.stdin?.write(`${JSON.stringify({ id, method: payload.method, params: payload.params })}\n`);
    });
  };

  child.stdout?.on("data", (chunk: Buffer) => {
    buffer += chunk.toString();
    let index = buffer.indexOf("\n");
    while (index >= 0) {
      const line = buffer.slice(0, index).trim();
      buffer = buffer.slice(index + 1);
      index = buffer.indexOf("\n");
      if (line.length === 0) continue;
      try {
        const frame = JSON.parse(line) as Frame;
        // agent 发出的**反向请求**必须应答，否则它等满 15s 超时（REVERSE_REPLY_TIMEOUT）。
        // 真实产品的 Host 会应答这些请求；探针若不答，turn 就走不下去 ——
        // 这是本探针第二版的真实故障（订阅了却收不到任何 turn 事件）。
        if (
          frame.id !== undefined &&
          typeof frame.method === "string" &&
          frame.result === undefined &&
          frame.error === undefined
        ) {
          const reply = replyToReverseRequest(frame.method);
          child.stdin?.write(
            `${JSON.stringify({ id: frame.id, result: reply ?? {} })}\n`,
          );
          frames.push(frame);
          continue;
        }
        frames.push(frame);
        if (typeof frame.id === "number") waiters.get(frame.id)?.(frame);
      } catch {
        /* 非 JSON 行忽略 */
      }
    }
  });
  child.stderr?.on("data", (chunk: Buffer) => {
    stderr += chunk.toString();
  });

  try {
    // 建会话：`workspace` 需要 `workspacePath` + `workspaceKey`（后者是身份键，
      // 本地场景与路径同值；远端场景会换成 workspaceIdentity）。
    // 建会话时**必须**绑定模型：`send` 的 `modelSelection` 不足以让 turn 继续，
    // 缺会话级模型会得到 `CONFIGURATION_ERROR: Select a model before continuing`
    // （本探针第三版的真实故障 —— turn.started 后立刻 turn.failed）。
    const created = await send({
      method: "session/create",
      params: {
        workspace: { workspacePath: cwd, workspaceKey: cwd },
        model: { providerId: config.providerId, modelId: config.modelId },
        titleGenerationEnabled: false,
      },
    });
    if (created.error !== undefined) {
      console.log(`\n建会话失败: ${JSON.stringify(created.error).slice(0, 300)}`);
      return;
    }
    console.log(`\ncreate 原始应答: ${JSON.stringify(created).slice(0, 400)}`);
    const createResult = created.result as
      | { session?: { sessionId?: string }; sessionId?: string; id?: string }
      | undefined;
    const sessionId =
      createResult?.session?.sessionId ?? createResult?.sessionId ?? createResult?.id;
    console.log(`会话: ${sessionId ?? "(无 id)"}`);
    if (sessionId === undefined) {
      console.log("跳过：create 未返回 sessionId。");
      return;
    }

    // 必须先订阅再发送：agent 只在订阅后才把 turn 事件推给本连接
    //（不订阅时 send 会执行，但事件无从观察——第一版探针就是漏了这步）。
    await send({
      method: "session/subscribe",
      params: {
        sessionId,
        afterSeq: 0,
        includeSnapshot: false,
        deliveryKind: "desktop-continuous",
      },
    });

    const sent = await send({
      method: "session/send",
      params: {
        sessionId,
        // 字段名以 agent 的 strict schema 为准：`modelSelection`（不是 model）、
        // `content` 是**字符串**（不是 parts 数组）。写错会得到 -32602，
        // 且不会产生任何 turn 事件——容易被误读成「模型没响应」。
        modelSelection: { providerId: config.providerId, modelId: config.modelId },
        content: process.env.PROBE_PROMPT ?? "读取 README.md 并告诉我里面写了什么。",
      },
    });
    console.log(`\nsend 应答: ${JSON.stringify(sent).slice(0, 500)}`);

    // 等 turn 收敛：出现 turn 终态或超时。
    const deadline = Date.now() + 150_000;
    let idleSince = Date.now();
    let lastCount = frames.length;
    while (Date.now() < deadline) {
      await new Promise((r) => setTimeout(r, 500));
      if (frames.length !== lastCount) {
        lastCount = frames.length;
        idleSince = Date.now();
      }
      const terminal = frames.some((frame) => {
        const method = String(frame.method ?? "");
        return method.includes("turn") && method.includes("terminal");
      });
      if (terminal) break;
      if (Date.now() - idleSince > 20_000) break;
    }

    // 统计四段。
    const kinds = new Map<string, number>();
    for (const frame of frames) {
      const params = frame.params as { kind?: unknown; type?: unknown } | null | undefined;
      const kind =
        typeof params?.kind === "string"
          ? params.kind
          : typeof params?.type === "string"
            ? params.type
            : String(frame.method ?? "?");
      kinds.set(kind, (kinds.get(kind) ?? 0) + 1);
    }
    console.log("\n=== 失败详情 ===");
    // turn.failed 的 params 是唯一能解释「为什么没回复」的线索：
    // 鉴权失败、baseUrl 拼错、模型不可用都会落在这里。
    // 事件帧的 `method` 可能是 `session/event` 而失败类型在 `params.type`/`kind`，
    // 所以按「整帧 JSON 含 failed」匹配，而不是只看 method。
    for (const frame of frames) {
      const text = JSON.stringify(frame);
      if (!text.includes("failed") && !text.includes("error")) continue;
      console.log(`  ${text.slice(0, 900)}`);
    }

    console.log("\n=== 事件统计 ===");
    for (const [kind, count] of [...kinds].sort(([a], [b]) => a.localeCompare(b))) {
      console.log(`  ${kind}: ${count}`);
    }

    const has = (needle: string) => [...kinds.keys()].some((kind) => kind.includes(needle));
    console.log("\n=== 四段判定 ===");
    console.log(`  发消息受理: ${sessionId ? "是" : "否"}`);
    console.log(`  思考(reasoning): ${has("reasoning") ? "有" : "无"}`);
    console.log(`  工具调用: ${has("tool") ? "有" : "无"}`);
    console.log(`  回复文本: ${has("text") ? "有" : "无"}`);

    if (stderr.trim().length > 0) {
      console.log(`\n=== agent stderr（前 600 字）===\n${stderr.slice(0, 600)}`);
    }
  } finally {
    child.kill();
    await rm(dataRoot, { recursive: true, force: true }).catch(() => undefined);
    await rm(cwd, { recursive: true, force: true }).catch(() => undefined);
  }
}

void main().catch((error: unknown) => {
  console.error("探针失败:", error);
  process.exitCode = 1;
});
