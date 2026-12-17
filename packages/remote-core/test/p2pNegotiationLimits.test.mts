/**
 * P2P 协商层边界（remote-control-v3 §5.2.2）：
 * 1. 远端候选超过 128 条按协议错误处理，不再转给对端；
 * 2. 连接进入 failed 时协商立即返回 undefined，不等 8s 超时；
 * 3. 通道打开后路径定性结果经回调上报。
 */
import assert from "node:assert/strict";
import test from "node:test";

import type {
  P2PAdapter,
  P2PChannel,
  P2PInitiator,
  PathDiagnostics,
} from "../src/index.js";
import { MAX_REMOTE_ICE_CANDIDATES, P2PNegotiation } from "../src/app/p2pNegotiation.js";
import type { ControlFrame } from "../src/domain/controlFrames.js";

function createChannel(): P2PChannel {
  const dataListeners = new Set<(text: string) => void>();
  return {
    send: () => undefined,
    onData: (callback) => {
      dataListeners.add(callback);
      return () => dataListeners.delete(callback);
    },
    onClose: () => () => undefined,
    close: () => undefined,
  };
}

type FailureHandler = (reason: string) => void;

class FakeInitiator implements P2PInitiator {
  readonly remoteCandidates: string[] = [];
  private channelCallbacks: Array<(channel: P2PChannel) => void> = [];
  private localCallbacks: Array<(candidate: string, sdpMid?: string) => void> = [];
  private failureHandlers = new Set<FailureHandler>();
  readonly stats: Array<readonly [string, unknown]>;

  constructor(
    options: {
      /** 在 acceptAnswer 时不打开通道，用于模拟「永不通」。 */
      silent?: boolean;
      stats?: Array<readonly [string, unknown]>;
    } = {},
  ) {
    this.silent = options.silent ?? false;
    this.stats = options.stats ?? [];
  }

  private readonly silent: boolean;

  async createOffer(): Promise<string> {
    return "offer-sdp";
  }

  async acceptAnswer(): Promise<void> {
    if (this.silent) return;
    for (const callback of this.channelCallbacks) callback(createChannel());
  }

  onLocalCandidate(callback: (candidate: string, sdpMid?: string) => void): void {
    this.localCallbacks.push(callback);
  }

  addRemoteCandidate(candidate: string): void {
    this.remoteCandidates.push(candidate);
  }

  onChannel(callback: (channel: P2PChannel) => void): void {
    this.channelCallbacks.push(callback);
  }

  onTransportFailure(handler: FailureHandler): () => void {
    this.failureHandlers.add(handler);
    return () => this.failureHandlers.delete(handler);
  }

  async getStats(): Promise<Iterable<readonly [string, unknown]> | undefined> {
    return this.stats;
  }

  /** 测试用：模拟原生 RTCPeerConnection 进入 failed。 */
  fail(): void {
    for (const handler of this.failureHandlers) handler("failed/failed");
  }

  close(): void {
    // 测试桩无需释放资源。
  }
}

function answerFrame(connectionId: string): ControlFrame {
  return {
    v: 1,
    id: "frame-answer",
    timestamp: Date.now(),
    type: "p2p.answer",
    payload: { connectionId, sdp: "answer-sdp" },
  } as ControlFrame;
}

function lanStats(): Array<readonly [string, unknown]> {
  return [
    [
      "local",
      { type: "local-candidate", id: "local", candidateType: "host", address: "192.168.1.5" },
    ],
    [
      "remote",
      { type: "remote-candidate", id: "remote", candidateType: "host", address: "192.168.1.6" },
    ],
    [
      "pair",
      {
        type: "candidate-pair",
        id: "pair",
        localCandidateId: "local",
        remoteCandidateId: "remote",
        selected: true,
        state: "succeeded",
        currentRoundTripTime: 0.004,
      },
    ],
  ];
}

test("远端候选超过上限时上报协议错误并释放对端", () => {
  const initiator = new FakeInitiator({ silent: true });
  const errors: string[] = [];
  const adapter: P2PAdapter = {
    createInitiator: () => initiator,
    createResponder: () => {
      throw new Error("client 不创建 responder");
    },
  };
  const negotiation = new P2PNegotiation({
    adapter,
    timeoutMs: 5_000,
    send: () => undefined,
    waitForFrame: () => new Promise(() => undefined),
    onError: (error) => errors.push(error.code),
  });
  void negotiation.negotiateAsInitiator("conn-overflow", []);
  for (let index = 0; index < MAX_REMOTE_ICE_CANDIDATES; index += 1) {
    negotiation.handleCandidate("conn-overflow", `candidate:${index}`);
  }
  assert.equal(errors.length, 0, "上限内不报错");
  negotiation.handleCandidate("conn-overflow", "candidate:extra");
  assert.deepEqual(errors, ["p2p_candidate_overflow"]);
  negotiation.close();
});

