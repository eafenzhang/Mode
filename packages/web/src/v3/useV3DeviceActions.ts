// 设备目录的维护动作（重命名 / 删除）。
//
// 抽成独立 hook 而不是内联在 `WebV3Page` 里：那个文件已经接近 `max-lines` 上限，
// 而这两个动作各带「确认 → 调用 → 就地合并」三步，内联会把页面组件继续撑大。
//
// 为什么是就地合并而不是重拉整份目录：
// - 改名只影响 `name`，服务端只回 `{deviceId, name}`；重拉会让列表闪一次，
//   而在线状态/地址/identityKey 都还在本地，直接 merge 更稳。
// - 删除是软删除，移出本地列表即可；再刷新也不会回来。
import { useCallback, useState } from "react";
import type { WebAccountClient, WebDeviceSummary } from "@mode/remote-core/web";

export interface UseV3DeviceActionsResult {
  busy: boolean;
  error: string;
  clearError(): void;
  renameHost(host: WebDeviceSummary): Promise<void>;
  deleteHost(host: WebDeviceSummary): Promise<void>;
}

export function useV3DeviceActions(input: {
  client: WebAccountClient | null;
  onHostsChange: (update: (prev: WebDeviceSummary[]) => WebDeviceSummary[]) => void;
}): UseV3DeviceActionsResult {
  const { client, onHostsChange } = input;
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");

  /**
   * 改名：先让用户输入新名字；取消（null）即不做任何事。
   *
   * 用 `window.prompt` 而不是自建弹窗：`/v3` 是独立轻量入口（只装远程控制所需模块），
   * 为一个改名引入模态组件会把主应用 shell 的依赖拖进产物。长度约束在这里先挡一次，
   * 服务端同样会校验（1-64 字符）。
   */
  const renameHost = useCallback(
    async (host: WebDeviceSummary): Promise<void> => {
      if (!client) return;
      const input = window.prompt(`重命名设备「${host.name}」`, host.name);
      if (input === null) return;
      const name = input.trim();
      if (name === host.name) return;
      if (name.length === 0 || name.length > 64) {
        setError("名称必须是 1-64 个字符");
        return;
      }
      setBusy(true);
      setError("");
      try {
        const renamed = await client.renameDevice(host.deviceId, name);
        onHostsChange((prev) =>
          prev.map((item) =>
            item.deviceId === renamed.deviceId ? { ...item, name: renamed.name } : item,
          ),
        );
      } catch (caught) {
        setError(caught instanceof Error ? caught.message : String(caught));
      } finally {
        setBusy(false);
      }
    },
    [client, onHostsChange],
  );

  /**
   * 撤销设备：服务端软删除并断开该设备在线连接，被撤销设备的凭据立即失效
   * （需要重新登录才能再注册）。破坏性操作，必须显式确认。
   */
  const deleteHost = useCallback(
    async (host: WebDeviceSummary): Promise<void> => {
      if (!client) return;
      const label = `${host.name}（${host.deviceId.slice(0, 8)}）`;
      const confirmed = window.confirm(
        `确定删除设备 ${label}？\n\n该设备将立即断开连接，且需要重新登录才能再次注册。`,
      );
      if (!confirmed) return;
      setBusy(true);
      setError("");
      try {
        await client.deleteDevice(host.deviceId);
        onHostsChange((prev) => prev.filter((item) => item.deviceId !== host.deviceId));
      } catch (caught) {
        setError(caught instanceof Error ? caught.message : String(caught));
      } finally {
        setBusy(false);
      }
    },
    [client, onHostsChange],
  );

  const clearError = useCallback(() => setError(""), []);

  return { busy, error, clearError, renameHost, deleteHost };
}
