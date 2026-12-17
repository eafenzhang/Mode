import assert from "node:assert/strict";
import test from "node:test";
import { readFile } from "node:fs/promises";
import { shouldShowTypingBubble } from "../../../packages/ui/src/v4/conversationTypingBubble";

// 需求：消息发出后、回复首字到达前，会话时间线用「正在输入」三点气泡占位，
// 回复一到就让位给正文/ChatLoading。钉住：
//   1. 判据纯函数三态（running 空窗才显示，有内容或不在跑都不显示）；
//   2. 槽位渲染接线（TurnChatLoadingSlot 按 typing 分支渲染气泡，三个调用点都传了）；
//   3. i18n 三语齐（chat.typing）；
//   4. 尺寸钉上一版小尺寸（495369e 放大到点 10px / px-4 py-3 被用户反馈过大，回退后不允许再放大）。

test("判据三态：running 且零助手内容才显示气泡", () => {
  assert.equal(shouldShowTypingBubble({ isRunning: true, assistantRowCount: 0 }), true);
  assert.equal(shouldShowTypingBubble({ isRunning: true, assistantRowCount: 3 }), false);
  assert.equal(shouldShowTypingBubble({ isRunning: false, assistantRowCount: 0 }), false);
  assert.equal(shouldShowTypingBubble({ isRunning: false, assistantRowCount: 2 }), false);
});

test("槽位接线：气泡有 testid，retry 优先、typing 次之、ChatLoading 兜底", async () => {
  const source = await readFile(
    new URL("../../../packages/ui/src/v4/ConversationTurnGroup.tsx", import.meta.url),
    "utf8",
  );
  assert.ok(
    source.includes('data-testid="conversation-typing-bubble"'),
    "气泡要挂稳定 testid 供实机断言",
  );
  assert.ok(
    source.includes('role="status"') && source.includes("chat.typing"),
    "气泡要有 role=status 与 i18n 可访问名",
  );
  const wiredCalls = source.split("typing={showTypingBubble}").length - 1;
  assert.ok(wiredCalls >= 3, `三个 TurnChatLoadingSlot 调用点都要传 typing，实际 ${wiredCalls} 处`);
  assert.ok(
    source.includes("shouldShowTypingBubble({"),
    "判据必须来自纯函数，不允许在组件里即兴判断",
  );
});

test("三点跑错位波浪动画，且功能性等待反馈不被减少动态效果关闭", async () => {
  const source = await readFile(
    new URL("../../../packages/ui/src/v4/ConversationTurnGroup.tsx", import.meta.url),
    "utf8",
  );
  assert.ok(source.includes("mode-typing-dot-wave"), "三点要接波浪动画类（放大 + 变品牌色循环）");
  assert.ok(
    /animationDelay: `\$\{index \* 220\}ms`/.test(source),
    "三点必须错峰 220ms 才能形成连续起伏",
  );
  const styles = await readFile(
    new URL("../../../packages/ui/src/styles.css", import.meta.url),
    "utf8",
  );
  assert.ok(styles.includes("@keyframes mode-typing-dot-wave"), "styles.css 要定义 keyframes");
  assert.ok(
    /\.mode-typing-dot-wave\s*\{\s*animation:\s*mode-typing-dot-wave/.test(styles),
    "三点要绑定波浪动画",
  );
  assert.ok(
    !/prefers-reduced-motion[\s\S]{0,300}\.mode-typing-dot-wave\s*\{\s*animation:\s*none/.test(
      styles,
    ),
    "功能性等待反馈不能因系统减少动态效果被关掉（否则看起来没有动画/一闪而过）",
  );
});

test("气泡尺寸钉上一版小尺寸，不允许再次放大", async () => {
  const source = await readFile(
    new URL("../../../packages/ui/src/v4/ConversationTurnGroup.tsx", import.meta.url),
    "utf8",
  );
  assert.ok(
    source.includes("gap-1.5 rounded-2xl border border-border bg-surface px-3 py-2"),
    "容器要保持上一版尺寸 gap-1.5 / px-3 py-2",
  );
  assert.ok(
    source.includes('"mode-typing-dot-wave size-1.5 rounded-full"'),
    "点要保持上一版 6px（size-1.5）",
  );
  assert.ok(!source.includes("size-2.5"), "size-2.5 是 495369e 放大的值，不允许回归");
});

test("chat.typing 双语文案齐", async () => {
  for (const [locale, expected] of [
    ["zh-CN", "正在输入"],
    ["en-US", "Typing"],
  ] as const) {
    const source = await readFile(
      new URL(`../../../packages/ui/src/i18n/locales/${locale}.ts`, import.meta.url),
      "utf8",
    );
    assert.ok(
      source.includes(`"chat.typing": "${expected}"`),
      `${locale} 缺 chat.typing 或文案不符`,
    );
  }
});
