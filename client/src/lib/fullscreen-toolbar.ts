/** 全屏远程画面的工具栏：默认沿用原来的自动隐藏行为。 */
export const FULLSCREEN_TOOLBAR_MODES = ["visible", "auto", "hidden"] as const;
export type FullscreenToolbarMode = (typeof FULLSCREEN_TOOLBAR_MODES)[number];
export const FULLSCREEN_TOOLBAR_KEY = "airhand.fullscreenToolbar";

export function isFullscreenToolbarMode(value: unknown): value is FullscreenToolbarMode {
  return FULLSCREEN_TOOLBAR_MODES.some((mode) => mode === value);
}

/** 桌面版由 Rust 注入 config.toml 中的值；网页版从浏览器读取。 */
export function loadFullscreenToolbarMode(): FullscreenToolbarMode {
  const injected = (globalThis as { __AIRHAND_FULLSCREEN_TOOLBAR__?: unknown }).__AIRHAND_FULLSCREEN_TOOLBAR__;
  if (injected !== undefined) return isFullscreenToolbarMode(injected) ? injected : "auto";
  try {
    const saved = globalThis.localStorage?.getItem(FULLSCREEN_TOOLBAR_KEY);
    return isFullscreenToolbarMode(saved) ? saved : "auto";
  } catch {
    return "auto";
  }
}

/** 从画面中间唤出工具栏时，先等指针进入，再在明确离开后收起。 */
export type ManualToolbarReveal = "hidden" | "waiting" | "entered";

export function manualToolbarPointer(
  state: ManualToolbarReveal,
  inside: boolean,
  menuOpen: boolean,
): ManualToolbarReveal {
  if (state === "hidden") return state;
  if (inside) return "entered";
  return state === "entered" && !menuOpen ? "hidden" : state;
}

/** Ctrl+Alt+Home 是本地快捷键，仅在全屏且始终隐藏时接管 Home 的完整按下/松开。 */
export function listenForToolbarShortcut(target: EventTarget, enabled: () => boolean, reveal: () => void) {
  const swallowed = new Set<string>();
  const consume = (e: KeyboardEvent) => {
    e.preventDefault();
    e.stopPropagation();
  };
  const keydown = (event: Event) => {
    const e = event as KeyboardEvent;
    const code = e.code || e.key;
    if (e.repeat) {
      if (swallowed.has(code)) consume(e);
      return;
    }
    swallowed.delete(code);
    if (!enabled() || (e.code !== "Home" && e.key !== "Home") || !e.ctrlKey || !e.altKey || e.shiftKey || e.metaKey) return;
    swallowed.add(code);
    consume(e);
    reveal();
  };
  const keyup = (event: Event) => {
    const e = event as KeyboardEvent;
    if (swallowed.delete(e.code || e.key)) consume(e);
  };
  // 在远程画面自己的键盘事件（会阻止冒泡）之前接管，弹出窗口也一样。
  target.addEventListener("keydown", keydown, true);
  target.addEventListener("keyup", keyup, true);
  return () => {
    target.removeEventListener("keydown", keydown, true);
    target.removeEventListener("keyup", keyup, true);
  };
}
