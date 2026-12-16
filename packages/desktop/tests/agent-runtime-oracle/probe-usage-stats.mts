// 直接对 agent-server 发 `v4/usage/stats`，确认聚合结果。
//
// 用法：pnpm exec tsx packages/desktop/tests/agent-runtime-oracle/probe-usage-stats.mts <dataBaseDir>
//
// 为什么要单独探：UI 显示 0 有两条可能——Rust 聚合错，或请求没到 agent。
// 这个探针绕开 UI/Node 全部中间层，直接读 stdio 响应。

import { spawn } from "node:child_process";
import { existsSync } from "node:fs";
import { join } from "node:path";

const dataBaseDir = process.argv[2];
if (!dataBaseDir) {
  console.error("用法：probe-usage-stats.mts <dataBaseDir>");
  process.exit(2);
}
const binary = process.env.GLM_BINARY_PATH ?? "D:/Mode/target/debug/agent-server.exe";
if (!existsSync(binary)) {
  console.error(`找不到 agent 二进制：${binary}`);
  process.exit(2);
}

const child = spawn(binary, ["app-server", "--stdio", "--surface", "desktop"], {
  env: {
    ...process.env,
    MODE_DATA_BASE_DIR: dataBaseDir,
    MODE_BUILTIN_PROVIDER_CONFIG_FILE: join(
      "D:/Mode/apps/desktop-tauri/dist-host-sidecar/ship/config/provider",
      "mode-builtin.json",
    ),
  },
  stdio: ["pipe", "pipe", "pipe"],
});

const lines: string[] = [];
let buffer = "";
child.stdout.setEncoding("utf8");
child.stdout.on("data", (chunk: string) => {
  buffer += chunk;
  let index = buffer.indexOf("\n");
  while (index >= 0) {
    const line = buffer.slice(0, index).trim();
    buffer = buffer.slice(index + 1);
    if (line) lines.push(line);
    index = buffer.indexOf("\n");
  }
});
let stderr = "";
child.stderr.setEncoding("utf8");
child.stderr.on("data", (chunk: string) => {
  stderr += chunk;
});

const send = (message: unknown) => child.stdin.write(`${JSON.stringify(message)}\n`);
const sleep = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

// 帧格式：`{id, method, params}`，**没有** jsonrpc 字段（严格 envelope 会静默丢弃）。
send({ id: 1, method: "v4/usage/stats", params: { range: "7d" } });

await sleep(4000);
child.kill();

const response = lines
  .map((line) => {
    try {
      return JSON.parse(line) as Record<string, unknown>;
    } catch {
      return null;
    }
  })
  .find((frame) => frame && frame.id === 1);

if (!response) {
  console.error("没有收到 id=1 的响应");
  console.error("stdout:", lines.slice(0, 5));
  console.error("stderr:", stderr.slice(0, 600));
  process.exit(1);
}

const result = response.result as Record<string, unknown> | undefined;
const summary = result?.summary as Record<string, unknown> | undefined;
console.log(
  JSON.stringify(
    {
      totalTokens: summary?.totalTokens,
      inputTokens: summary?.inputTokens,
      outputTokens: summary?.outputTokens,
      reasoningTokens: summary?.reasoningTokens,
      totalSessions: summary?.totalSessions,
      totalTurns: summary?.totalTurns,
      activeDays: summary?.activeDays,
      currentStreakDays: summary?.currentStreakDays,
      longestStreakDays: summary?.longestStreakDays,
      peakDayTokens: summary?.peakDayTokens,
    },
    null,
    1,
  ),
);
