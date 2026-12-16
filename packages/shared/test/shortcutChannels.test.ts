/**
 * 快捷键「通道」语义守卫。
 *
 * 背景（2026-12-16 实测缺陷）：`newTask` / `openWorkspace` 声明为 `channel: "menu"`，
 * 依赖宿主原生菜单承接。Electron 线有 main 进程菜单，**Tauri 线没有**——
 * 于是侧栏标注的 `Ctrl+N` 在桌面端完全不响应。
 *
 * 修法是在 `useAppKeyboard` 里给 Tauri 加 menu 通道兜底。这组断言锁住两件事：
 * 1. menu 通道的命令清单保持稳定（新增/删除会改变兜底覆盖面，需要重新确认）；
 * 2. 每个 menu 命令都有默认键位（否则兜底也无从触发）。
 */
import assert from "node:assert/strict";
import test from "node:test";

import { SHORTCUT_COMMANDS, type ShortcutCommandId } from "../src/shortcutCommands.js";

function commandsByChannel(channel: string): readonly ShortcutCommandId[] {
  return SHORTCUT_COMMANDS.filter((entry) => entry.channel === channel).map(
    (entry) => entry.id as ShortcutCommandId,
  );
}

test("menu 通道的命令清单与文档一致", () => {
  // 这六个命令由宿主菜单承接：Electron 有、Tauri 没有。改动这个集合必须同步
  // 检查 `useAppKeyboard` 的 handlesMenuChannel 兜底是否仍然覆盖。
  //
  // `zoomIn` / `zoomOut` / `resetZoom` 也在其中：Chromium 自带 Ctrl+= / Ctrl+- 缩放，
  // 菜单只是把同一动作暴露给用户；Tauri 线让浏览器默认行为生效即可，故不兜底。
  assert.deepEqual(
    [...commandsByChannel("menu")].sort(),
    ["closeActiveContext", "newTask", "openWorkspace", "resetZoom", "zoomIn", "zoomOut"],
    "menu 通道命令集合变化：请确认 Tauri 线的应用内兜底仍覆盖新增/删除的命令",
  );
});

test("每个 menu 命令都有默认键位（否则兜底无从触发）", () => {
  for (const entry of SHORTCUT_COMMANDS) {
    if (entry.channel !== "menu") continue;
    assert.ok(
      Array.isArray(entry.defaultBindings) && entry.defaultBindings.length > 0,
      `${entry.id} 没有默认键位：Tauri 线即使兜底也无键可按`,
    );
  }
});

test("newTask / openWorkspace 的默认键位是主修饰键 + N/O", () => {
  const byId = new Map(SHORTCUT_COMMANDS.map((entry) => [entry.id, entry]));
  assert.deepEqual(byId.get("newTask")?.defaultBindings, ["CmdOrCtrl+n"]);
  assert.deepEqual(byId.get("openWorkspace")?.defaultBindings, ["CmdOrCtrl+o"]);
});

test("window 通道命令不走 menu 兜底（避免重复处理）", () => {
  // `useAppKeyboard` 无条件处理 window 通道；若某个命令同时被误标为 menu，
  // Electron 线会出现「菜单一次 + 应用内一次」的双触发。
  const windowIds = commandsByChannel("window");
  const menuIds = commandsByChannel("menu");
  const overlap = windowIds.filter((id) => menuIds.includes(id));
  assert.deepEqual(overlap, [], "同一命令不能同时属于 window 与 menu 通道");
});
