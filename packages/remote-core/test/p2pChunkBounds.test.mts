/**
 * P2P 数据面边界（remote-control-v3 §5.2.2）：
 * 1. 分片重组必须有界（4 MiB / 65535 片 / 并行 8 条 / 30s 淘汰），超限 fail closed；
 * 2. 缺片仍按「丢弃半条消息」处理，不关闭通道；
 * 3. 发送看门狗只在队列水位持续不降时关闭通道。
 */
import assert from "node:assert/strict";
import test from "node:test";

import {
  DEFAULT_P2P_SEND_TIMEOUT_MS,
  P2P_CHUNK_ASSEMBLY_TTL_MS,
  P2P_CHUNK_MAX_ASSEMBLIES,
  P2P_CHUNK_MAX_MESSAGE_BYTES,
  RTC_SEND_TIMEOUT_CLOSE_CODE,
  p2pChannelAsSocket,
  type P2PChannel,
} from "../src/index.js";

class FakeChannel implements P2PChannel {
  readonly sent: string[] = [];
  bufferedAmount = 0;
  closeReason: string | null = null;
  private readonly dataListeners: Array<(text: string) => void> = [];
  private readonly closeListeners: Array<(reason: string) => void> = [];

  send(text: string): void {
    this.sent.push(text);
  }

  onData(callback: (text: string) => void): void {
    this.dataListeners.push(callback);
  }

  onClose(callback: (reason: string) => void): void {
    this.closeListeners.push(callback);
  }

  close(reason = "closed"): void {
    if (this.closeReason !== null) return;
    this.closeReason = reason;
    for (const listener of this.closeListeners) listener(reason);
  }

  emit(text: string): void {
    for (const listener of this.dataListeners) listener(text);
  }
}

function chunkFrame(input: {
  key?: string;
  index: number;
  total: number;
  data?: string;
}): string {
  return JSON.stringify({
    __p2pChunk: 1,
    ...(input.key === undefined ? {} : { k: input.key }),
    i: input.index,
    n: input.total,
    d: input.data ?? "",
  });
}

test("分片消息超过 4 MiB 时拒绝发送并关闭通道", () => {
  const channel = new FakeChannel();
  const errors: string[] = [];
  const socket = p2pChannelAsSocket(channel, {
    sendTimeoutMs: 0,
    onError: (error) => errors.push(error.message),
  });
  socket.send("x".repeat(P2P_CHUNK_MAX_MESSAGE_BYTES + 1));
  assert.equal(channel.sent.length, 0, "超限消息不得写入通道");
  assert.equal(channel.closeReason !== null, true, "超限必须 fail closed");
  assert.match(errors.at(-1) ?? "", /4 MiB/u);
});

test("接收侧累计字节超过 4 MiB 时 fail closed", () => {
  const channel = new FakeChannel();
  const socket = p2pChannelAsSocket(channel, { sendTimeoutMs: 0 });
  const received: string[] = [];
  socket.onMessage((text) => received.push(text));
  // 每片 1 MiB，声明 8 片（8 MiB）：第 5 片累加后越界。
  const piece = "a".repeat(1024 * 1024);
  for (let index = 0; index < 5; index += 1) {
    channel.emit(chunkFrame({ key: "big", index, total: 8, data: piece }));
  }
  assert.deepEqual(received, []);
  assert.equal(channel.closeReason !== null, true);
});

test("分片序号越界或元数据非法时 fail closed", () => {
  const indexOutOfRange = new FakeChannel();
  const indexSocket = p2pChannelAsSocket(indexOutOfRange, { sendTimeoutMs: 0 });
  indexSocket.onMessage(() => undefined);
  indexOutOfRange.emit(chunkFrame({ key: "k", index: 5, total: 3 }));
  assert.equal(indexOutOfRange.closeReason !== null, true);

  const badMeta = new FakeChannel();
  const metaSocket = p2pChannelAsSocket(badMeta, { sendTimeoutMs: 0 });
  metaSocket.onMessage(() => undefined);
  badMeta.emit(JSON.stringify({ __p2pChunk: 1, i: "0", n: 2, d: "x" }));
  assert.equal(badMeta.closeReason !== null, true);
});

test("缺片时丢弃半条消息但不关闭通道", () => {
  const channel = new FakeChannel();
  const socket = p2pChannelAsSocket(channel, { sendTimeoutMs: 0 });
  const received: string[] = [];
  socket.onMessage((text) => received.push(text));
  channel.emit(chunkFrame({ key: "k", index: 0, total: 3, data: "a" }));
  // 跳过 index 1 直接给 2：整条丢弃。
  channel.emit(chunkFrame({ key: "k", index: 2, total: 3, data: "c" }));
  assert.deepEqual(received, []);
  assert.equal(channel.closeReason, null, "缺片属可恢复丢帧，不关闭通道");
  // 后续完整消息仍可用。
  channel.emit(chunkFrame({ key: "k2", index: 0, total: 2, data: "x" }));
  channel.emit(chunkFrame({ key: "k2", index: 1, total: 2, data: "y" }));
  assert.deepEqual(received, ["xy"]);
});

