// 设备目录区块（列表 + 行内动作）。
//
// 抽成组件而不是留在 `WebV3Page` 里：页面已到 `max-lines` 上限，而这块是纯展示 +
// 回调转发，抽出来不改变任何状态所有权（hosts/busy 仍由页面持有）。
import type { WebDeviceSummary } from "@mode/remote-core/web";

export interface V3DeviceListSectionProps {
  /** 本机 Web 设备的 id（区块标题下的副标题）。 */
  selfDeviceId: string;
  hosts: WebDeviceSummary[];
  busy: boolean;
  testResult: string;
  onRefresh(): void;
  onEnterDesktop(host: WebDeviceSummary): void;
  onTestConnection(host: WebDeviceSummary): void;
  onTestWorkspace(host: WebDeviceSummary): void;
  onRename(host: WebDeviceSummary): void;
  onDelete(host: WebDeviceSummary): void;
}

export function V3DeviceListSection(props: V3DeviceListSectionProps) {
  const {
    selfDeviceId,
    hosts,
    busy,
    testResult,
    onRefresh,
    onEnterDesktop,
    onTestConnection,
    onTestWorkspace,
    onRename,
    onDelete,
  } = props;

  const secondaryButton =
    "rounded-lg border border-border px-3 py-1.5 text-ui-sm hover:bg-surface-hover disabled:opacity-50";

  return (
    <section className="space-y-3 rounded-xl border border-border bg-card p-4">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div>
          <p className="text-ui-base text-foreground">本机 Web 设备</p>
          <p className="text-ui-xs text-foreground-subtle">{selfDeviceId}</p>
        </div>
        <button type="button" className={secondaryButton} onClick={onRefresh}>
          刷新设备
        </button>
      </div>
      {hosts.length === 0 ? (
        <p className="text-ui-base text-foreground-subtle">同账号下没有其他在线 Host。</p>
      ) : (
        <ul className="space-y-2">
          {hosts.map((host) => (
            <li
              key={host.deviceId}
              className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-border px-3 py-2"
            >
              <div className="min-w-0">
                <p className="truncate text-ui-base text-foreground">{host.name}</p>
                <p className="text-ui-xs text-foreground-subtle">
                  {host.online ? "在线" : "离线"} · {host.role} · {host.platform}
                  {/* 同名设备（重装/重登会产生新 deviceId，但名字都取自主机名）靠这段
                      短 id 区分；此前行内只有名字与平台，两台 `Mode Host <主机名>`
                      在列表里完全一样，看起来就像重复了一行。 */}
                  {" · "}
                  <span className="font-mono">{host.deviceId.slice(0, 8)}</span>
                  {host.addresses[0] ? ` · ${host.addresses[0]}` : ""}
                </p>
              </div>
              <div className="flex flex-wrap gap-1.5">
                <button
                  type="button"
                  className="rounded-lg bg-primary px-3 py-1.5 text-ui-sm text-primary-foreground hover:opacity-90 disabled:opacity-50"
                  disabled={busy || !host.online}
                  onClick={() => onEnterDesktop(host)}
                >
                  进入桌面
                </button>
                <button
                  type="button"
                  className={secondaryButton}
                  disabled={busy || !host.online}
                  onClick={() => onTestConnection(host)}
                >
                  加密 RPC
                </button>
                <button
                  type="button"
                  className={secondaryButton}
                  disabled={busy || !host.online}
                  onClick={() => onTestWorkspace(host)}
                >
                  工作区隧道
                </button>
                {/* 改名与删除不要求设备在线：离线设备同样需要整理（改名/清理旧记录）。 */}
                <button
                  type="button"
                  className={secondaryButton}
                  disabled={busy}
                  onClick={() => onRename(host)}
                >
                  重命名
                </button>
                <button
                  type="button"
                  className="rounded-lg border border-border px-3 py-1.5 text-ui-sm text-destructive hover:bg-surface-hover disabled:opacity-50"
                  disabled={busy}
                  onClick={() => onDelete(host)}
                >
                  删除
                </button>
              </div>
            </li>
          ))}
        </ul>
      )}
      {testResult ? (
        <pre className="max-h-64 overflow-auto rounded-lg bg-background p-3 text-ui-xs text-foreground-subtle">
          {testResult}
        </pre>
      ) : null}
    </section>
  );
}
