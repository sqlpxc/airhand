// 跨组件的操作：连接、我的设备、重新打开关闭的会话、关闭控制台（先确认）、全屏。
import { api, toProblem, type QualitySettings, type SavedDevice } from "./api";
import * as devices from "./devices";
import { OS } from "./platform";
import { RemoteSession } from "./session";
import { emptyDraft, isDesktop, store, type Session } from "./store";
import type { TerminalSession } from "./terminal";

export { fmtCode } from "./devices";

/** 新建连接标签里正在连的会话（关掉这个标签就放弃） */
let pending: Session | null = null;

/**
 * 怎么连：配对码（对方要求配对时；对方的身份变了、用户确认是重装之后也是重新配对，
 * 配对码认的就是对方，记着的旧公钥不作数，见 airhand_proto::handshake 的"身份"）
 */
export interface OpenOptions {
  pairing?: string | null;
}

/**
 * 连接控制码为 `code` 的电脑，在新建连接标签里显示进度和错误，连上后这个标签变成会话标签。
 * 已经有这台电脑的标签：切过去（断开了就重新连接）。
 */
export async function openSession(code: string, settings: QualitySettings, opts: OpenOptions = {}): Promise<void> {
  const st = store.get();
  if (api.kind === "desktop" && st.deviceStorage !== "ready") return;
  const dup = st.sessions.filter(isDesktop).find((s) => s.code === code);
  if (dup) {
    if (st.view === "new") store.closeDraft();
    store.setView(dup.id);
    if (dup.state === "closed") {
      if (opts.pairing) dup.pairWith(opts.pairing);
      else dup.reconnect();
    }
    return;
  }
  if (!st.draft) store.newTab();
  if (store.get().draft?.busy) return;
  store.patchDraft({ digits: code.split(""), busy: true, error: null, terminal: false });
  // 我的设备里有：带着上次的重连凭证连（对方不在线时等它上线，而不是报错），连上之前就显示它的名字；
  // 只认记着的对方公钥（带着配对码时认配对码，连上之后记下对方现在的公钥）
  const saved = st.devices.find((d) => d.code === code);
  const s = new RemoteSession(code, settings, saved, opts.pairing);
  pending = s;
  try {
    await s.open();
    if (pending !== s) {
      // 等待期间关掉了新建连接标签
      s.dispose();
      return;
    }
    store.add(s);
    // 连上了就记进我的设备（在等对方上线的，等连上时再记）；之后每次重连、改画质也更新
    if (s.sid !== null) rememberSession(s);
    s.onConnected = rememberSession;
    s.onSettingsChange = rememberQuality;
    s.onInputSettingsChange = rememberInputSettings;
  } catch (e) {
    s.dispose();
    if (pending === s) store.patchDraft({ busy: false, error: toProblem(e) });
  } finally {
    if (pending === s) pending = null;
  }
}

/**
 * 在控制码为 `code` 的电脑上开一个远程终端（不传画面，见 terminal.ts），在新建连接标签里显示进度和错误，连上后这个标签变成终端标签。
 * 同一台电脑可以开好几个终端（每个标签一个）
 */
export async function openTerminal(code: string, opts: OpenOptions = {}): Promise<void> {
  const st = store.get();
  if (api.kind === "desktop" && st.deviceStorage !== "ready") return;
  if (!st.draft) store.newTab();
  if (store.get().draft?.busy) return;
  store.patchDraft({ digits: code.split(""), busy: true, error: null, terminal: true });
  // 和桌面会话一样：我的设备里有的带着上次的重连凭证、只认记着的对方公钥
  const saved = st.devices.find((d) => d.code === code);
  // 终端（xterm.js）用到时才加载：不开终端的不用多下载它
  let s: TerminalSession;
  try {
    const { TerminalSession } = await import("./terminal");
    s = new TerminalSession(code, saved, opts.pairing);
  } catch (e) {
    store.patchDraft({ busy: false, error: toProblem(e) });
    return;
  }
  pending = s;
  try {
    await s.open();
    if (pending !== s) {
      s.dispose();
      return;
    }
    store.add(s);
    if (s.sid !== null) rememberTerminal(s);
    s.onConnected = rememberTerminal;
  } catch (e) {
    s.dispose();
    if (pending === s) store.patchDraft({ busy: false, error: toProblem(e) });
  } finally {
    if (pending === s) pending = null;
  }
}

