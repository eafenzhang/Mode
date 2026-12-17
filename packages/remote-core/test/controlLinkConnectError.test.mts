import assert from "node:assert/strict";
import test from "node:test";

import { generateIdentity } from "../src/adapters/identity.js";
import { ControlLink } from "../src/app/controlLink.js";
import type { RemoteSocket } from "../src/app/controlTypes.js";
import { encodeControlFrame, type ControlFrame } from "../src/domain/controlFrames.js";
import { RemoteError } from "../src/domain/errors.js";

class FakeControlSocket implements RemoteSocket {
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

test("客户端 connect() 收到链路级 error（host_offline）立刻失败并保留 retryable", async () => {
  const socket = new FakeControlSocket();
  const link = new ControlLink({
    role: "client",
    serverUrl: "http://127.0.0.1:1",
    deviceId: "client-1",
    accessToken: "token",
    identity: generateIdentity(),
    connectSocket: async () => socket,
  });
  const starting = link.start();
  await new Promise((resolve) => setImmediate(resolve));
  socket.emit("hello.ack", {
    protocol: 1,
    connectionSessionId: "session-1",
    heartbeatIntervalMs: 60_000,
    maxControlFrameBytes: 64 * 1024,
    maxRelayFrameBytes: 1024 * 1024,
    capabilities: ["transport.relay"],
  });
  await starting;

  const connecting = link.connect("host-1");
  await new Promise((resolve) => setImmediate(resolve));
  socket.emit("error", { code: "host_offline", message: "Host 不在线", retryable: false });

  const error = await connecting.then(
    () => undefined,
    (reason: unknown) => reason,
  );
  assert.ok(error instanceof RemoteError);
  assert.equal(error.code, "host_offline");
  assert.equal(error.message, "Host 不在线");
  assert.equal(error.retryable, false);
  link.close();
});
