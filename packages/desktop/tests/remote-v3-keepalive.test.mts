/**
 * v3 业务连接保活（docs/specs/remote-control-v3.md §7）。
 *
 * 真机缺陷：Relay/DataChannel 空闲数分钟后被 NAT/负载均衡静默断开，客户端误以为连接
 * 可用，首条消息的 `remote.http.request` 要等满 15s 超时才重连。业务层 `ping/pong`
 * 定时保活，超时即触发 onTimeout 丢弃连接。
 */
import assert from "node:assert/strict";
import test from "node:test";

import { ConnectionKeepalive } from "../src/host/remoteV3/keepalive.js";

function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

test("ConnectionKeepalive 收到 pong 时不触发超时并持续发 ping", async () => {
  let pings = 0;
  let timeouts = 0;
  const keepalive = new ConnectionKeepalive({
    intervalMs: 20,
    timeoutMs: 30,
    sendPing: () => {
      pings += 1;
    },
    onTimeout: () => {
      timeouts += 1;
    },
  });
  keepalive.start();
  await sleep(25);
  keepalive.notifyPong();
  await sleep(25);
  keepalive.notifyPong();
  await sleep(25);
  keepalive.notifyPong();
  assert.ok(pings >= 2, `应至少发送两次 ping，实际 ${pings}`);
  assert.equal(timeouts, 0, "收到 pong 后不得判定超时");
  keepalive.stop();
});

test("ConnectionKeepalive 无 pong 时触发一次超时，停止后不再发 ping", async () => {
  let pings = 0;
  let timeouts = 0;
  const keepalive = new ConnectionKeepalive({
    intervalMs: 20,
    timeoutMs: 30,
    sendPing: () => {
      pings += 1;
    },
    onTimeout: () => {
      timeouts += 1;
    },
  });
  keepalive.start();
  await sleep(70);
  assert.ok(pings >= 1);
  assert.equal(timeouts, 1, "一次 ping 无 pong 只应触发一次超时");
  keepalive.stop();

  const pingsAtStop = pings;
  const timeoutsAtStop = timeouts;
  await sleep(60);
  assert.equal(pings, pingsAtStop, "stop 后不得继续发 ping");
  assert.equal(timeouts, timeoutsAtStop, "stop 后不得继续触发超时");
});

test("sendPing 抛错时立即走 onTimeout", () => {
  let timeouts = 0;
  const keepalive = new ConnectionKeepalive({
    intervalMs: 5,
    timeoutMs: 50,
    sendPing: () => {
      throw new Error("socket closed");
    },
    onTimeout: () => {
      timeouts += 1;
    },
  });
  keepalive.start();
  return sleep(20).then(() => {
    assert.ok(timeouts >= 1);
    keepalive.stop();
  });
});