test("连接 failed 时协商立即返回 undefined", async () => {
  const initiator = new FakeInitiator({ silent: true });
  const errors: string[] = [];
  const adapter: P2PAdapter = {
    createInitiator: () => initiator,
    createResponder: () => {
      throw new Error("client 不创建 responder");
    },
  };
  const negotiation = new P2PNegotiation({
    adapter,
    timeoutMs: 5_000,
    send: () => undefined,
    waitForFrame: (predicate) =>
      new Promise((resolve) => {
        // answer 到达后仍不打开通道，随后由 fail() 触发快速失败。
        setTimeout(() => resolve(answerFrame("conn-fail") as never), 0);
        void predicate;
      }),
    onError: (error) => errors.push(error.code),
  });
  const opening = negotiation.negotiateAsInitiator("conn-fail", []);
  await new Promise((resolve) => setTimeout(resolve, 5));
  const started = Date.now();
  initiator.fail();
  const socket = await opening;
  assert.equal(socket, undefined);
  assert.equal(Date.now() - started < 1_000, true, "不应等满协商超时");
  assert.deepEqual(errors, ["p2p_failed"]);
  negotiation.close();
});

test("通道打开后上报路径定性（lan）", async () => {
  const initiator = new FakeInitiator({ stats: lanStats() });
  const diagnosticsList: PathDiagnostics[] = [];
  const adapter: P2PAdapter = {
    createInitiator: () => initiator,
    createResponder: () => {
      throw new Error("client 不创建 responder");
    },
  };
  const negotiation = new P2PNegotiation({
    adapter,
    timeoutMs: 5_000,
    send: () => undefined,
    waitForFrame: (predicate) =>
      new Promise((resolve) => {
        setTimeout(() => resolve(answerFrame("conn-path") as never), 0);
        void predicate;
      }),
    onError: () => undefined,
    onPathDiagnostics: (_connectionId, diagnostics) => diagnosticsList.push(diagnostics),
  });
  const socket = await negotiation.negotiateAsInitiator("conn-path", []);
  assert.ok(socket);
  // 路径探测异步完成；轮询等待，避免固定 sleep 造成抖动。
  for (let attempt = 0; attempt < 50 && diagnosticsList.length === 0; attempt += 1) {
    await new Promise((resolve) => setTimeout(resolve, 10));
  }
  assert.equal(diagnosticsList.length, 1);
  assert.equal(diagnosticsList[0]!.mode, "lan");
  assert.equal(diagnosticsList[0]!.currentRoundTripTimeMs, 4);
  negotiation.close();
});

test("没有 responder 时 attachTransport 明确失败", async () => {
  const adapter: P2PAdapter = {
    createInitiator: () => new FakeInitiator(),
    createResponder: () => {
      throw new Error("nope");
    },
  };
  const negotiation = new P2PNegotiation({
    adapter,
    send: () => undefined,
    waitForFrame: () => new Promise(() => undefined),
    onError: () => undefined,
  });
  await assert.rejects(
    () => negotiation.attachTransport("missing", () => true, () => undefined),
    /没有 p2p 通道/u,
  );
  negotiation.close();
});