/** 关闭新建连接标签（正在连接就放弃） */
export function closeDraft() {
  const st = store.get();
  if (!st.draft || st.sessions.length === 0) return;
  pending = null;
  store.closeDraft();
}

/** 关闭标签：会话标签 = 断开连接，新建连接标签 = 放弃输入 */
export function closeTab(view: string) {
  if (view === "new") closeDraft();
  else if (view !== "grid") store.remove(view);
}

/** 重新打开最近关闭的会话（Ctrl+Shift+T） */
export function reopenLast() {
  const r = store.get().recent[0];
  if (!r) return;
  store.newTab();
  if (r.settings) void openSession(r.code, r.settings);
  else void openTerminal(r.code);
}

// ── 我的设备 ──

/** 桌面版在连接之前读取设备的身份和偏好。读取失败时可以重试 */
let loadingDevices: Promise<void> | null = null;

export function loadDevices(): Promise<void> {
  if (api.kind === "web") {
    store.setDeviceStorage("memory");
    return Promise.resolve();
  }
  if (loadingDevices) return loadingDevices;
  if (store.get().deviceStorage === "ready") return Promise.resolve();
  store.setDeviceStorage("loading");
  loadingDevices = api.loadDevices().then((list) => {
    if (list === null) throw new Error("the desktop did not return the saved devices");
    store.setDevices(list.slice(0, devices.MAX_DEVICES), "ready");
  }).catch((e) => {
    console.warn("can't load the saved devices", e);
    store.setDeviceStorage("failed");
  }).finally(() => {
    loadingDevices = null;
  });
  return loadingDevices;
}

/** 保存：一次只存一份，存的时候取最新的列表（连续几次变化只存最后一次，也不会旧的盖掉新的） */
let saving: Promise<void> = Promise.resolve();
let dirty = false;
/** 还没存完的次数 */
let unsaved = 0;

function queueDeviceWrite(write: () => Promise<void>): Promise<void> {
  unsaved++;
  const task = saving.then(write).finally(() => {
    unsaved--;
  });
  saving = task.catch(() => {});
  return task;
}

function saveDevices() {
  if (store.get().deviceStorage !== "ready") return;
  dirty = true;
  void queueDeviceWrite(async () => {
    if (!dirty) return;
    dirty = false;
    await api.saveDevices(store.get().devices);
  }).catch((e) => console.warn("can't save the devices", e));
}

function setDevices(list: SavedDevice[]) {
  if (list === store.get().devices) return;
  store.setDevices(list);
  saveDevices();
}

/** 连上了：记下这台电脑（名字、系统、重连凭证、画质、鼠标模式、时间） */
export function rememberSession(s: RemoteSession) {
  const seen = {
    code: s.code,
    name: s.hostName,
    os: s.hostOs,
    resume: s.resumeToken,
    quality: s.settings,
    hostKey: s.hostKey,
    mouse: s.mouseMode,
    swapCtrlCommand: s.swapCtrlCommand,
  };
  setDevices(devices.remember(store.get().devices, seen, Date.now()));
}

/** 终端连上了：同样记下这台电脑（画质、鼠标模式这些桌面的偏好不动） */
function rememberTerminal(s: TerminalSession) {
  const seen = {
    code: s.code,
    name: s.hostName,
    os: s.hostOs,
    resume: s.resumeToken,
    quality: null,
    hostKey: s.hostKey,
  };
  setDevices(devices.remember(store.get().devices, seen, Date.now()));
}

/** 画质改了：下次用同样的画质连（只更新已经记下的） */
function rememberQuality(s: RemoteSession) {
  setDevices(devices.patchDevice(store.get().devices, s.code, { quality: s.settings }));
}

/** 输入偏好按设备记住（只更新已经记下的） */
function rememberInputSettings(s: RemoteSession) {
  setDevices(devices.patchDevice(store.get().devices, s.code, { mouse: s.mouseMode, swapCtrlCommand: s.swapCtrlCommand }));
}

export const renameDevice = (code: string, name: string) =>
  setDevices(devices.renameDevice(store.get().devices, code, name));
