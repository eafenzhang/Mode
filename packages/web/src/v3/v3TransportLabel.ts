import type { PathDiagnostics, PathMode, TransportKind } from "@mode/remote-core/web";

/**
 * `/v3` 页面的传输展示（remote-control-v3 §5.2.1）。
 *
 * 为什么不是 React state：三处入口（工作区测试 / 连接测试 / 进入桌面）都是「建链 → 立刻
 * 读一次结果写进字符串」，用 state 反而要处理渲染时序；这里只需要一个稳定的可变引用。
 *
 * 为什么需要它：
 * - `onTransport` 只给协议档位（lan/p2p/relay），`turn` 是 p2p 档位的**子形态**，
 *   只能由路径定性（ICE 选中候选对里的 relay 候选）得出；
 * - 定性在建链之后异步到达，因此读取必须发生在 `await connect()` 之后。
 *
 * 从 `WebV3Page` 抽出的原因：该文件已接近 `max-lines` 上限（395/400）。
 */
export interface V3TransportLabel {
  onTransport: (transport: TransportKind) => void;
  onPathDiagnostics: (diagnostics: PathDiagnostics) => void;
  /** 当前可展示的文本；尚未选路时为「未知」。 */
  label: () => string;
  /** 当前协议档位；未选路时 null。 */
  transport: () => TransportKind | null;
  /** 当前路径定性；未探测或后端不支持时 undefined。 */
  pathMode: () => PathMode | undefined;
}

/** 每次建链调用一次：闭包持有本次连接的状态，不会跨连接串味。 */
export function createV3TransportLabel(): V3TransportLabel {
  let transport: TransportKind | null = null;
  let pathMode: PathMode | undefined;
  return {
    onTransport: (selected) => {
      transport = selected;
      // 换连接时旧的定性结果失效，避免把上一次的 turn 显示到新连接上。
      if (selected !== "p2p") pathMode = undefined;
    },
    onPathDiagnostics: (diagnostics) => {
      pathMode = diagnostics.mode;
    },
    // turn 只对 p2p 档位有意义；档位不是 p2p 时按档位展示。
    label: () => (transport === "p2p" && pathMode === "turn" ? "turn" : (transport ?? "未知")),
    transport: () => transport,
    pathMode: () => pathMode,
  };
}
