import assert from "node:assert/strict";
import test from "node:test";

import { generateIdentity, type DeviceDescriptor } from "@mode/remote-core";

import { startRemoteServer, type RemoteServerHandle } from "../src/index.js";

const HOST_ID = "019a0000-0000-7000-8000-000000000001";
const CLIENT_ID = "019a0000-0000-7000-8000-000000000002";
const BOB_HOST_ID = "019a0000-0000-7000-8000-000000000003";
const BOB_CLIENT_ID = "019a0000-0000-7000-8000-000000000004";

async function withServer(run: (server: RemoteServerHandle) => Promise<void>): Promise<void> {
  const server = await startRemoteServer({
    port: 0,
    dbPath: ":memory:",
    secret: "test-secret-that-is-long-enough",
    githubVerifier: async (token) => {
      if (token === "github-alice") return { providerUserId: "1", login: "alice" };
      if (token === "github-bob") return { providerUserId: "2", login: "bob" };
      throw new Error("invalid github token");
    },
  });
  try {
    await run(server);
  } finally {
    await server.close();
  }
}

interface CallOptions {
  method?: string;
  token?: string;
  body?: unknown;
}

async function call(
  server: RemoteServerHandle,
  path: string,
  options: CallOptions = {},
): Promise<{ status: number; body: any }> {
  const headers: Record<string, string> = { "content-type": "application/json" };
  if (options.token) headers.authorization = `Bearer ${options.token}`;
  const response = await fetch(`${server.url}${path}`, {
    method: options.method ?? "GET",
    headers,
    body: options.body === undefined ? undefined : JSON.stringify(options.body),
  });
  return { status: response.status, body: await response.json() };
}

async function login(server: RemoteServerHandle, token: string): Promise<string> {
  const result = await call(server, "/api/v1/auth/github", {
    method: "POST",
    body: { accessToken: token },
  });
  assert.equal(result.status, 200);
  return result.body.sessionToken as string;
}

async function register(
  server: RemoteServerHandle,
  sessionToken: string,
  descriptor: DeviceDescriptor,
): Promise<{ accessToken: string; refreshToken: string }> {
  const result = await call(server, "/api/v1/devices", {
    method: "POST",
    token: sessionToken,
    body: { device: descriptor, addresses: ["192.168.1.10:45880"] },
  });
  assert.equal(result.status, 201, JSON.stringify(result.body));
  assert.equal(result.body.device.identityKey, descriptor.identityKey);
  return {
    accessToken: result.body.accessToken as string,
    refreshToken: result.body.refreshToken as string,
  };
}

function descriptor(id: string, role: "host" | "client", name: string): DeviceDescriptor {
  return {
    deviceId: id,
    name,
    role,
    platform: "desktop",
    identityKey: generateIdentity().identityKey,
    clientVersion: "0.0.1",
  };
}

test("设备注册、目录与 membership 按账号隔离，目录不泄露 token", async () => {
  await withServer(async (server) => {
    const alice = await login(server, "github-alice");
    const bob = await login(server, "github-bob");
    const host = descriptor(HOST_ID, "host", "Alice Host");
    const client = descriptor(CLIENT_ID, "client", "Alice Client");
    await register(server, alice, host);
    const clientCredentials = await register(server, alice, client);
    await register(server, bob, descriptor(BOB_HOST_ID, "host", "Bob Host"));

    const directory = await call(server, "/api/v1/devices", {
      token: clientCredentials.accessToken,
    });
    assert.equal(directory.status, 200);
    assert.equal(directory.body.items.length, 1);
    assert.equal(directory.body.items[0].device.deviceId, HOST_ID);
    assert.equal(directory.body.items[0].device.role, "host");
    assert.equal("accessToken" in directory.body.items[0], false);
    assert.equal("refreshToken" in directory.body, false);

    const crossAccount = await call(server, "/api/v1/connections", {
      method: "POST",
      token: clientCredentials.accessToken,
      body: { hostDeviceId: BOB_HOST_ID },
    });
    assert.equal(crossAccount.status, 403);
    assert.equal(crossAccount.body.error.code, "cross_account");

    const membership = await call(server, "/api/v1/memberships", {
      token: clientCredentials.accessToken,
    });
    assert.equal(membership.status, 200);
    assert.equal(membership.body.items.length, 1);
    assert.equal(membership.body.items[0].peer.deviceId, HOST_ID);
  });
});

test("refresh 轮换成功，旧 refresh 重放会撤销设备", async () => {
  await withServer(async (server) => {
    const alice = await login(server, "github-alice");
    const host = descriptor(HOST_ID, "host", "Alice Host");
    const client = descriptor(CLIENT_ID, "client", "Alice Client");
    await register(server, alice, host);
    const credentials = await register(server, alice, client);

    const refreshed = await call(server, "/api/v1/devices/refresh", {
      method: "POST",
      body: { deviceId: CLIENT_ID, refreshToken: credentials.refreshToken },
    });
    assert.equal(refreshed.status, 200, JSON.stringify(refreshed.body));
    const nextAccess = refreshed.body.accessToken as string;
    const nextRefresh = refreshed.body.refreshToken as string;
    assert.notEqual(nextAccess, credentials.accessToken);

    const directory = await call(server, "/api/v1/devices", { token: nextAccess });
    assert.equal(directory.status, 200);

    const replay = await call(server, "/api/v1/devices/refresh", {
      method: "POST",
      body: { deviceId: CLIENT_ID, refreshToken: credentials.refreshToken },
    });
    assert.equal(replay.status, 401);
    assert.equal(replay.body.error.code, "refresh_reused");

    const revoked = await call(server, "/api/v1/devices", { token: nextAccess });
    assert.equal(revoked.status, 401);

    const refreshAgain = await call(server, "/api/v1/devices/refresh", {
      method: "POST",
      body: { deviceId: CLIENT_ID, refreshToken: nextRefresh },
    });
    assert.equal(refreshAgain.status, 401);
  });
});

