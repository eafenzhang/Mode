import assert from "node:assert/strict";
import { join } from "node:path";
import { test } from "node:test";

import {
  BUNDLED_AGENT_ENTRY_RELATIVE,
  BUNDLED_AGENT_NATIVE_WINDOWS_RELATIVE,
  applyBundledAgentRuntime,
  resolveBundledAgentRuntime,
} from "../src/host-standalone/bundledAgentRuntime.js";

/**
 * 路径字面量必须用 `String.raw`：普通字符串里的 `\P` / `\M` 不是合法转义，JS 会**丢弃反斜杠**，
 * 于是 `"C:\Program Files\Mode"` 实际是 `"C:Program FilesMode"`——测试看着在覆盖 Windows 路径，
 * 实际测的是没有分隔符的假路径，相关断言退化成同义反复。
 */
const RESOURCES = String.raw`C:\Program Files\Mode`;
const ENTRY = join(RESOURCES, BUNDLED_AGENT_ENTRY_RELATIVE);
const PROVIDER = join(RESOURCES, "config", "provider", "mode-builtin.json");
const NODE_EXE = String.raw`C:\Program Files\Mode\node\node.exe`;
const CUSTOM_PROVIDER = String.raw`D:\custom\provider.json`;

test("随包 agent：显式 MODE_AGENT_SERVER_COMMAND 优先，不覆盖", () => {
  const env = { MODE_AGENT_SERVER_COMMAND: "custom-node", MODE_HOST_RESOURCES_DIR: RESOURCES };
  assert.equal(resolveBundledAgentRuntime({ env, execPath: "node.exe", exists: () => true }), null);
});

test("随包 agent：无资源目录或入口文件不存在时不注入", () => {
  assert.equal(
    resolveBundledAgentRuntime({ env: {}, execPath: "node.exe", exists: () => true }),
    null,
  );
  assert.equal(
    resolveBundledAgentRuntime({
      env: { MODE_HOST_RESOURCES_DIR: RESOURCES },
      execPath: "node.exe",
      exists: () => false,
    }),
    null,
  );
});

test("随包 agent：命中时用当前 Node 执行 agent/glm/mode.cjs app-server", () => {
  const runtime = resolveBundledAgentRuntime({
    env: { MODE_HOST_RESOURCES_DIR: RESOURCES },
    execPath: NODE_EXE,
    exists: (path) => path === ENTRY,
  });
  assert.ok(runtime);
  assert.equal(runtime.command, NODE_EXE);
  assert.equal(runtime.runtime, "node");
  assert.deepEqual(JSON.parse(runtime.argsJson), [ENTRY, "app-server", "--stdio"]);
});

test("随包 agent：apply 写回两条环境变量；未命中时不改环境", () => {
  const env: NodeJS.ProcessEnv = { MODE_HOST_RESOURCES_DIR: RESOURCES };
  assert.equal(
    applyBundledAgentRuntime(env, "node.exe", (path) => path === ENTRY),
    true,
  );
  assert.equal(env.MODE_AGENT_SERVER_COMMAND, "node.exe");
  assert.equal(env.MODE_AGENT_RUNTIME, "node");
  assert.deepEqual(JSON.parse(env.MODE_AGENT_SERVER_ARGS_JSON ?? "[]"), [
    ENTRY,
    "app-server",
    "--stdio",
  ]);
  assert.equal(env.MODE_BUILTIN_PROVIDER_CONFIG_FILE, undefined);

  const untouched: NodeJS.ProcessEnv = { MODE_HOST_RESOURCES_DIR: RESOURCES };
  assert.equal(
    applyBundledAgentRuntime(untouched, "node.exe", () => false),
    false,
  );
  assert.equal(untouched.MODE_AGENT_SERVER_COMMAND, undefined);
});

test("随包 agent：存在随包 provider config 且未显式设置时一并注入", () => {
  const env: NodeJS.ProcessEnv = { MODE_HOST_RESOURCES_DIR: RESOURCES };
  assert.equal(
    applyBundledAgentRuntime(env, "node.exe", (path) => path === ENTRY || path === PROVIDER),
    true,
  );
  assert.equal(env.MODE_BUILTIN_PROVIDER_CONFIG_FILE, PROVIDER);

  const explicit: NodeJS.ProcessEnv = {
    MODE_HOST_RESOURCES_DIR: RESOURCES,
    MODE_BUILTIN_PROVIDER_CONFIG_FILE: CUSTOM_PROVIDER,
  };
  applyBundledAgentRuntime(explicit, "node.exe", (path) => path === ENTRY || path === PROVIDER);
  assert.equal(explicit.MODE_BUILTIN_PROVIDER_CONFIG_FILE, CUSTOM_PROVIDER);
});


test("随包 agent：Rust 二进制存在时优先于 mode.cjs（C4 默认翻转）", () => {
  const native = join(RESOURCES, BUNDLED_AGENT_NATIVE_WINDOWS_RELATIVE);
  const runtime = resolveBundledAgentRuntime({
    env: { MODE_HOST_RESOURCES_DIR: RESOURCES },
    execPath: NODE_EXE,
    exists: (path) => path === native || path === ENTRY,
  });
  assert.ok(runtime);
  assert.equal(runtime.command, native);
  assert.equal(runtime.runtime, "rust");
  assert.deepEqual(JSON.parse(runtime.argsJson), ["app-server", "--stdio"]);
});
