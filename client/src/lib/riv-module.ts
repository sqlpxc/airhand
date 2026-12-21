// 桌面版由 Rust 直接解 RIV，不加载 Wasm。只有浏览器需要 riv-web。
export type RivBackend = "native" | WebAssembly.Module;

async function backend(): Promise<RivBackend | null> {
  const native = (globalThis as { __AIRHAND_RIV__?: boolean }).__AIRHAND_RIV__;
  if (native !== undefined) return native ? "native" : null;
  if (typeof document === "undefined" || typeof WebAssembly === "undefined") return null;
  const assets = import.meta.glob<string>("./riv_web.wasm", { import: "default", query: "?url" });
  const load = assets["./riv_web.wasm"];
  if (!load) return null;
  try {
    const url = await load();
    const res = await fetch(url, { signal: AbortSignal.timeout(5000) });
    if (!res.ok) throw new Error(`HTTP ${res.status}`);
    return await WebAssembly.compile(await res.arrayBuffer());
  } catch (error) {
    console.warn("RIV decoder unavailable", error);
    return null;
  }
}

export const rivBackend = backend();
