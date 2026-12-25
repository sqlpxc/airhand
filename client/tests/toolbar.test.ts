import assert from "node:assert/strict";
import { test } from "node:test";
import { TOOLBAR_EDGES, watchToolbarEdge, type ToolbarEdge } from "../src/lib/toolbar.ts";

/** 独立窗口，工具栏只占所选边缘的中段。 */
function toolbar(edge: ToolbarEdge, readCursor?: Parameters<typeof watchToolbarEdge>[3], hovered = false) {
  let pending: (() => Promise<void>) | undefined;
  const win = Object.assign(new EventTarget(), {
    innerWidth: 1000, innerHeight: 600, devicePixelRatio: 2.5,
    setTimeout: (run: () => Promise<void>) => { pending = run; return 1; },
    clearTimeout: () => { pending = undefined; },
  });
  const doc = Object.assign(new EventTarget(), { defaultView: win, hasFocus: () => true, pointerLockElement: null as object | null });
  const [left, top, right, bottom] = {
    top: [200, 48, 800, 96], // 顶部另有 40 像素的刘海区域
    bottom: [200, 544, 800, 592],
    left: [8, 100, 116, 500],
    right: [884, 100, 992, 500],
  }[edge];
  let visible = false;
  const bar = {
    ownerDocument: doc,
    contains: () => false,
    classList: { contains: () => visible },
    previousElementSibling: { matches: () => hovered },
    offsetParent: { getBoundingClientRect: () => ({ left: 0, top: 0 }) },
    offsetLeft: left, offsetTop: top, offsetWidth: right - left, offsetHeight: bottom - top,
    getBoundingClientRect: () => ({ left, top: -56, right, bottom: -8 }), // 顶部工具栏刚开始滑入
  } as unknown as HTMLElement;
  const stop = watchToolbarEdge(bar, edge, (v) => { visible = v; }, readCursor);
  const fire = (clientX: number, clientY: number, type = "pointermove", buttons = 0) => {
    const target = type === "mouseout" ? doc : win;
    target.dispatchEvent(Object.assign(new Event(type), { clientX, clientY, buttons, pointerType: "mouse" }));
    return visible;
  };
  return { fire, win, doc, stop, visible: () => visible, run: () => pending?.() };
}

test("全屏前已停在顶边、只有进入事件、滑入期间移向工具按钮", () => {
  const top = toolbar("top", undefined, true);
  assert.equal(top.visible(), true);
  top.fire(510, 300);
  assert.equal(top.fire(510, 2, "pointerover"), true);
  assert.equal(top.fire(510, 60), true, "动画还在画面外时也能移向按钮");
  assert.equal(top.fire(510, 300), false);
  assert.equal(top.fire(510, 0, "pointerover", 1), false);
  assert.equal(top.fire(510, 0, "pointerup"), true);
  top.stop();
});

test("窗口切回时按本窗口的缩放比补查边缘，忽略窗口外、拖动和锁定的指针", async () => {
  let point = { x: 1200, y: -1 };
  const top = toolbar("top", async () => point);
  await top.run();
  assert.equal(top.visible(), false);
  point = { x: 1200, y: 12 };
  top.win.dispatchEvent(new Event("focus"));
  await top.run();
  assert.equal(top.visible(), true);
  top.fire(520, 300);
  top.fire(510, 9, "pointermove", 1);
  await top.run();
  assert.equal(top.visible(), false);
  top.doc.pointerLockElement = {};
  top.fire(510, 1);
  await top.run();
  assert.equal(top.visible(), false);
  top.stop();
});

test("靠近边缘后漏了最后一次移动才补唤出，已移开或退出全屏的迟到结果失效", async () => {
  let done!: (p: {x: number; y: number}) => void;
  const top = toolbar("top", () => new Promise(resolve => { done = resolve; }));
  for (const action of ["move", "blur", "reveal", "stop"]) {
    top.fire(500, 26);
    const inFlight = top.run();
    if (action === "move") top.fire(500, 320);
    if (action === "blur") top.win.dispatchEvent(new Event("blur"));
    if (action === "stop") top.stop();
    done({x: 1250, y: 0});
    await inFlight;
    assert.equal(top.visible(), action === "reveal", action);
    top.fire(500, 300);
  }
});

test("悬浮条只从选定的边缘唤出，跨过间隙、靠近工具栏时不收起，移开后收起", () => {
  const points: Record<ToolbarEdge, [number, number, number, number]> = {
    // 热区里的点和移向工具栏时经过的点
    top: [500, 0, 500, 7],
    bottom: [500, 599, 500, 593],
    left: [0, 300, 7, 300],
    right: [999, 300, 993, 300],
  };
  for (const edge of TOOLBAR_EDGES) {
    const { fire, stop } = toolbar(edge);
    for (const other of TOOLBAR_EDGES) {
      const [x, y] = points[other];
      if (other !== edge) assert.equal(fire(x, y), false, `${edge} / ${other}`);
    }
    const [x, y, gapX, gapY] = points[edge];
    assert.equal(fire(x, y, "pointermove", 1), false, "拖动经过热区");
    assert.equal(fire(x, y), true, edge);
    assert.equal(fire(gapX, gapY), true, "间隙");
    assert.equal(fire(500, 300), false, "返回画面");
    assert.equal(fire(x, y, "pointerdown", 1), true, "触摸热区");
    assert.equal(fire(500, 300), false);
    stop();
    assert.equal(fire(x, y), false, "退出全屏后不再监听");
  }
});

test("右侧和底部热区随所在窗口的大小变化，只有顶部为系统菜单栏留出额外距离", () => {
  const right = toolbar("right");
  const bottom = toolbar("bottom");
  right.win.innerWidth = 1440;
  bottom.win.innerHeight = 900;
  assert.equal(right.fire(999, 300), false);
  assert.equal(right.fire(1439, 300), true);
  assert.equal(bottom.fire(500, 599), false);
  assert.equal(bottom.fire(500, 899), true);
  assert.equal(bottom.fire(500, 870, "mouseout"), false);
  const top = toolbar("top");
  assert.equal(top.fire(500, 30, "mouseout"), true);
  assert.equal(top.fire(500, 30, "mouseout", 1), false);
});