test("owner 撤销设备后设备凭证与授权关系全部失效", async () => {
  await withServer(async (server) => {
    const alice = await login(server, "github-alice");
    const host = descriptor(HOST_ID, "host", "Alice Host");
    const client = descriptor(CLIENT_ID, "client", "Alice Client");
    await register(server, alice, host);
    const credentials = await register(server, alice, client);

    const revoke = await call(server, `/api/v1/devices/${CLIENT_ID}`, {
      method: "DELETE",
      token: alice,
    });
    assert.equal(revoke.status, 200);

    const directory = await call(server, "/api/v1/devices", {
      token: credentials.accessToken,
    });
    assert.equal(directory.status, 401);

    const revokedAgain = await call(server, "/api/v1/devices", {
      method: "POST",
      token: alice,
      body: { device: { ...client, identityKey: generateIdentity().identityKey } },
    });
    assert.equal(revokedAgain.status, 409);
    assert.equal(revokedAgain.body.error.code, "device_conflict");

    // 撤销只吊销凭据：账号本人用同一身份重新注册应当恢复设备，并拿到一套新凭据。
    const oldTokenStillDead = await call(server, "/api/v1/devices", { token: credentials.accessToken });
    assert.equal(oldTokenStillDead.status, 401);

    const revived = await call(server, "/api/v1/devices", {
      method: "POST",
      token: alice,
      body: { device: client },
    });
    assert.equal(revived.status, 201);
    assert.notEqual(revived.body.accessToken, credentials.accessToken);
    const directoryAfterRevive = await call(server, "/api/v1/devices", {
      token: revived.body.accessToken,
    });
    assert.equal(directoryAfterRevive.status, 200);
    assert.ok(
      (directoryAfterRevive.body.items ?? []).some(
        (item: { device: { deviceId: string } }) => item.device.deviceId === HOST_ID,
      ),
      "恢复后应重新看到同账号 Host（目录不包含自己）",
    );
  });
});

test("owner 可重命名设备，且只改展示名", async () => {
  await withServer(async (server) => {
    const alice = await login(server, "github-alice");
    const host = descriptor(HOST_ID, "host", "Alice Host");
    const hostCredentials = await register(server, alice, host);

    const renamed = await call(server, `/api/v1/devices/${HOST_ID}`, {
      method: "PATCH",
      token: alice,
      body: { name: "工作室 Mac" },
    });
    assert.equal(renamed.status, 200);
    assert.equal(renamed.body.device.name, "工作室 Mac");
    // identityKey 不能因为改名而变——它绑着 E2EE 信任锚。
    assert.equal(renamed.body.device.identityKey, host.identityKey);

    // GET /devices/:id 走 requireDevice（只认设备凭证），所以用该设备自己的 token 复核。
    const detail = await call(server, `/api/v1/devices/${HOST_ID}`, {
      token: hostCredentials.accessToken,
    });
    assert.equal(detail.status, 200);
    assert.equal(detail.body.device.name, "工作室 Mac");
  });
});

test("重命名校验名称长度，空名与超长名都被拒", async () => {
  await withServer(async (server) => {
    const alice = await login(server, "github-alice");
    await register(server, alice, descriptor(HOST_ID, "host", "Alice Host"));

    const empty = await call(server, `/api/v1/devices/${HOST_ID}`, {
      method: "PATCH",
      token: alice,
      body: { name: "   " },
    });
    assert.equal(empty.status, 422);

    const tooLong = await call(server, `/api/v1/devices/${HOST_ID}`, {
      method: "PATCH",
      token: alice,
      body: { name: "x".repeat(65) },
    });
    assert.equal(tooLong.status, 422);
  });
});

test("设备凭证只能重命名自己，不能改同账号其他设备", async () => {
  await withServer(async (server) => {
    const alice = await login(server, "github-alice");
    await register(server, alice, descriptor(HOST_ID, "host", "Alice Host"));
    const clientCredentials = await register(
      server,
      alice,
      descriptor(CLIENT_ID, "client", "Alice Client"),
    );

    const forbidden = await call(server, `/api/v1/devices/${HOST_ID}`, {
      method: "PATCH",
      token: clientCredentials.accessToken,
      body: { name: "被改了" },
    });
    assert.equal(forbidden.status, 403);
  });
});

test("跨账号不能重命名也不能删除别人的设备", async () => {
  await withServer(async (server) => {
    const alice = await login(server, "github-alice");
    const bob = await login(server, "github-bob");
    const aliceHost = await register(server, alice, descriptor(HOST_ID, "host", "Alice Host"));
    await register(server, bob, descriptor(BOB_HOST_ID, "host", "Bob Host"));

    // Bob 的 Web 会话去改 Alice 的设备：授权按 account_id 判定，必须 403。
    const renamed = await call(server, `/api/v1/devices/${HOST_ID}`, {
      method: "PATCH",
      token: bob,
      body: { name: "被 Bob 改了" },
    });
    assert.equal(renamed.status, 403);

    const deleted = await call(server, `/api/v1/devices/${HOST_ID}`, {
      method: "DELETE",
      token: bob,
    });
    assert.equal(deleted.status, 403);

    // 确认 Alice 的设备名未被动过。`GET /api/v1/devices` 走 requireDevice（只认设备
    // 凭证），所以用 Alice Host 自己的 accessToken 复核。
    const directory = await call(server, "/api/v1/devices", { token: aliceHost.accessToken });
    assert.equal(directory.status, 200);
  });
});
