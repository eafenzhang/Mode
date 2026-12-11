// v3 远程目标的 schema 往返：`workspacePath` / `workspaceIdentity` 必须能穿过 zod。
//
// 为什么单列这条：`V3ConnectOptions` 的 zod schema 是**白名单**（z.object 会 strip 未知键），
// 加字段时若只改 TS interface 不改 schema，运行时会被静默删掉——类型层面看不出来，
// 表现为"连接时选了工作区，恢复后却丢了"。两处 schema（`validation.ts` 的
// `remoteTargetSchema`、`validationAppSettings.ts` 的会话记录）都要覆盖。
import assert from "node:assert/strict";
import test from "node:test";

import { remoteTargetSchema } from "../src/validation.js";
import { appSettingsSchema } from "../src/validationAppSettings.js";

const V3_TARGET = {
  kind: "v3" as const,
  deviceId: "device-123",
  deviceName: "Studio Mac",
  workspacePath: "D:\\work\\demo",
  workspaceIdentity: "remote:lan:127.0.0.1:45880:/w",
};

test("remoteTargetSchema 保留 v3 的 workspacePath / workspaceIdentity", () => {
  const parsed = remoteTargetSchema.parse(V3_TARGET);
  assert.equal(parsed.kind, "v3");
  assert.equal(parsed.workspacePath, V3_TARGET.workspacePath, "workspacePath 不能被 zod strip");
  assert.equal(
    parsed.workspaceIdentity,
    V3_TARGET.workspaceIdentity,
    "workspaceIdentity 不能被 zod strip",
  );
});

test("v3 目标不带工作区时仍合法（连上后再选）", () => {
  const parsed = remoteTargetSchema.parse({ kind: "v3", deviceId: "device-123" });
  assert.equal(parsed.workspacePath, undefined);
  assert.equal(parsed.workspaceIdentity, undefined);
});

test("会话记录的 remote target 能持久化 v3 工作区字段", () => {
  // 真实结构：`lastWorkspaceSession[i]` 是 { kind: "remote", workspacePath, target }，
  // v3 目标嵌在 `target` 里（见 validationAppSettings.ts 的 remoteWorkspaceTargetSchema）。
  const settings = appSettingsSchema.parse({
    lastWorkspaceSession: [
      {
        kind: "remote",
        workspacePath: "D:\\work\\demo",
        target: {
          kind: "v3",
          deviceId: "device-123",
          deviceName: "Studio Mac",
          workspacePath: "D:\\work\\demo",
          workspaceIdentity: "remote:lan:127.0.0.1:45880:/w",
        },
        lastOpenedAt: 1,
        lastConnectionStatus: "connected",
      },
    ],
  });
  const entry = settings.lastWorkspaceSession[0];
  assert.equal(entry?.kind, "remote");
  const target = entry && "target" in entry ? entry.target : undefined;
  assert.equal(target?.kind, "v3");
  assert.equal(
    target && "workspacePath" in target ? target.workspacePath : undefined,
    "D:\\work\\demo",
    "会话记录里的 v3 target 必须保住 workspacePath，否则重启后丢工作区上下文",
  );
  assert.equal(
    target && "workspaceIdentity" in target ? target.workspaceIdentity : undefined,
    "remote:lan:127.0.0.1:45880:/w",
  );
});
