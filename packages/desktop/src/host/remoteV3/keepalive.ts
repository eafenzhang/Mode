/**
 * v3 业务连接保活（docs/specs/remote-control-v3.md §7）。
 *
 * Relay/DataChannel 数据面空闲时没有协议级心跳，NAT/负载均衡可能把连接静默丢弃：
 * 客户端本地仍认为连接可用，下一条 RPC 要等满 15s 超时才触发重连。定期发业务层
 * `ping` 既维持链路活跃，也通过 `pong` 看门狗及时发现半开连接。
 */
export interface ConnectionKeepaliveOptions {
  intervalMs: number;
  timeoutMs: number;
  sendPing: () => void;
  onTimeout: () => void;
}

export class ConnectionKeepalive {
  private interval: NodeJS.Timeout | null = null;
  private pongTimer: NodeJS.Timeout | null = null;
  private stopped = false;

  constructor(private readonly options: ConnectionKeepaliveOptions) {}

  start(): void {
    if (this.stopped || this.interval) return;
    this.interval = setInterval(() => this.tick(), this.options.intervalMs);
    this.interval.unref?.();
  }

  /** 收到任意 pong 即认为数据面仍可往返。 */
  notifyPong(): void {
    if (!this.pongTimer) return;
    clearTimeout(this.pongTimer);
    this.pongTimer = null;
  }

  stop(): void {
    if (this.stopped) return;
    this.stopped = true;
    if (this.interval) {
      clearInterval(this.interval);
      this.interval = null;
    }
    if (this.pongTimer) {
      clearTimeout(this.pongTimer);
      this.pongTimer = null;
    }
  }

  private tick(): void {
    if (this.stopped || this.pongTimer) return;
    try {
      this.options.sendPing();
    } catch {
      this.options.onTimeout();
      return;
    }
    this.pongTimer = setTimeout(() => {
      this.pongTimer = null;
      if (this.stopped) return;
      this.options.onTimeout();
    }, this.options.timeoutMs);
    this.pongTimer.unref?.();
  }
}
