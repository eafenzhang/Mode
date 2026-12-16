// 端到端验收：发消息 → 思考(reasoning) → 工具调用 → 回复，四段是否都真实出现在事件流里。
//
// 用法：pnpm exec tsx packages/desktop/tests/agent-runtime-oracle/probe-full-turn.mts
//
// 为什么单独写一个：现有 probe-* 各自只覆盖一段（probe-write 看工具、probe-reasoning 类
// 用例看 thinking）。用户问的是「整个链路通不通」，那需要一次 turn 里同时出现四种事件，
// 且顺序正确——分开的探针都给不出这个答案。
//
// 纪律：mock provider 是纯函数剧本（同输入同输出），因此本探针可重复执行。
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { seedWorkspace, startOracleRuntime, type OracleEvent } from "./driver.mjs";

type KindCount = Record<string, number>;

function summarize(events: readonly OracleEvent[]): KindCount {
  const counts: KindCount = {};
  for (const event of events) {
    // 运行时事件形状：`{type, payload}`；部分 delta 在 payload.kind 里。
    const payload = event.payload as { kind?: unknown } | null;
    const key =
      typeof payload?.kind === "string" ? `${event.type}:${payload.kind}` : String(event.type);
    counts[key] = (counts[key] ?? 0) + 1;
  }
  return counts;
}

async function main(): Promise<void> {
  const dataRoot = await mkdtemp(join(tmpdir(), "mode-full-turn-"));
  const cwd = await mkdtemp(join(tmpdir(), "mode-full-turn-ws-"));
  await seedWorkspace(cwd, { "README.md": "# demo\n" });

  // 三步剧本：先思考+调用工具 → 工具结果回来后再思考+给最终回复。
  // 第一步带 thinking，验证 reasoning 与 tool_use 共存时的块索引与顺序。
  const session = await startOracleRuntime({
    dataRoot,
    cwd,
    script: [
      {
        thinking: "先看看工作区里有什么文件。",
        toolCalls: [{ name: "Read", input: { file_path: join(cwd, "README.md") } }],
      },
      {
        thinking: "读到内容了，可以回答。",
        text: "工作区里有一个 README.md，内容是 # demo。",
      },
    ],
  });

  try {
    await session.send("看看这个工作区里有什么");

    const events: OracleEvent[] = [];
    // turn 结束的判据：出现 turn 终态事件或超时。这里用「收到含最终文本的
    // assistant 事件 + 一段时间无新事件」组合，避免依赖单个事件名。
    const deadline = Date.now() + 60_000;
    let lastEventAt = Date.now();
    for await (const event of session.events) {
      events.push(event);
      lastEventAt = Date.now();
      if (Date.now() > deadline) break;
      // 已收到 3 秒内无新事件 → 认为 turn 收敛。
      if (events.length > 0 && Date.now() - lastEventAt > 3_000) break;
    }

    const counts = summarize(events);
    console.log("=== 事件统计 ===");
    for (const [key, count] of Object.entries(counts).sort(([a], [b]) => a.localeCompare(b))) {
      console.log(`  ${key}: ${count}`);
    }

    const hasReasoning = Object.keys(counts).some((key) => key.includes("reasoning"));
    const hasToolCall = Object.keys(counts).some(
      (key) => key.includes("tool") || key.includes("Tool"),
    );
    const hasText = Object.keys(counts).some(
      (key) => key.includes("text") || key.includes("message"),
    );

    console.log("\n=== 四段判定 ===");
    console.log(`  发消息受理: ${session.sessionId ? "是" : "否"}`);
    console.log(`  思考(reasoning)事件: ${hasReasoning ? "有" : "无"}`);
    console.log(`  工具调用事件: ${hasToolCall ? "有" : "无"}`);
    console.log(`  回复文本事件: ${hasText ? "有" : "无"}`);
    console.log(`  mock provider 请求路径数: ${session.mockRequestPaths.length}`);
    if (session.invalidLines.length > 0) {
      console.log(`  ⚠ 无法解析的 stdout 行: ${session.invalidLines.length}`);
    }
    if (session.stderr.trim().length > 0) {
      console.log(`  ⚠ stderr 非空（前 300 字）: ${session.stderr.slice(0, 300)}`);
    }

    // 事件时序：reasoning 必须先于该轮的最终文本。
    const firstReasoning = events.findIndex((event) => {
      const payload = event.payload as { kind?: unknown } | null;
      return typeof payload?.kind === "string" && payload.kind.includes("reasoning");
    });
    const lastText = events.findLastIndex((event) => {
      const payload = event.payload as { kind?: unknown } | null;
      return typeof payload?.kind === "string" && payload.kind.includes("text");
    });
    console.log(
      `  时序（首个 reasoning 早于末个 text）: ${
        firstReasoning >= 0 && firstReasoning < lastText ? "是" : "否/无法判定"
      }`,
    );
  } finally {
    await session.stop();
    await rm(dataRoot, { recursive: true, force: true }).catch(() => undefined);
    await rm(cwd, { recursive: true, force: true }).catch(() => undefined);
  }
}

void main().catch((error: unknown) => {
  console.error("探针失败:", error);
  process.exitCode = 1;
});