test("并行未完成的重组超过 8 条时 fail closed", () => {
  const channel = new FakeChannel();
  const socket = p2pChannelAsSocket(channel, { sendTimeoutMs: 0 });
  socket.onMessage(() => undefined);
  for (let index = 0; index < P2P_CHUNK_MAX_ASSEMBLIES; index += 1) {
    channel.emit(chunkFrame({ key: `k${index}`, index: 0, total: 2, data: "a" }));
  }
  assert.equal(channel.closeReason, null, "上限内仍然合法");
  channel.emit(chunkFrame({ key: "overflow", index: 0, total: 2, data: "a" }));
  assert.equal(channel.closeReason !== null, true);
});

test("超过 30s 未完成的重组被淘汰，不占并行额度", () => {
  const channel = new FakeChannel();
  let clock = 0;
  const socket = p2pChannelAsSocket(channel, { sendTimeoutMs: 0, now: () => clock });
  socket.onMessage(() => undefined);
  for (let index = 0; index < P2P_CHUNK_MAX_ASSEMBLIES; index += 1) {
    channel.emit(chunkFrame({ key: `k${index}`, index: 0, total: 2, data: "a" }));
  }
  clock += P2P_CHUNK_ASSEMBLY_TTL_MS + 1;
  // TTL 过期后新消息可以重新占用额度。
  channel.emit(chunkFrame({ key: "fresh", index: 0, total: 2, data: "a" }));
  assert.equal(channel.closeReason, null);
});

test("流式 key 保证并发消息的分片不串线", () => {
  const senderSide = new FakeChannel();
  const sender = p2pChannelAsSocket(senderSide, { sendTimeoutMs: 0 });
  const receiverSide = new FakeChannel();
  const receiver = p2pChannelAsSocket(receiverSide, { sendTimeoutMs: 0 });
  const received: string[] = [];
  receiver.onMessage((text) => received.push(text));

  const big = "z".repeat(200_000);
  sender.send(big);
  const frames = [...senderSide.sent];
  assert.equal(frames.length >= 3, true);
  for (const frame of frames) receiverSide.emit(frame);
  assert.deepEqual(received, [big]);
});

test("发送看门狗：水位持续不降时关闭通道", async () => {
  const channel = new FakeChannel();
  const errors: string[] = [];
  const socket = p2pChannelAsSocket(channel, {
    sendTimeoutMs: 40,
    onError: (error) => errors.push(error.message),
  });
  channel.bufferedAmount = 1024;
  socket.send("hello");
  // 水位一直不降：看门狗到点关闭。
  await new Promise((resolve) => setTimeout(resolve, 120));
  assert.equal(channel.closeReason, "p2p send stalled");
  assert.deepEqual(errors, []);
});

test("发送看门狗：水位下降后不再判定停滞", async () => {
  const channel = new FakeChannel();
  const socket = p2pChannelAsSocket(channel, { sendTimeoutMs: 60 });
  channel.bufferedAmount = 4096;
  socket.send("hello");
  // 模拟 SCTP 逐段排空：持续下降，直到清空。
  const drain = setInterval(() => {
    channel.bufferedAmount = Math.max(0, channel.bufferedAmount - 1024);
    if (channel.bufferedAmount === 0) clearInterval(drain);
  }, 10);
  await new Promise((resolve) => setTimeout(resolve, 200));
  clearInterval(drain);
  assert.equal(channel.closeReason, null, "在动的通道不能被误判");
});

test("水位为 0 时不启动看门狗", async () => {
  const channel = new FakeChannel();
  const socket = p2pChannelAsSocket(channel, { sendTimeoutMs: 20 });
  assert.equal(DEFAULT_P2P_SEND_TIMEOUT_MS, 8_000);
  socket.send("hello");
  await new Promise((resolve) => setTimeout(resolve, 60));
  assert.equal(channel.closeReason, null);
});

test("看门狗判死时上报 RTC_SEND_TIMEOUT 关闭码，而不是通用的 1000", () => {
  // 回归背景：回落 LAN/Relay 时，日志只有 `onClose(1000, "p2p send stalled")` 无法区分
  // 「对端不 ACK」（异常）与「正常关闭」；消费方也无法按码分流。
  const channel = new FakeChannel();
  channel.bufferedAmount = 2048;
  const codes: number[] = [];
  const socket = p2pChannelAsSocket(channel, { sendTimeoutMs: 40 });
  socket.onClose((code) => codes.push(code));
  socket.send("hello");
  return new Promise<void>((resolve) => {
    setTimeout(() => {
      assert.equal(channel.closeReason, "p2p send stalled");
      assert.deepEqual(codes, [RTC_SEND_TIMEOUT_CLOSE_CODE]);
      assert.notEqual(codes[0], 1000, "不得用正常关闭的码");
      resolve();
    }, 150);
  });
});

test("协议违规关闭用 1011（server error），与看门狗码区分", () => {
  const channel = new FakeChannel();
  const codes: number[] = [];
  const socket = p2pChannelAsSocket(channel, { sendTimeoutMs: 0 });
  socket.onMessage(() => undefined);
  socket.onClose((code) => codes.push(code));
  channel.emit(JSON.stringify({ __p2pChunk: 1, i: "0", n: 2, d: "x" }));
  assert.deepEqual(codes, [1011], "元数据非法属于对端协议错误");
});

test("正常关闭保持 1000", () => {
  const channel = new FakeChannel();
  const codes: number[] = [];
  const socket = p2pChannelAsSocket(channel, { sendTimeoutMs: 0 });
  socket.onClose((code) => codes.push(code));
  socket.close(1000, "bye");
  assert.deepEqual(codes, [1000]);
});
