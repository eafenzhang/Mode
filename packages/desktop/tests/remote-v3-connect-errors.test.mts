/**
 * v3 Client 连接建立期错误处理（docs/specs/remote-control-v3.md）。
 *
 * 真机缺陷：Host 离线时网关会发链路级 error(host_offline)，但客户端连接一直等满
 * connectTimeout 才超时，随后无差别刷新 Client 凭据再重连一次，最终被 30s 工作区
 * 挂接超时掩盖真实错误码。断言：链路级 error 立刻失败，且确定性错误不刷新凭据、
 * 不重试建链。
 */
import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import test from "node:test";

import { encodeControlFrame, type ControlFrame, type RemoteSocket } from "@mode/remote-core";
import type { ICredentialService } from "@mode/services";

import { RemoteV3ClientRuntime } from "../src/host/remoteV3/client.js";
import {
  loadOrCreateRemoteV3ClientProfile,
  REMOTE_V3_CREDENTIAL_KEYS,
  saveRemoteV3ClientTokens,
} from "../src/host/remoteV3/identity.js";

function fakeCredentials(): ICredentialService {
  const store = new Map<string, string>();
  return {
    load: async (key: string) => store.get(key) ?? null,
    save: async (key: string, value: string) => {
      store.set(key, value);
    },
    delete: async (key: string) => {
      store.delete(key);
    },
    list: async (prefix: string) => [...store.keys()].filter((key) => key.startsWith(prefix)),
  } as unknown as ICredentialService;
}

class GatewayErrorSocket implements RemoteSocket {
  private messageHandler: ((text: string) => void) | null = null;
  private closeHandler: ((code: number, reason: string) => void) | null = null;

  constructor(private readonly onFrameSent: (type: string) => void) {}

  get bufferedAmount(): number {
    return 0;
  }

  send(text: string): void {
    const frame = JSON.parse(text) as { type: string };
    this.onFrameSent(frame.type);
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

  emit(frame: ControlFrame): void {
    this.messageHandler?.(Buffer.from(encodeControlFrame(frame)).toString("utf8"));
  }
}

function controlFrame(type: ControlFrame["type"], payload: unknown): ControlFrame {
  return { v: 1, id: `frame-${type}`, timestamp: Date.now(), type, payload } as ControlFrame;
}

test("v3 client：connect.request 收到 host_offline 立刻失败，不刷新凭据也不重试建链", async () => {
  const credentials = fakeCredentials();
  const profile = await loadOrCreateRemoteV3ClientProfile(credentials);
  await saveRemoteV3ClientTokens(credentials, {
    accessToken: "client-access-token",
    refreshToken: "client-refresh-token",
  });
  assert.ok(profile.deviceId);

  const logs: string[] = [];
  let sockets = 0;
  let fetches = 0;
  const hostDeviceId = randomUUID();
  const runtime = new RemoteV3ClientRuntime({
    credentials,
    fetchImpl: (async () => {
      fetches += 1;
      throw new Error("确定性错误不应触发凭据刷新请求");
    }) as typeof fetch,
    getServerUrl: () => "https://remote.example.test",
    getHostAccessToken: () => "host-access-token",
    refreshHostTokens: async () => ({
      accessToken: "host-access-token",
      refreshToken: "host-refresh-token",
    }),
    connectSocket: async () => {
      sockets += 1;
      const socket = new GatewayErrorSocket((type) => {
        if (type === "hello") {
          socket.emit(
            controlFrame("hello.ack", {
              protocol: 1,
              connectionSessionId: "session-1",
              heartbeatIntervalMs: 60_000,
              maxControlFrameBytes: 64 * 1024,
              maxRelayFrameBytes: 1024 * 1024,
              capabilities: ["transport.relay"],
            }),
          );
        } else if (type === "connect.request") {
          socket.emit(
            controlFrame("error", {
              code: "host_offline",
              message: "Host 不在线",
              retryable: false,
            }),
          );
        }
      });
      return socket;
    },
    log: (line) => logs.push(line),
  });

  await assert.rejects(
    runtime.request({ hostDeviceId, method: "remote.echo", params: {}, timeoutMs: 5_000 }),
    (error: unknown) => {
      assert.ok(error instanceof Error);
      assert.equal(error.message, "Host 不在线");
      assert.equal((error as { code?: string }).code, "host_offline");
      return true;
    },
  );
  assert.equal(sockets, 1, "host_offline 是非重试确定性错误，不得再发起第二次建链");
  assert.equal(fetches, 0, "host_offline 不得刷新 Client 凭据");
  assert.ok(
    logs.some(
      (line) => line.includes("remote_v3_client_error") && line.includes("message=Host 不在线"),
    ),
    "诊断日志需保留服务端 message",
  );
  runtime.dispose();
});
