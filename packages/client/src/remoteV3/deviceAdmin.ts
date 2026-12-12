// 浏览器端的账号设备维护（改名 / 撤销）。
//
// 单独成文件而不是内联在 `webService.ts`：那个文件已接近 `max-lines` 上限，
// 而这两个操作只是带 token 的 REST 调用，不依赖 E2EE 链路或会话状态。
//
// 端点语义（见 `packages/remote-server/src/api.ts`）：
// - `PATCH  /api/v1/devices/:id`  只改展示名，不动 identityKey/凭据/membership；
// - `DELETE /api/v1/devices/:id`  软删除，同时吊销凭据、回收 membership、关闭在线连接。
// 授权同口径：同账号会话可改账号内任意设备，设备凭证只能改自己。

const DEVICE_NAME_MAX_LENGTH = 64;

export interface WebDeviceAdminProfile {
  serverUrl: string;
  accessToken: string;
}

function deviceUrl(serverUrl: string, deviceId: string): string {
  return `${serverUrl.replace(/\/+$/, "")}/api/v1/devices/${encodeURIComponent(deviceId)}`;
}

async function readServerMessage(response: Response, fallback: string): Promise<string> {
  const detail = await response
    .json()
    .then((body: unknown) => {
      const message = (body as { error?: { message?: unknown } })?.error?.message;
      return typeof message === "string" ? message : "";
    })
    .catch(() => "");
  return detail || `${fallback}（HTTP ${response.status}）`;
}

export async function renameWebDevice(
  profile: WebDeviceAdminProfile,
  deviceId: string,
  name: string,
): Promise<void> {
  const trimmed = name.trim();
  if (trimmed.length === 0 || trimmed.length > DEVICE_NAME_MAX_LENGTH) {
    throw new Error(`设备名称需要 1-${DEVICE_NAME_MAX_LENGTH} 个字符`);
  }
  const response = await fetch(deviceUrl(profile.serverUrl, deviceId), {
    method: "PATCH",
    headers: {
      authorization: `Bearer ${profile.accessToken}`,
      "content-type": "application/json",
    },
    body: JSON.stringify({ name: trimmed }),
  });
  if (!response.ok) throw new Error(await readServerMessage(response, "重命名设备失败"));
}

export async function deleteWebDevice(
  profile: WebDeviceAdminProfile,
  deviceId: string,
): Promise<void> {
  const response = await fetch(deviceUrl(profile.serverUrl, deviceId), {
    method: "DELETE",
    headers: { authorization: `Bearer ${profile.accessToken}` },
  });
  if (!response.ok) throw new Error(await readServerMessage(response, "删除设备失败"));
}
