import assert from "node:assert/strict";
import fs from "node:fs";
import { stripTypeScriptTypes } from "node:module";
import { test } from "node:test";
import vm from "node:vm";
import type { SavedDevice } from "../src/lib/api.ts";
import * as devices from "../src/lib/devices.ts";

const settings = { fps: 30, bitrateKbps: 4000, maxShort: 1080, adaptive: true, codec: "h264" as const };
const saved: SavedDevice = {
  code: "482913", alias: null, name: "PC", os: "Windows", resume: null, lastUsed: 1,
  quality: settings, hostKey: "ab".repeat(32), autoPrivacy: true,
};

// 运行真正的连接入口和保存队列，模拟 Tauri 的异步读写。
function harness() {
  const state = {
    deviceStorage: "loading",
    devices: [] as SavedDevice[],
    autoPrivacyWrites: new Map<string, "enabling" | "disabling" | "failed">(),
    sessions: [],
    draft: { busy: false },
  };
  const store = {
    get: () => state,
    patchDraft: (patch: { busy: boolean }) => Object.assign(state.draft, patch),
    add() {},
    setDevices: (list: SavedDevice[], storage = state.deviceStorage) => {
      state.devices = list;
      state.deviceStorage = storage;
    },
    setDeviceStorage: (storage: string) => { state.deviceStorage = storage; },
    setAutoPrivacyWrite: (code: string, write: "enabling" | "disabling" | "failed" | null) => {
      if (write === null) state.autoPrivacyWrites.delete(code);
      else state.autoPrivacyWrites.set(code, write);
    },
  };
  const connections: (SavedDevice | undefined)[] = [];
  class RemoteSession {
    sid = null;
    private readonly saved: SavedDevice | undefined;
    constructor(_code: string, _settings: unknown, saved: SavedDevice | undefined) {
      this.saved = saved;
    }
    async open() { connections.push(this.saved); }
  }
  const api = {
    kind: "desktop",
    loadDevices: async (): Promise<SavedDevice[] | null> => [saved],
    saveDevices: async (_list: SavedDevice[]): Promise<void> => {},
  };
  const source = fs.readFileSync(new URL("../src/lib/actions.ts", import.meta.url), "utf8")
    .replace(/^import[\s\S]*?from "[^"]+";\r?\n/gm, "")
    .replace(/^export \{[^}]+\} from "[^"]+";\r?\n/gm, "");
  const js = stripTypeScriptTypes(source).replace(/\bexport\s+/g, "");
  const actions = vm.runInNewContext(
    js + "\n({ loadDevices, openSession, openTerminal, renameDevice, setDeviceAutoPrivacy })",
    { api, store, RemoteSession, devices, isDesktop: () => true, console: { warn() {} } },
  ) as Pick<typeof import("../src/lib/actions.ts"),
    "loadDevices" | "openSession" | "openTerminal" | "renameDevice" | "setDeviceAutoPrivacy">;
  return { actions, api, connections, state };
}

test("桌面连接等设备偏好读完，读失败时不把它当作空列表", async () => {
  const { actions, api, connections, state } = harness();
  const read = Promise.withResolvers<SavedDevice[]>();
  api.loadDevices = () => read.promise;
  const loading = actions.loadDevices();
  assert.equal(actions.loadDevices(), loading);
  await actions.openSession(saved.code, settings);
  await actions.openTerminal(saved.code);
  assert.equal(connections.length, 0);
  assert.equal(state.draft.busy, false);
  read.reject(new Error("can't read config"));
  await loading;
  assert.equal(state.deviceStorage, "failed");
  await actions.openSession(saved.code, settings);
  assert.equal(connections.length, 0);

  api.loadDevices = async () => [saved];
  await actions.loadDevices();
  await actions.openSession(saved.code, settings);
  assert.equal(state.deviceStorage, "ready");
  assert.equal(connections[0]?.autoPrivacy, true);
});

test("设备防窥等写入成功才确认，失败后可重试并保留期间的改名", async () => {
  const { actions, api, state } = harness();
  api.loadDevices = async () => [{ ...saved, autoPrivacy: false }];
  await actions.loadDevices();
  api.saveDevices = async () => { throw new Error("can't write config"); };
  await assert.rejects(actions.setDeviceAutoPrivacy(saved.code, true), /can't write config/);
  assert.equal(state.devices[0].autoPrivacy, false);
  assert.equal(state.autoPrivacyWrites.get(saved.code), "failed");

  const write = Promise.withResolvers<void>();
  const writes: SavedDevice[][] = [];
  api.saveDevices = async (list) => {
    writes.push(list);
    if (writes.length === 1) await write.promise;
  };
  const saving = actions.setDeviceAutoPrivacy(saved.code, true);
  await Promise.resolve();
  assert.equal(state.autoPrivacyWrites.get(saved.code), "enabling");
  assert.equal(state.devices[0].autoPrivacy, false);
  actions.renameDevice(saved.code, "书房");
  write.resolve();
  await saving;
  await new Promise(setImmediate);
  assert.equal(state.autoPrivacyWrites.has(saved.code), false);
  assert.equal(state.devices[0].autoPrivacy, true);
  assert.equal(state.devices[0].alias, "书房");
  assert.equal(writes.at(-1)?.[0].autoPrivacy, true);
  assert.equal(writes.at(-1)?.[0].alias, "书房");
});