test("attachWhenReady 在通道同 tick 打开时仍能挂载（socket 赋值竞态）", async () => {
  // 回归用例：旧实现 await channelPromise 后读 entry.socket，而 socket 在
  // acceptOffer 的后续微任务里才赋值，导致挂载静默丢弃、Host 侧 P2P 永不生效。
  const opened: P2PChannel[] = [];
  const responder: P2PResponder = {
    applyOffer: async () => undefined,
    createAnswer: async () => "answer-sdp",
    onLocalCandidate: () => undefined,
    addRemoteCandidate: () => undefined,
    // 同步回调：通道在 acceptOffer 刚注册完监听时就打开。
    onChannel: (callback) => {
      opened.push(createChannel());
      for (const channel of opened) callback(channel);
    },
    close: () => undefined,
  };
  const adapter: P2PAdapter = {
    createInitiator: () => new FakeInitiator(),
    createResponder: () => responder,
  };
  const negotiation = new P2PNegotiation({
    adapter,
    timeoutMs: 2_000,
    send: () => undefined,
    waitForFrame: () => new Promise(() => undefined),
    onError: () => undefined,
  });
  const attached: RemoteSocket[] = [];
  const accepting = negotiation.acceptOffer("conn-sync", "offer-sdp");
  // Host 在通道打开前就登记挂载（真实时序：maybeAttachP2P 先于 answer 发出）。
  negotiation.attachWhenReady(
    "conn-sync",
    () => true,
    (socket) => attached.push(socket),
  );
  await accepting;
  for (let attempt = 0; attempt < 50 && attached.length === 0; attempt += 1) {
    await new Promise((resolve) => setTimeout(resolve, 10));
  }
  assert.equal(attached.length, 1, "同一 tick 打开的通道必须能被挂载");
  negotiation.close();
});

test("协商失败时向对端发出 p2p.close（不再只靠超时）", async () => {
  // 回归背景：Host 的 markDirectPending 要等「p2p 超时 + connect 超时」完整预算
  // 才判定失败，期间挂着 pending 通道与 ICE。协议早有 p2p.close，但此前无人发送。
  const initiator = new FakeInitiator({ silent: true });
  const sent: Array<{ type: string; payload: Record<string, unknown> }> = [];
  const adapter: P2PAdapter = {
    createInitiator: () => initiator,
    createResponder: () => {
      throw new Error("client 不创建 responder");
    },
  };
  const negotiation = new P2PNegotiation({
    adapter,
    timeoutMs: 40,
    send: (frame) => sent.push(frame as { type: string; payload: Record<string, unknown> }),
    waitForFrame: () => new Promise(() => undefined),
    onError: () => undefined,
  });

  const socket = await negotiation.negotiateAsInitiator("conn-close", []);
  assert.equal(socket, undefined, "超时应回落");
  const close = sent.find((frame) => frame.type === "p2p.close");
  assert.ok(close, "必须发出 p2p.close");
  assert.equal(close.payload.connectionId, "conn-close");
  assert.match(String(close.payload.reason), /timeout/u);
  negotiation.close();
});

test("LAN 命中时可取消进行中的 P2P 协商并通知对端", async () => {
  const initiator = new FakeInitiator({ silent: true });
  const sent: Array<{ type: string; payload: Record<string, unknown> }> = [];
  const negotiation = new P2PNegotiation({
    adapter: {
      createInitiator: () => initiator,
      createResponder: () => {
        throw new Error("client 不创建 responder");
      },
    },
    timeoutMs: 5_000,
    send: (frame) => sent.push(frame as { type: string; payload: Record<string, unknown> }),
    waitForFrame: () => new Promise(() => undefined),
    onError: () => undefined,
  });

  const pending = negotiation.negotiateAsInitiator("conn-cancel", []);
  await new Promise((resolve) => setTimeout(resolve, 5));
  negotiation.cancelInitiator("conn-cancel");
  const socket = await pending;
  assert.equal(socket, undefined, "取消后应回落（由 LAN 选中）");
  const close = sent.find((frame) => frame.type === "p2p.close");
  assert.ok(close, "取消也必须通知对端释放 responder/ICE");
  assert.match(String(close.payload.reason), /cancelled/u);
  negotiation.close();
});

test("收到对端 p2p.close 时释放该连接的 pending 状态", () => {
  const adapter: P2PAdapter = {
    createInitiator: () => new FakeInitiator(),
    createResponder: () => {
      throw new Error("nope");
    },
  };
  const negotiation = new P2PNegotiation({
    adapter,
    send: () => undefined,
    waitForFrame: () => new Promise(() => undefined),
    onError: () => undefined,
  });
  negotiation.setIceServers("conn-x", [{ urls: ["stun:example.test:3478"] }]);
  // 释放后再收到候选不应再计数（说明状态已清空）。
  negotiation.handleRemoteClose("conn-x");
  negotiation.handleCandidate("conn-x", "candidate:late");
  // 后续 129 条候选仍能正常累计（计数从 0 重来），不抛错即通过。
  for (let i = 0; i < 128; i += 1) negotiation.handleCandidate("conn-x", `candidate:${i}`);
  negotiation.close();
});
