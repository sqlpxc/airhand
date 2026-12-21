// 桌面端的原生 Rust 和浏览器的 riv-web 都使用 RIV CanvasDecoder 的同一份显示更新。
import type { VideoImage } from "./fit";
import type { RivBackend } from "./riv-module";

interface Decoder {
  memory: WebAssembly.Memory;
  open_stream(codec: number): boolean;
  reserve(length: number): number;
  decode(key: boolean, width: number, height: number): number;
  output_len(): number;
}

let backend: RivBackend | undefined;
export function installRiv(value: RivBackend) { backend = value; }

export class RivDecoder {
  private wasm?: Decoder;
  private patch?: { x: number; y: number; w: number; h: number; pixels: Uint8ClampedArray<ArrayBuffer> };
  private video = { x: 0, y: 0, w: 0, h: 0 };
  private width = 0;
  private height = 0;
  private ctx: OffscreenCanvasRenderingContext2D | null = null;
  private overlay: VideoFrame | null = null;

  constructor() {
    if (!backend) throw new Error("RIV decoder unavailable");
    if (backend !== "native") {
      this.wasm = new WebAssembly.Instance(backend).exports as unknown as Decoder;
      if (!this.wasm.open_stream(4)) throw new Error("riv-web does not support H.264");
    }
  }

  /** 先验证整条记录，返回需要 WebCodecs 解码的部分。present 之前不能提交下一条记录。 */
  apply(key: boolean, width: number, height: number, data: Uint8Array) {
    if (!width || !height || width > 3840 || height > 2304 || width * height > 3840 * 2160) {
      throw new Error("invalid RIV dimensions");
    }
    if (this.wasm) {
      const { memory, reserve, decode, output_len } = this.wasm;
      const input = reserve(data.byteLength);
      if (!input) throw new Error("invalid RIV packet length");
      new Uint8Array(memory.buffer, input, data.byteLength).set(data);
      const ptr = decode(key, width, height);
      if (!ptr) throw new Error("invalid RIV record or missing reference");
      data = new Uint8Array(memory.buffer, ptr, output_len());
    }
    if (data.length < 20) throw new Error("missing RIV canvas update");
    const view = new DataView(data.buffer, data.byteOffset, 20);
    const read = (i: number) => view.getUint16(i, true);
    const [dx, dy, dw, dh, x, y, w, h] = [0, 2, 4, 6, 8, 10, 12, 14].map(read);
    const end = 20 + dw * dh * 4;
    if (dx + dw > width || dy + dh > height || x + w > width || y + h > height ||
        end > data.length || (!!dw !== !!dh) || (!!w !== !!h) || (!w && data.length !== end)) {
      throw new Error("invalid RIV canvas update");
    }
    this.width = width;
    this.height = height;
    this.video = { x, y, w, h };
    this.patch = dw ? {
      x: dx, y: dy, w: dw, h: dh,
      pixels: new Uint8ClampedArray(data.buffer as ArrayBuffer, data.byteOffset + 20, end - 20),
    } : undefined;
    return end < data.length ? { width: w, height: h, key: !!view.getUint32(16, true), data: data.subarray(end) } : null;
  }

  /** 仅在整条记录就绪后绘制。桌面单独更新时，仍叠上上一次解码的视频窗口。 */
  present(frame?: VideoFrame): VideoImage {
    const { width, height, patch, video: { w, h, x, y } } = this;
    if (frame && (frame.displayWidth !== w || frame.displayHeight !== h)) {
      frame.close();
      throw new Error("wrong RIV video dimensions");
    }
    if (frame || !w) this.close();
    if (frame && w === width && h === height) return frame;
    if (frame) this.overlay = frame;
    if (w && !this.overlay) throw new Error("missing RIV video window");
    this.ctx ??= new OffscreenCanvas(width, height).getContext("2d", { alpha: false });
    if (!this.ctx) throw new Error("no RIV canvas");
    if (patch) this.ctx.putImageData(new ImageData(patch.pixels, patch.w, patch.h), patch.x, patch.y);
    this.patch = undefined;
    if (this.overlay) this.ctx.drawImage(this.overlay, x, y);
    return this.ctx.canvas;
  }

  close() {
    this.overlay?.close();
    this.overlay = null;
  }
}
