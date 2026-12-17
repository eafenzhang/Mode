import assert from "node:assert/strict";
import test from "node:test";

import { encodeBase64Url } from "../src/domain/base64url.js";
import { encodeControlFrame, type ControlFrame } from "../src/domain/controlFrames.js";
import type { DeviceDescriptor } from "../src/domain/descriptor.js";
import { generateIdentity } from "../src/adapters/identity.js";
import { ConnectionRuntime } from "../src/app/connectionRuntime.js";
import type { RemoteSocket } from "../src/app/controlTypes.js";

class FakeRelaySocket implements RemoteSocket {
  readonly sent: string[] = [];
  private messageHandler: ((text: string) => void) | null = null;
  private closeHandler: ((code: number, reason: string) => void) | null = null;

  get bufferedAmount(): number {
    return 0;
  }

  send(text: string): void {
    this.sent.push(text);
  }

  close(code = 1000, reason = ""): void {
    this.closeHandler?.(code, reason);
  }

  onMessage(callback: (text: string) => void): void {
    this.messageHandler = callback;
  }

  onClose(callback: (code: number, reason: string) => void): void {
    this.closeHandler = callback;
  }

  emit(type: ControlFrame["type"], payload: unknown): void {
    const frame = {
      v: 1,
      id: `frame-${type}`,
      timestamp: Date.now(),
      type,
      payload,
    } as ControlFrame;
    this.messageHandler?.(Buffer.from(encodeControlFrame(frame)).toString("utf8"));
  }
}

test("attachRelay 在 relay.ready 同帧同步挂载数据面，紧邻的首条密文帧不会早于 attachData", async () => {
  const identity = generateIdentity();
  const peer: DeviceDescriptor = {
    deviceId: "host-1",
    name: "host",
    role: "host",
    platform: "desktop",
    identityKey: generateIdentity().identityKey,
  };
  const socket = new FakeRelaySocket();
  const sentOn: Array<{ type: string; payload: unknown }> = [];
  const runtime = new ConnectionRuntime({
    identity,
    deviceId: "client-1",
    serverUrl: "http://127.0.0.1:1",
    connectSocket: async () => socket,
    sendControl: () => undefined,
    sendOn: (_socket, frame) => sentOn.push(frame),
  });
  const session = runtime.create("client", peer, "conn-1");
  const active = runtime.sessions.get("conn-1");
  assert.ok(active);

  const order: string[] = [];
  const originalAttach = session.attachData.bind(session);
  (session as unknown as { attachData: (send: (bytes: Uint8Array) => void) => void }).attachData =
    (send) => {
      order.push("attach");
      originalAttach(send);
    };
  (session as unknown as { handleData: (bytes: Uint8Array) => void }).handleData = () => {
    order.push("data");
  };

  const attaching = runtime.attachRelay(
    active,
    { endpoint: "ws://127.0.0.1:2/relay", ticket: "ticket", nodeId: "n1", epoch: 1 },
    1_000,
  );
  // 让 connectSocket 与 relay.attach 发送完成，再在同一次同步调用里连发 ready + 首帧。
  await new Promise((resolve) => setImmediate(resolve));
  assert.ok(
    sentOn.some((frame) => frame.type === "relay.attach"),
    "应先发送 relay.attach",
  );

  socket.emit("relay.ready", { connectionId: "conn-1" });
  socket.emit("relay", {
    connectionId: "conn-1",
    targetDeviceId: "host-1",
    counter: 0,
    ciphertext: encodeBase64Url(new Uint8Array([1, 2, 3])),
  });
  await attaching;

  assert.deepEqual(order, ["attach", "data"]);
});