export async function setDeviceAutoPrivacy(code: string, on: boolean) {
  const st = store.get();
  const write = st.autoPrivacyWrites.get(code);
  if (st.deviceStorage !== "ready" || write === "enabling" || write === "disabling") return;
  store.setAutoPrivacyWrite(code, on ? "enabling" : "disabling");
  try {
    await queueDeviceWrite(async () => {
      const list = store.get().devices;
      const next = devices.patchDevice(list, code, { autoPrivacy: on });
      if (next === list) return;
      await api.saveDevices(next);
      // 写入期间的改名、画质等改动仍由同一条队列保存；这里只确认防窥偏好的变化
      store.setDevices(devices.patchDevice(store.get().devices, code, { autoPrivacy: on }));
    });
    store.setAutoPrivacyWrite(code, null);
  } catch (e) {
    store.setAutoPrivacyWrite(code, "failed");
    throw e;
  }
}
export const forgetDevice = (code: string) => setDevices(devices.forgetDevice(store.get().devices, code));
export const restoreDevice = (d: SavedDevice) => setDevices(devices.restoreDevice(store.get().devices, d));

/** 等正在保存的存完（关闭控制台之前） */
const devicesSaved = () => Promise.race([saving, new Promise((r) => setTimeout(r, 1500))]);

/** 键盘回到当前会话的远程画面（关掉主菜单之后等） */
export function focusActive() {
  const st = store.get();
  st.sessions.find((s) => s.id === st.view)?.focus();
}

/** 新建连接标签：清空输入 */
export function resetDraft() {
  store.patchDraft(emptyDraft());
}

// ── 关闭控制台 ──

/** 还连着（或者在等、在重连）的会话数：为 0 时关闭控制台不会丢掉什么，不用问 */
const activeSessions = () => store.get().sessions.filter((s) => s.state !== "closed").length;

/**
 * 窗口要关闭了（标题栏的关闭按钮、任务栏、Alt+F4、macOS 的红灯，见 App 里的 onCloseRequested）：
 * 关闭控制台 = 断开所有会话（本机的被控端不受影响，一直运行），有会话时先问一下。返回 true 表示直接关
 */
export function allowClose(): boolean {
  const n = activeSessions();
  if (n > 0) {
    store.setConfirm({ kind: "close", sessions: n });
    return false;
  }
  // 我的设备还没存完：存完再关
  if (unsaved > 0) {
    void devicesSaved().then(() => api.frame?.destroy());
    return false;
  }
  return true;
}

/** 用户确认之后 */
export async function quit() {
  store.setConfirm(null);
  await devicesSaved();
  await api.frame?.destroy();
}

// ── 全屏 ──

// Keyboard Lock API：全屏时捕获 Win、Alt+Tab 等系统快捷键并发送给远端
type KeyboardLock = { lock?: (codes?: string[]) => Promise<void>; unlock?: () => void };
const keyboardApi = () => (navigator as Navigator & { keyboard?: KeyboardLock }).keyboard;

// macOS 桌面版只用窗口全屏：WKWebView 不支持键盘锁定，网页全屏没有用处，
// 而且 WebKit 会把网页挪进它自己的全屏窗口，再加上窗口全屏就成了两个全屏空间
const WEB_FULLSCREEN = !(api.frame && OS === "mac");

/** 进入 / 退出全屏（网页全屏 + 键盘锁定 + 窗口全屏）。可以重复调用 */
export async function applyFullscreen(on: boolean) {
  if (WEB_FULLSCREEN && on) {
    // 先进入网页全屏（Keyboard Lock 的前提），再让窗口全屏
    if (!document.fullscreenElement) await document.documentElement.requestFullscreen?.().catch(() => {});
    await keyboardApi()?.lock?.().catch(() => {});
  } else if (WEB_FULLSCREEN) {
    keyboardApi()?.unlock?.();
    if (document.fullscreenElement) await document.exitFullscreen().catch(() => {});
  }
  await api.setWindowFullscreen(on).catch(() => {});
}

export async function toggleFullscreen() {
  const next = !store.get().immersive;
  store.setImmersive(next);
  await applyFullscreen(next);
}

