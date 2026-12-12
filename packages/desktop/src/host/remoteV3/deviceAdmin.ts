// 账号级设备维护（改名 / 撤销）。
//
// 单独成文件而不是塞进 `api.ts`：那个文件已到 `max-lines`（400 行）上限，
// 而这两个操作只依赖原生 `fetch`，不需要 `api.ts` 里的重试/JSON 解析栈。
//
// 端点语义（见 `packages/remote-server/src/api.ts`）：
// - `PATCH  /api/v1/devices/:id`  只改展示名，不动 identityKey/凭据/membership；
// - `DELETE /api/v1/devices/:id`  软删除，同时吊销凭据、回收 membership、关闭在线连接。
// 授权同口径：同账号会话可改账号内任意设备，设备凭证只能改自己。

/** 服务端名称约束（与设备注册时一致）。 */
const DEVICE_NAME_MAX_LENGTH = 64;

function deviceUrl(serverUrl: string, deviceId: string): string {
  return `${serverUrl.replace(/\/+$/, "")}/api/v1/devices/${encodeURIComponent(deviceId)}`;
}

export async function renameRemoteV3Device(input: {
  serverUrl: string;
  accessToken: string;
  deviceId: string;
  name: string;
  fetchImpl?: typeof fetch;
}): Promise<void> {
  const fetchImpl = input.fetchImpl ?? fetch;
  const name = input.name.trim();
  if (name.length === 0 || name.length > DEVICE_NAME_MAX_LENGTH) {
    throw new Error(`设备名称需要 1-${DEVICE_NAME_MAX_LENGTH} 个字符`);
  }
  const response = await fetchImpl(deviceUrl(input.serverUrl, input.deviceId), {
    method: "PATCH",
    headers: {
      authorization: `Bearer ${input.accessToken}`,
      "content-type": "application/json",
    },
    body: JSON.stringify({ name }),
  });
  if (!response.ok) {
    // 服务端在 `{ error: { message } }` 里给可读文案；读不到就退回状态码。
    const detail = await response
      .json()
      .then((body: unknown) => {
        const message = (body as { error?: { message?: unknown } })?.error?.message;
        return typeof message === "string" ? message : "";
      })
      .catch(() => "");
    throw new Error(detail || `重命名设备失败（HTTP ${response.status}）`);
  }
}

export async function deleteRemoteV3Device(input: {
  serverUrl: string;
  accessToken: string;
  deviceId: string;
  fetchImpl?: typeof fetch;
}): Promise<void> {
  const fetchImpl = input.fetchImpl ?? fetch;
  const response = await fetchImpl(deviceUrl(input.serverUrl, input.deviceId), {
    method: "DELETE",
    headers: { authorization: `Bearer ${input.accessToken}` },
  });
  if (!response.ok) {
    const detail = await response
      .json()
      .then((body: unknown) => {
        const message = (body as { error?: { message?: unknown } })?.error?.message;
        return typeof message === "string" ? message : "";
      })
      .catch(() => "");
    throw new Error(detail || `删除设备失败（HTTP ${response.status}）`);
  }
}
