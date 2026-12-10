// 宿主侧 stdio 传输的坏帧容忍（modeStdioTransport.handleStdoutFrame）。
//
// 背景：原先单帧无法解析即 fireClose(protocol_parse_error) —— 一个坏帧打死整条连接。
// 两个实际后果：① 前向兼容断裂（新版 CLI 多发字段，旧宿主断链，用户看到"连不上"）；
// ② 截断/拼错的帧（缓冲边界竞态、对端崩溃前写一半）让本可继续的会话整体报废。
// CLI 侧对等实现（mode-protocol/transport.ts）遇非法帧是回 -32600 继续处理，两侧不对称。
//
// 现在的语义：解析失败 → warn 丢弃该帧、连接保持；后续好帧照常分发。
// 订阅者（本进程逻辑）抛错仍然断链——那不是对端数据问题。
import assert from "node:assert/strict";
import { EventEmitter } from "node:events";
import { Readable } from "node:stream";
import test from "node:test";

import type { ModeProtocolMessage } from "@mode/shared";

const { ModeStdioTransport } = await import("../src/mode-agent/modeStdioTransport.js");

/** 最小可用的伪子进程：只提供 transport 构造与 send 用到的成员。 */
function createFakeChild() {
  const child = Object.assign(new EventEmitter(), {
    stdout: new Readable({ read: () => undefined }),
    stderr: new Readable({ read: () => undefined }),
    stdin: Object.assign(new EventEmitter(), {
      writable: true,
      write: (_frame: string, callback: (error?: Error | null) => void) => {
        callback(null);
        return true;
      },
    }),
    killed: false,
  });
  return child as never;
}

/**
 * 投递原始 stdout 分片。
 *
 * 直接调公开可达的 `handleStdoutData`（transport 的 data 监听就是它）而不是
 * `stdout.push(...)`：后者的事件派发是异步的，断言会跑在帧处理之前。
 * 这样仍走真实的行缓冲 + 解析路径，只是去掉 Node 流调度的不确定性。
 */
function feedStdout(transport: unknown, text: string): void {
  (transport as { handleStdoutData: (chunk: string) => void }).handleStdoutData(text);
}

function lines(...frames: string[]): string {
  return `${frames.join("\n")}\n`;
}

test("坏帧被丢弃，连接保持，后续好帧照常分发", () => {
  const child = createFakeChild();
  const transport = new ModeStdioTransport(child);
  const received: ModeProtocolMessage[] = [];
  const closes: unknown[] = [];
  transport.onMessage((message) => received.push(message));
  transport.onClose((event) => closes.push(event));

  const good = JSON.stringify({ method: "test/ping", params: {} });
  feedStdout(transport, lines(good, "{ this is not json", good));

  assert.deepEqual(closes, [], "坏帧不得关闭连接");
  assert.equal(received.length, 2, "两个合法帧都必须被分发，坏帧被静默丢弃");
  transport.dispose();
});

test("结构合法但不符合 schema 的帧同样只丢弃，不关闭连接", () => {
  const child = createFakeChild();
  const transport = new ModeStdioTransport(child);
  const received: ModeProtocolMessage[] = [];
  const closes: unknown[] = [];
  transport.onMessage((message) => received.push(message));
  transport.onClose((event) => closes.push(event));

  // 合法 JSON，但缺少协议必需字段（模拟新版对端字段改名/缺失）。
  const schemaViolation = JSON.stringify({ unexpected: true });
  const good = JSON.stringify({ method: "test/pong", params: {} });
  feedStdout(transport, lines(schemaViolation, good));

  assert.deepEqual(closes, [], "schema 不匹配的帧不得关闭连接");
  assert.equal(received.length, 1, "只有合法帧被分发");
  transport.dispose();
});

test("订阅者抛错仍然关闭连接（本进程逻辑错误不该被吞掉）", () => {
  const child = createFakeChild();
  const transport = new ModeStdioTransport(child);
  const closes: Array<{ reason?: string }> = [];
  transport.onMessage(() => {
    throw new Error("subscriber exploded");
  });
  transport.onClose((event) => closes.push(event as { reason?: string }));

  const good = JSON.stringify({ method: "test/ping", params: {} });
  feedStdout(transport, lines(good));

  assert.equal(closes.length, 1, "分发阶段抛错必须升级为关闭");
  assert.match(
    String(closes[0]?.reason ?? ""),
    /protocol_dispatch_error/u,
    "关闭原因要能区分「对端数据坏」与「本进程订阅者坏」",
  );
  transport.dispose();
});
