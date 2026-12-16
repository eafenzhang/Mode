/**
 * Client 选路（remote-control-v3 §5.2）：桌面运行时是 `lan -> p2p -> relay`，
 * 浏览器运行时是 `p2p -> lan -> relay`。这里锁住桌面侧三个分支与「p2p 未首选时跳过」。
 */
import assert from "node:assert/strict";
import test from "node:test";

import { selectClientDataPlane } from "../src/app/clientDataPlane.js";
import type { ConnectAcceptedPayload } from "../src/domain/controlMessages.js";
import type { RemoteSocket } from "../src/app/controlTypes.js";
import type { P2PNegotiation } from "../src/app/p2pNegotiation.js";

function fakeSocket(): RemoteSocket {
  return {
    send: () => undefined,
    close: () => undefined,
    onMessage: () => undefined,
    onClose: () => undefined,
  };
}

function accepted(overrides: Partial<ConnectAcceptedPayload> = {}): ConnectAcceptedPayload {
  return {
    connectionId: "conn-1",
    host: {
      deviceId: "host-1",
      name: "host",
      role: "host",
      platform: "desktop",
      identityKey: "a".repeat(43),
    },
    relay: { endpoint: "/ws/v1/relay", ticket: "ticket", nodeId: "node", epoch: 1 },
    ...overrides,
  } as ConnectAcceptedPayload;
}

function fakeP2P(result: RemoteSocket | undefined): P2PNegotiation {
  return {
    negotiateAsInitiator: async () => result,
  } as unknown as P2PNegotiation;
}

test("LAN 直连可用时优先 lan，不触发 p2p 协商", async () => {
  let negotiated = false;
  const p2p = {
    negotiateAsInitiator: async () => {
      negotiated = true;
      return undefined;
    },
  } as unknown as P2PNegotiation;
  const socket = fakeSocket();
  const selection = await selectClientDataPlane({
    accepted: accepted({
      p2pPreferred: true,
      direct: { ticket: "t", addresses: ["192.168.1.2:45880"] },
    }),
    p2p,
    openDirectSocket: async () => socket,
  });
  assert.equal(selection.transport, "lan");
  assert.equal(selection.socket, socket);
  assert.equal(negotiated, false, "LAN 命中后不应再协商 p2p");
});

test("LAN 失败且 p2pPreferred 时回落 p2p", async () => {
  const socket = fakeSocket();
  const selection = await selectClientDataPlane({
    accepted: accepted({
      p2pPreferred: true,
      direct: { ticket: "t", addresses: ["192.168.1.2:45880"] },
    }),
    p2p: fakeP2P(socket),
    openDirectSocket: async () => {
      throw new Error("unreachable");
    },
  });
  assert.equal(selection.transport, "p2p");
  assert.equal(selection.socket, socket);
});

test("没有 direct 候选时直接协商 p2p", async () => {
  const socket = fakeSocket();
  const selection = await selectClientDataPlane({
    accepted: accepted({ p2pPreferred: true }),
    p2p: fakeP2P(socket),
  });
  assert.equal(selection.transport, "p2p");
});

test("对端未确认 p2pPreferred 时跳过协商，直接 relay", async () => {
  let negotiated = false;
  const p2p = {
    negotiateAsInitiator: async () => {
      negotiated = true;
      return fakeSocket();
    },
  } as unknown as P2PNegotiation;
  const selection = await selectClientDataPlane({ accepted: accepted(), p2p });
  assert.equal(selection.transport, "relay");
  assert.equal(selection.socket, undefined);
  assert.equal(negotiated, false, "对端不支持 p2p 时不得产生 8s 空等");
});

test("p2p 协商失败时回落 relay", async () => {
  const selection = await selectClientDataPlane({
    accepted: accepted({ p2pPreferred: true }),
    p2p: fakeP2P(undefined),
  });
  assert.equal(selection.transport, "relay");
  assert.equal(selection.socket, undefined);
});
