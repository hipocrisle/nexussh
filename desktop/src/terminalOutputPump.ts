/** One in-flight IPC read and one xterm write per session. No growing JS queue. */
export interface OutputChunk { data: number[]; closed: string | null; pending?: number; }
export class TerminalOutputPump {
  private stopped = false;
  private timer: ReturnType<typeof setTimeout> | undefined;
  constructor(private read: () => Promise<OutputChunk>,
    private write: (data: Uint8Array, done: () => void) => void,
    private closed: (reason: string) => void,
    private error: (error: unknown) => void,
    private pressure: (limited: boolean) => void = () => {}) {}
  start() { this.schedule(0); }
  stop() { this.stopped = true; clearTimeout(this.timer); }
  private schedule(delay: number) {
    if (!this.stopped) this.timer = setTimeout(() => { void this.step(); }, delay);
  }
  private async step() {
    try {
      const chunk = await this.read();
      if (this.stopped) return;
      if (chunk.data.length > 8192) throw new Error("Output chunk exceeds limit");
      this.pressure((chunk.pending ?? 0) > 512 * 1024);
      const next = () => {
        if (this.stopped) return;
        if (chunk.closed !== null) { this.stop(); this.closed(chunk.closed); }
        else this.schedule(chunk.data.length ? 8 : 24);
      };
      if (chunk.data.length) this.write(new Uint8Array(chunk.data), next);
      else next();
    } catch (error) {
      if (!this.stopped) { this.stop(); this.error(error); }
    }
  }
}
