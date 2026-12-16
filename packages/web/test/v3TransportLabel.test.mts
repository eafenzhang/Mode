/**
 * `/v3` 传输展示（remote-control-v3 §5.2.1）：`turn` 是 p2p 档位的子形态，
 * 只能由路径定得出；并且不能把上一次连接的定性结果串到新连接上。
 */
import assert from "node:assert/strict";
import test from "node:test";

import type { PathDiagnostics } from "@mode/remote-core/web";

import { createV3TransportLabel } from "../src/v3/v3TransportLabel.js";

function diagnostics(mode: PathDiagnostics["mode"]): PathDiagnostics {
  return {
    mode,
    localCandidateType: mode === "turn" ? "relay" : "host",
    remoteCandidateType: "srflx",
    localAddressScope: "private",
    remoteAddressScope: "public",
  };
}

test("未选路时展示「未知」", () => {
  const label = createV3TransportLabel();
  assert.equal(label.label(), "未知");
  assert.equal(label.transport(), null);
  assert.equal(label.pathMode(), undefined);
});

test("p2p 档位经定性为 turn 后展示 turn", () => {
  const label = createV3TransportLabel();
  label.onTransport("p2p");
  assert.equal(label.label(), "p2p", "定性到达前按协议档位展示");
  label.onPathDiagnostics(diagnostics("turn"));
  assert.equal(label.label(), "turn");
});

test("p2p 定性为 lan 时不冒称 turn", () => {
  const label = createV3TransportLabel();
  label.onTransport("p2p");
  label.onPathDiagnostics(diagnostics("lan"));
  assert.equal(label.label(), "p2p", "档位仍是 p2p，turn 只在 turn 定性时出现");
  assert.equal(label.pathMode(), "lan");
});

test("非 p2p 档位忽略 turn 定性（避免旧状态串味）", () => {
  const label = createV3TransportLabel();
  label.onTransport("p2p");
  label.onPathDiagnostics(diagnostics("turn"));
  assert.equal(label.label(), "turn");

  // 重连后选路变成 relay：上一次的 turn 定性必须失效。
  label.onTransport("relay");
  assert.equal(label.label(), "relay");
  assert.equal(label.pathMode(), undefined);
});

test("lan/relay 档位直接展示自身", () => {
  for (const transport of ["lan", "relay"] as const) {
    const label = createV3TransportLabel();
    label.onTransport(transport);
    assert.equal(label.label(), transport);
  }
});
