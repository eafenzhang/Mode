/**
 * ControlLink 的路径诊断接线（remote-control-v3 §5.2.1）。
 *
 * 从 `controlLink.ts` 拆出的原因：链路文件已到架构行数上限（400 行），
 * 而这段逻辑只做「把协商层的定性结果写回会话 + 通知调用方」，与链路状态机无关。
 */
import type { PathDiagnostics } from "../domain/pathDiagnostics.js";

interface PathDiagnosticsSink {
  /** 会话可能已销毁（连接提前关闭）：由调用方判空后写入。 */
  writeToSession(connectionId: string, diagnostics: PathDiagnostics): void;
  /** 对外回调；日志/展示由上层决定，链路层不解释。 */
  notify(connectionId: string, diagnostics: PathDiagnostics): void;
}

/** 组装 P2PNegotiation 需要的 `onPathDiagnostics` 回调。 */
export function createPathDiagnosticsReporter(
  sink: PathDiagnosticsSink,
): (connectionId: string, diagnostics: PathDiagnostics) => void {
  return (connectionId, diagnostics) => {
    // 定性结果晚于选路到达：只更新展示字段，不改已绑定的数据面。
    sink.writeToSession(connectionId, diagnostics);
    sink.notify(connectionId, diagnostics);
  };
}
