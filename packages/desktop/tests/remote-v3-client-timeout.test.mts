/**
 * v3 Client RPC 超时的连接缓存收口（docs/specs/remote-control-v3.md）。
 *
 * 真机缺陷：首条 `/api/server-info` 超时后，`request()` 只在缺失/p2p 时丢弃缓存连接，
 * LAN/Relay 的超时连接被留在 `connections` 里，后续重试全部复用这条死连接连续超时，
 * 只有重启应用或新建连接才恢复。断言：LAN/Relay 超时抛出后缓存连接必须被关闭并移除。
 */
import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import test from "node:test";

import type { ICredentialService } from "@mode/services";

import { RemoteV3ClientRuntime } from "../src/host/remoteV3/client.js";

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

for (const transport of ["lan", "relay"] as const) {
  test(`v3 client：${transport} RPC 超时后丢弃缓存连接，下一次重试重新建链`, async () => {
    const hostDeviceId = randomUUID();
    const logs: string[] = [];
    const runtime = new RemoteV3ClientRuntime({
      credentials: fakeCredentials(),
      getServerUrl: () => "https://remote.example.test",
      getHostAccessToken: () => "host-access-token",
      refreshHostTokens: async () => ({
        accessToken: "host-access-token",
        refreshToken: "host-refresh-token",
      }),
      connectSocket: async () => {
        throw new Error("本用例只验证缓存连接收口，不应触发真实建链");
      },
      log: (line) => logs.push(line),
    });
    let sent = 0;
    let closed = 0;
    let disposed = 0;
    let keepaliveStopped = 0;
    const fakeConnection = {
      transport,
      connection: {
        send: () => {
          sent += 1;
        },
      },
      mux: {
        dispose: () => {
          disposed += 1;
        },
      },
      keepalive: {
        stop: () => {
          keepaliveStopped += 1;
        },
      },
      link: {
        close: () => {
          closed += 1;
        },
      },
    };
    const connections = (
      runtime as unknown as { connections: Map<string, typeof fakeConnection> }
    ).connections;
    connections.set(hostDeviceId, fakeConnection);

    await assert.rejects(
      runtime.request({ hostDeviceId, method: "remote.echo", params: {}, timeoutMs: 20 }),
      /远程 RPC 超时/u,
    );

    assert.equal(sent, 1, "LAN/Relay 超时不自动重放请求（避免非幂等 RPC 重复执行）");
    assert.equal(closed, 1, "超时后必须关闭缓存连接");
    assert.equal(disposed, 1, "超时后必须释放 mux");
    assert.equal(keepaliveStopped, 1, "丢弃连接时必须停掉保活定时器");
    assert.equal(connections.has(hostDeviceId), false, "下一次重试必须重新建链而不是复用死连接");
    assert.ok(
      logs.some((line) => line.includes("remote_v3_rpc_timeout")),
      "超时诊断日志保留",
    );
    runtime.dispose();
  });
}
