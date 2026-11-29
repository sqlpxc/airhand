// 连接后自动全屏：启动注入默认值读取与触发条件判定。
import assert from "node:assert/strict";
import { test } from "node:test";
import { initialAutoFullscreen, shouldAutoFullscreen } from "../src/lib/auto-fullscreen.ts";

test("initialAutoFullscreen：未注入或非布尔 true 时默认关闭，为 true 时开启", () => {
  assert.equal(initialAutoFullscreen(undefined), false);
  assert.equal(initialAutoFullscreen(false), false);
  assert.equal(initialAutoFullscreen("true"), false);
  assert.equal(initialAutoFullscreen(1), false);
  assert.equal(initialAutoFullscreen(true), true);

  const g = globalThis as { __AIRHAND_AUTO_FULLSCREEN__?: unknown };
  const prevDesc = Object.getOwnPropertyDescriptor(g, "__AIRHAND_AUTO_FULLSCREEN__");
  try {
    g.__AIRHAND_AUTO_FULLSCREEN__ = true;
    assert.equal(initialAutoFullscreen(), true);
    g.__AIRHAND_AUTO_FULLSCREEN__ = false;
    assert.equal(initialAutoFullscreen(), false);
  } finally {
    if (prevDesc) Object.defineProperty(g, "__AIRHAND_AUTO_FULLSCREEN__", prevDesc);
    else delete g.__AIRHAND_AUTO_FULLSCREEN__;
  }
});

test("shouldAutoFullscreen：仅桌面端、开启选项、首次连接且正在查看该会话时返回 true", () => {
  const base = { isDesktop: true, enabled: true, alreadyTriggered: false, isActiveView: true };
  assert.equal(shouldAutoFullscreen(base), true);
  assert.equal(shouldAutoFullscreen({ ...base, isDesktop: false }), false);
  assert.equal(shouldAutoFullscreen({ ...base, enabled: false }), false);
  assert.equal(shouldAutoFullscreen({ ...base, alreadyTriggered: true }), false);
  assert.equal(shouldAutoFullscreen({ ...base, isActiveView: false }), false);
});
