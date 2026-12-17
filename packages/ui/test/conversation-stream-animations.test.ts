import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";

const readUi = (path: string) => readFile(new URL(`../src/${path}`, import.meta.url), "utf8");

test("v4 流式会话接入入场/流光动画", async () => {
  const rowView = await readUi("v4/ConversationRowView.tsx");
  assert.ok(
    /data-mode-stream-animate=\{streaming \? "true" : undefined\}/.test(rowView),
    "流式 assistant 文本行要播放入场淡入",
  );
  assert.ok(
    /streamingEntranceActive=\{\s*row\.status === "inputStreaming" \|\| row\.status === "running"\s*\}/.test(
      rowView,
    ),
    "运行中的工具行要播放入场动画",
  );
  const agentRow = await readUi("v4/ConversationAgentToolCallRow.tsx");
  assert.ok(
    /streamingEntranceActive=\{\s*item\.row\.status === "inputStreaming" \|\| item\.row\.status === "running"\s*\}/.test(
      agentRow,
    ),
    "Agent 工具行同样要接入运行态入场动画",
  );
  const turnGroup = await readUi("v4/ConversationTurnGroup.tsx");
  assert.ok(
    /segment\.workStatus\?\.state === "running" &&\s*"animated-gradient-text animated-gradient-text-subtle font-medium"/.test(
      turnGroup,
    ),
    "运行态’工作中 N 秒‘要有流光动画",
  );
});

test("会话功能性动画不被 prefers-reduced-motion 关闭", async () => {
  const styles = await readUi("styles.css");
  assert.ok(
    !/\[data-mode-stream-animate="true"\][\s\S]{0,800}?animation:\s*none/.test(styles),
    "流式文本/工具/加载入口动画不能被 reduced-motion 关掉",
  );
  assert.ok(
    /\[data-mode-stream-animate="true"\]\s*\{\s*animation:\s*mode-stream-text-in/.test(styles),
    "流式文本入场动画规则要存在",
  );
});
