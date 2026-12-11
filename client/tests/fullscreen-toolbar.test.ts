import assert from "node:assert/strict";
import fs from "node:fs";
import { stripTypeScriptTypes } from "node:module";
import { test } from "node:test";
import vm from "node:vm";
import { FULLSCREEN_TOOLBAR_KEY, listenForToolbarShortcut, loadFullscreenToolbarMode, manualToolbarPointer } from "../src/lib/fullscreen-toolbar.ts";

test("toolbar preference defaults to auto and restores the saved mode", (t) => {
  const globals = globalThis as typeof globalThis & { __AIRHAND_FULLSCREEN_TOOLBAR__?: unknown };
  const storage = Object.getOwnPropertyDescriptor(globals, "localStorage");
  const injected = Object.getOwnPropertyDescriptor(globals, "__AIRHAND_FULLSCREEN_TOOLBAR__");
  t.after(() => {
    if (storage) Object.defineProperty(globals, "localStorage", storage);
    else Reflect.deleteProperty(globals, "localStorage");
    if (injected) Object.defineProperty(globals, "__AIRHAND_FULLSCREEN_TOOLBAR__", injected);
    else delete globals.__AIRHAND_FULLSCREEN_TOOLBAR__;
  });
  delete globals.__AIRHAND_FULLSCREEN_TOOLBAR__;
  let saved: string | null = null;
  Object.defineProperty(globals, "localStorage", {
    configurable: true,
    value: { getItem(key: string) { assert.equal(key, FULLSCREEN_TOOLBAR_KEY); return saved; } },
  });
  assert.equal(loadFullscreenToolbarMode(), "auto");
  for (const mode of ["visible", "auto", "hidden"]) {
    saved = mode;
    assert.equal(loadFullscreenToolbarMode(), mode);
  }
  saved = "invalid";
  assert.equal(loadFullscreenToolbarMode(), "auto");
  saved = "visible";
  globals.__AIRHAND_FULLSCREEN_TOOLBAR__ = "hidden";
  assert.equal(loadFullscreenToolbarMode(), "hidden");
  globals.__AIRHAND_FULLSCREEN_TOOLBAR__ = "invalid";
  assert.equal(loadFullscreenToolbarMode(), "auto");
  delete globals.__AIRHAND_FULLSCREEN_TOOLBAR__;
  Object.defineProperty(globals, "localStorage", { configurable: true, get() { throw new Error("unavailable"); } });
  assert.equal(loadFullscreenToolbarMode(), "auto");
});

test("locked-hidden toolbar waits for pointer entry, stays during a menu, and hides on exit", () => {
  assert.equal(manualToolbarPointer("hidden", true, false), "hidden");
  assert.equal(manualToolbarPointer("waiting", false, false), "waiting");
  assert.equal(manualToolbarPointer("waiting", true, false), "entered");
  assert.equal(manualToolbarPointer("entered", false, true), "entered");
  assert.equal(manualToolbarPointer("entered", false, false), "hidden");
  assert.equal(manualToolbarPointer("hidden", true, false), "hidden");
});

function key(target: EventTarget, type: "keydown" | "keyup", fields: Partial<KeyboardEvent> = {}) {
  const event = Object.assign(new Event(type, { cancelable: true }), {
    key: "Home", code: "Home", ctrlKey: true, altKey: true, shiftKey: false, metaKey: false, repeat: false, ...fields,
  });
  target.dispatchEvent(event);
  return event.defaultPrevented;
}

test("Ctrl+Alt+Home is local only in fullscreen hidden mode and consumes its release", () => {
  const target = new EventTarget();
  let enabled = false;
  let reveals = 0;
  const dispose = listenForToolbarShortcut(target, () => enabled, () => reveals++);
  assert.equal(key(target, "keydown"), false);
  assert.equal(key(target, "keyup"), false);
  enabled = true;
  assert.equal(key(target, "keydown", { ctrlKey: false }), false);
  assert.equal(key(target, "keyup", { ctrlKey: false }), false);
  assert.equal(key(target, "keydown", { altKey: false }), false);
  assert.equal(key(target, "keyup", { altKey: false }), false);
  assert.equal(key(target, "keydown", { shiftKey: true }), false);
  assert.equal(key(target, "keyup", { shiftKey: true }), false);
  assert.equal(key(target, "keydown"), true);
  assert.equal(key(target, "keydown", { repeat: true }), true);
  enabled = false;
  assert.equal(key(target, "keyup", { ctrlKey: false, altKey: false }), true);
  assert.equal(reveals, 1);
  assert.equal(key(target, "keydown"), false);
  dispose();
});

test("a Home held before the modifier chord is still sent to the remote desktop", () => {
  const target = new EventTarget();
  let reveals = 0;
  const dispose = listenForToolbarShortcut(target, () => true, () => reveals++);
  assert.equal(key(target, "keydown", { ctrlKey: false, altKey: false }), false);
  assert.equal(key(target, "keydown", { repeat: true }), false);
  assert.equal(key(target, "keyup"), false);
  assert.equal(reveals, 0);
  assert.equal(key(target, "keydown", { code: "Numpad7" }), true);
  assert.equal(key(target, "keyup", { code: "Numpad7", key: "7", ctrlKey: false, altKey: false }), true);
  assert.equal(reveals, 1);
  dispose();
});

test("rapid toolbar changes persist in order; a failed stale write does not affect the latest choice", async () => {
  const source = fs.readFileSync(new URL("../src/lib/actions.ts", import.meta.url), "utf8")
    .replace(/^import[\s\S]*?from "[^"]+";\r?\n/gm, "")
    .replace(/^export \{[^}]+\} from "[^"]+";\r?\n/gm, "");
  const js = stripTypeScriptTypes(source).replace(/\bexport\s+/g, "") +
    "\nglobalThis.choose = setFullscreenToolbarMode; globalThis.pending = () => saving;";
  let failFirst!: (error: Error) => void;
  const first = new Promise<void>((_, reject) => { failFirst = reject; });
  const writes: string[] = [];
  const state = { fullscreenToolbarMode: "auto", fullscreenToolbarSaveFailed: false };
  const sandbox: any = {
    api: { async setFullscreenToolbarMode(mode: string) { writes.push(mode); if (writes.length === 1) await first; } },
    OS: "win",
    store: {
      get: () => state,
      setFullscreenToolbarMode(mode: string) { state.fullscreenToolbarMode = mode; state.fullscreenToolbarSaveFailed = false; },
      setFullscreenToolbarSaveFailed(failed: boolean) { state.fullscreenToolbarSaveFailed = failed; },
    },
    console: { warn() {} },
  };
  vm.runInNewContext(js, sandbox);
  sandbox.choose("visible");
  await Promise.resolve();
  sandbox.choose("auto");
  sandbox.choose("hidden");
  await Promise.resolve();
  assert.deepEqual(writes, ["visible"]);
  assert.equal(state.fullscreenToolbarMode, "hidden");
  failFirst(new Error("failed"));
  await sandbox.pending();
  assert.deepEqual(writes, ["visible", "hidden"]);
  assert.equal(state.fullscreenToolbarSaveFailed, false);
});
