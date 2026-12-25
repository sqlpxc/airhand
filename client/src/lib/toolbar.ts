/** 全屏悬浮条停靠的屏幕边缘，主窗口和弹出窗口共用。 */
export const TOOLBAR_EDGES = ["top", "bottom", "left", "right"] as const;
export type ToolbarEdge = (typeof TOOLBAR_EDGES)[number];

/** 和 .hot-edge 的厚度一致 */
const HOT_EDGE = 6;
/** 鼠标移出网页时，顶端可能还有菜单栏或刘海。 */
const LEAVE_TOP = 48;
/** 跨过热区与工具栏之间的空隙时不要收起 */
const KEEP_NEAR = 32;

type CursorOffset = () => Promise<{ x: number; y: number } | null>;

/** 主窗口和独立窗口都按各自的视口判断。原生位置只在 Windows 全屏时补查。 */
export function watchToolbarEdge(
  bar: HTMLElement, edge: ToolbarEdge, show: (visible: boolean) => void, readCursor?: CursorOffset,
) {
  const doc = bar.ownerDocument;
  const win = doc.defaultView!;
  const hot = bar.previousElementSibling;
  let visible = bar.classList.contains("revealed");
  let pressed = false;
  let timer: number | undefined;
  let revision = 0;
  const reveal = (next: boolean) => {
    if (visible === next) return;
    visible = next;
    show(next);
  };
  const distance = (x: number, y: number) => {
    switch (edge) {
      case "top": return y;
      case "bottom": return win.innerHeight - y;
      case "left": return x;
      case "right": return win.innerWidth - x;
    }
  };

  // 滑入动画期间 getBoundingClientRect() 给出的是移动中的位置。用布局位置
  // 判断鼠标是不是正往按钮上移，避免刚唤出就把工具栏收回。
  const near = (x: number, y: number) => {
    const parent = bar.offsetParent!.getBoundingClientRect();
    const left = parent.left + bar.offsetLeft;
    const top = parent.top + bar.offsetTop;
    return x >= left - KEEP_NEAR && x <= left + bar.offsetWidth + KEEP_NEAR
      && (edge === "top" || y >= top - KEEP_NEAR) && y <= top + bar.offsetHeight + KEEP_NEAR;
  };

  const cancel = () => {
    revision++;
    if (timer !== undefined) win.clearTimeout(timer);
    timer = undefined;
  };
  // WebView2 可能漏掉抵达边缘的最后一次移动。仅在靠近边缘停下、切回窗口或
  // 切换全屏后查一次。后续移动、失焦和卸载都使尚未返回的结果失效。
  const probe = () => {
    if (!readCursor || visible || pressed || doc.hidden || doc.pointerLockElement) return;
    const id = revision;
    timer = win.setTimeout(async () => {
      timer = undefined;
      if (!doc.hasFocus() || doc.pointerLockElement) return;
      const p = await readCursor().catch(() => null);
      if (!p || id !== revision || doc.pointerLockElement || !doc.hasFocus()) return;
      const x = p.x / win.devicePixelRatio, y = p.y / win.devicePixelRatio;
      if (x >= 0 && y >= 0 && x < win.innerWidth && y < win.innerHeight && distance(x, y) <= HOT_EDGE) reveal(true);
    }, 100);
  };
  const refresh = () => {
    cancel();
    if (pressed || doc.hidden || doc.pointerLockElement) return;
    if (hot?.matches(".hot-edge:hover")) reveal(true);
    else probe();
  };
  const onPointer = (e: PointerEvent) => {
    cancel();
    pressed = !!e.buttons;
    if (doc.pointerLockElement) return;
    const d = distance(e.clientX, e.clientY);
    if ((!pressed || e.type === "pointerdown") && d <= HOT_EDGE) reveal(true);
    else if (e.target !== win && bar.contains(e.target as Node)) reveal(true);
    else if (visible) reveal(near(e.clientX, e.clientY));
    else if (e.pointerType === "mouse" && d <= LEAVE_TOP) probe();
  };
  const onLeave = (e: MouseEvent) => {
    if (e.relatedTarget) return;
    cancel();
    if (!doc.pointerLockElement) reveal(!e.buttons && distance(e.clientX, e.clientY) <= (edge === "top" ? LEAVE_TOP : HOT_EDGE));
  };
  const blur = () => { pressed = false; cancel(); };
  const events = new AbortController();
  const { signal } = events;
  for (const type of ["pointerover", "pointermove", "pointerdown", "pointerup"] as const) {
    win.addEventListener(type, onPointer, { capture: true, passive: true, signal });
  }
  win.addEventListener("focus", refresh, { signal });
  win.addEventListener("resize", refresh, { signal });
  win.addEventListener("blur", blur, { signal });
  win.addEventListener("pointercancel", blur, { capture: true, signal });
  doc.addEventListener("mouseout", onLeave, { signal });
  doc.addEventListener("fullscreenchange", refresh, { signal });
  refresh();
  return () => {
    cancel();
    events.abort();
  };
}
