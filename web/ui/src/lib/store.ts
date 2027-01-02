// 标签、会话和最近的设备只在当前页面中保留；界面偏好记在浏览器的 localStorage 里。
import { useCallback, useSyncExternalStore } from "react";
import { api } from "./browser";
import { decoderSupport } from "./codec";
import type { AppInfo, Codec, Problem, QualitySettings, RoutePolicy, SavedDevice, ServerState, SessionTarget } from "./api";
import { lanTarget, type ExtensionChoice, type ResolutionDraft } from "./connection-form";
import { fmtCode, LAN_SERVER, sameDevice } from "./devices";
import { ENHANCE_LEVELS, type EnhanceLevel } from "./enhance";
import { SCROLL_STYLES, type ScrollStyle } from "./scroll-style";
import { DEFAULT_PRESET, type PresetId } from "./presets";
import type { DesktopMode, RemoteSession } from "./session";
import type { TerminalSession } from "./terminal";
import { TOOLBAR_EDGES, type ToolbarPreferences } from "./toolbar";

/** 一个标签里的连接：桌面（画面）或者终端（见 terminal.ts） */
export type Session = RemoteSession | TerminalSession;
export type ConnectionMode = DesktopMode | "terminal";

/** 桌面会话（多屏总览、弹出窗口、画面的设置只管它们） */
export const isDesktop = (s: Session): s is RemoteSession => s.kind === "desktop";

/** "home" = 主页（连接 + 最近设备），"grid" = 多屏总览，"settings" = 设置，其余为会话 id */
export type View = "home" | "grid" | "settings" | string;

/** 设置页的各部分 */
export type SettingsSection = "general" | "server" | "about";

/** 主页上"连接"里正在输入的内容（切到别的标签再回来时还在） */
export interface Draft {
  lan: boolean;
  code: string;
  preset: PresetId;
  /** 只与当前控制码或局域网地址关联，不写入设备记录。 */
  pairing: string;
  /** 当前选择的连接方式。 */
  mode: ConnectionMode;
  resolution: ResolutionDraft;
  resolutionError: boolean;
  busy: boolean;
  /** 保存类型而不是文字：切换语言后错误提示也跟着变 */
  error: Problem | null;
}

/** 打开或恢复一次会话需要的参数。终端没有画质（settings 为 null）。 */
export interface SessionRequest {
  server: string;
  code: string;
  name: string;
  settings: QualitySettings | null;
  mode: ConnectionMode;
  extension?: ExtensionChoice;
}

/** 直接打开设备。重试始终使用原目标和连接参数，配对码不存放在这里。 */
export type DeviceConnection = SessionRequest & { error: Problem | null };

export type Confirm = { kind: "endTerminal"; n: number; session: TerminalSession } | null;

export interface RelayState extends SessionTarget {
  /** 本次控制台连接允许的服务端局域网目标，和中转的在线状态无关。 */
  lanTargets: readonly string[];
  status: ServerState;
  /** 在自动重试的 connecting 阶段仍保留上一次错误。 */
  problem: Problem | null;
}

interface State {
  /** 顺序就是标签的顺序（桌面和终端都在里面） */
  sessions: Session[];
  view: View;
  /** 控制台最小化或网页隐藏，只影响视频，不改变选中的标签。 */
  consoleHidden: boolean;
  /** 从哪里打开的设置（关掉设置时回去） */
  settingsFrom: View;
  settingsSection: SettingsSection;
  /** 只有手动输入的连接使用草稿。 */
  draft: Draft;
  deviceConnection: DeviceConnection | null;
  /** 每次要求把键盘放到主页的控制码输入框时加一 */
  homeFocus: number;
  /** 我的设备：连接过的电脑，最近连过的在前面 */
  devices: SavedDevice[];
  confirm: Confirm;
  relay: RelayState;
  app: AppInfo | null;
  decoders: Codec[];
  immersive: boolean;
  toolbar: ToolbarPreferences;
  toolbarSaveFailed: boolean;
  /** 发起会话和重连时读取；修改设置不会打断当前连接。 */
  route: RoutePolicy;
  /** 只在新建会话时读取，断线重连沿用会话内的选择。 */
  playRemoteSound: boolean;
  soundSaveFailed: boolean;
  /** 画面增强（所有会话通用，见 enhance.ts） */
  enhance: EnhanceLevel;
  /**
   * 对方把光标画进了画面里时（拖动、缩放窗口等）也显示本机的光标：跟手，只是和画面里的那个一起有两个。
   * 关掉时只看画面里的。所有会话通用，默认打开（见 session.ts 的 applyCursor）
   */
  localCursor: boolean;
  softwareCursor: boolean;
  /** 原始大小显示、画面比窗口大时画面怎么跟着指针移动（所有会话通用，见 scroll-style.ts） */
  scrollStyle: ScrollStyle;
}

const ENHANCE_KEY = "airhand.enhance";
const LOCAL_CURSOR_KEY = "airhand.localCursor";
const SOFTWARE_CURSOR_KEY = "airhand.softwareCursor";
const PLAY_REMOTE_SOUND_KEY = "airhand.playRemoteSound";
const SCROLL_STYLE_KEY = "airhand.scrollStyle";
const TOOLBAR_EDGE_KEY = "airhand.toolbarEdge";
const TOOLBAR_PINNED_KEY = "airhand.toolbarPinned";
const ROUTE_KEY = "airhand.route";

function loadRoute(): RoutePolicy {
  try {
    const v = globalThis.localStorage?.getItem(ROUTE_KEY);
    return v === "preferDirect" || v === "relayOnly" ? v : "auto";
  } catch {
    return "auto";
  }
}

/** 上次选的画面增强（读不到就是关） */
function loadEnhance(): EnhanceLevel {
  try {
    const v = globalThis.localStorage?.getItem(ENHANCE_KEY);
    return ENHANCE_LEVELS.find((l) => l === v) ?? "off";
  } catch {
    return "off";
  }
}

/** 本地光标的设置（读不到就是打开） */
function loadLocalCursor(): boolean {
  try {
    return globalThis.localStorage?.getItem(LOCAL_CURSOR_KEY) !== "0";
  } catch {
    return true;
  }
}

function loadToggle(key: string, fallback: boolean): boolean {
  try {
    const value = globalThis.localStorage?.getItem(key);
    return value === "1" ? true : value === "0" ? false : fallback;
  } catch {
    return fallback;
  }
}

function loadToolbar(): ToolbarPreferences {
  let edge: string | null | undefined;
  try {
    edge = globalThis.localStorage?.getItem(TOOLBAR_EDGE_KEY);
  } catch {
    // 浏览器禁用了本地存储。
  }
  return {
    edge: TOOLBAR_EDGES.find((e) => e === edge) ?? "top",
    pinned: loadToggle(TOOLBAR_PINNED_KEY, false),
  };
}

/** 滚屏方式的设置（读不到就是自动滚动） */
function loadScrollStyle(): ScrollStyle {
  try {
    const v = globalThis.localStorage?.getItem(SCROLL_STYLE_KEY);
    return SCROLL_STYLES.find((m) => m === v) ?? "auto";
  } catch {
    return "auto";
  }
}

/** 记下这台电脑的偏好 */
function saveLocal(key: string, value: string) {
  try {
    globalThis.localStorage.setItem(key, value);
    return true;
  } catch {
    // 存不了（例如浏览器禁用了存储）：只在这次有效
    return false;
  }
}

export const emptyDraft = (): Draft => ({
  lan: false,
  code: "",
  preset: DEFAULT_PRESET,
  pairing: "",
  mode: "desktop",
  resolution: { local: true, width: "", height: "" },
  resolutionError: false,
  busy: false,
  error: null,
});

let state: State = {
  sessions: [],
  view: "home",
  consoleHidden: false,
  settingsFrom: "home",
  settingsSection: "general",
  draft: emptyDraft(),
  deviceConnection: null,
  homeFocus: 0,
  devices: [],
  confirm: null,
  relay: { server: "", link: api, lanTargets: [], status: { state: "connecting" }, problem: null },
  app: null,
  decoders: [],
  immersive: false,
  toolbar: loadToolbar(),
  toolbarSaveFailed: false,
  route: loadRoute(),
  playRemoteSound: loadToggle(PLAY_REMOTE_SOUND_KEY, true),
  soundSaveFailed: false,
  enhance: loadEnhance(),
  localCursor: loadLocalCursor(),
  softwareCursor: loadToggle(SOFTWARE_CURSOR_KEY, false),
  scrollStyle: loadScrollStyle(),
};

const listeners = new Set<() => void>();

function set(patch: Partial<State>) {
  state = { ...state, ...patch };
  syncVisibility();
  for (const l of listeners) l();
}

/** 视频还要看窗口是否隐藏；声音播放和手柄归属只跟随标签。 */
function syncVisibility() {
  for (const s of state.sessions) {
    if (isDesktop(s)) s.setVisible(state.view === "grid" || state.view === s.id, state.consoleHidden);
    s.setForeground(state.view === s.id);
  }
}

/** 多屏总览标签：两台以上（桌面会话，终端不在总览里）才有意义；正在看的时候不消失 */
export const showGrid = (st: State) => {
  const n = st.sessions.filter(isDesktop).length;
  return n >= 2 || (st.view === "grid" && n > 0);
};

/**
 * 给用户看的服务器状态：连不上之后在重试的，连上之前都算离线（不在「离线」和「连接中」之间来回跳）；
 * 只有第一次连接（还没出过问题）时是连接中
 */
export type ServerStatus = "connected" | "connecting" | "offline";
export const serverStatus = (r: RelayState): ServerStatus =>
  r.status.state === "connected" ? "connected" : r.problem ? "offline" : "connecting";

/** 上线通知可能先于首次 connect 的回复，尚未加入标签栏的会话也要收到。 */
function notifySessions(server: string, notify: (s: Session) => void) {
  const opening = store.opening?.session;
  if (opening?.server === server) notify(opening);
  for (const s of state.sessions) if (s.server === server) notify(s);
}

/** 订阅控制台连接状态。实时通知优先于可能迟到的首次查询结果。 */
export function observeServer() {
  const { link } = state.relay;
  const update = (status: ServerState) => {
    const old = state.relay;
    const problem = status.state === "disconnected" ? status.reason : status.state === "connected" ? null : old.problem;
    const lost = status.state === "disconnected" && status.reason.kind === "consoleLost";
    const lanTargets = lost ? old.lanTargets : link.lanTargets ?? [];
    const draft = state.draft;
    // A replacement socket may revoke targets. Never reinterpret an address
    // (or its pairing code) as input for the relay or another LAN device.
    const changed = old.lanTargets !== lanTargets;
    const revoked = draft.lan && changed && (!lanTargets.length
      || (lanTarget(draft.code, old.lanTargets) && !lanTarget(draft.code, lanTargets)));
    const prompt = state.deviceConnection;
    const promptRevoked = changed && prompt?.server === LAN_SERVER && prompt.error && !lanTargets.includes(prompt.code);
    set({
      relay: { ...old, status, problem, lanTargets },
      ...(promptRevoked && { deviceConnection: { ...prompt, error: { kind: "lanDenied" } } }),
      ...(revoked && { draft: {
        ...draft, lan: old.server === LAN_SERVER || !!lanTargets.length,
        code: "", pairing: "", error: { kind: "lanDenied" },
      } }),
    });
    // 目标更换时也要唤醒等待中的标签，让 connect 在发送任何凭证前以 relayChanged 结束。
    if ((status.state === "connected" && old.status.state !== "connected")
      || (problem?.kind === "relayChanged" && old.problem?.kind !== "relayChanged")) {
      notifySessions(old.server, (s) => s.serverConnected());
    }
  };
  let initial = true;
  void link.serverStatus().then((s) => { if (initial) update(s); });
  const unStatus = link.onServerStatus((s) => { initial = false; update(s); });
  const unOnline = link.onHostOnline((code) => {
    if (state.relay.server !== LAN_SERVER) notifySessions(state.relay.server, (s) => s.hostOnline(code));
  });
  return () => { initial = false; unStatus(); unOnline(); };
}

export const store = {
  /** 不参与渲染。用对象身份取消尚在加载终端模块或等待握手的连接。 */
  opening: null as { target: SessionRequest; session?: Session } | null,
  get: () => state,
  subscribe: (fn: () => void) => {
    listeners.add(fn);
    return () => listeners.delete(fn);
  },
  setApp: (app: AppInfo) => set({
    app, relay: { ...state.relay, server: app.server },
    ...(app.server === LAN_SERVER && { draft: { ...state.draft, lan: true, code: "", pairing: "", error: null } }),
  }),
  setDecoders: (available: Codec[]) => set({ decoders: decoderSupport(available) }),
  setConsoleHidden: (consoleHidden: boolean) => {
    if (consoleHidden !== state.consoleHidden) set({ consoleHidden });
  },
  setView: (view: View) => {
    if (view === "settings") return store.openSettings();
    const isSession = state.sessions.some((s) => s.id === view);
    set({ view: isSession || view === "grid" ? view : "home", immersive: isSession ? state.immersive : false });
  },
  setImmersive: (immersive: boolean) => {
    set({ immersive });
    // 在请求窗口全屏前切换指针，不能等 resize 或下一包远端光标。
    const active = state.sessions.find((s) => s.id === state.view);
    if (active && isDesktop(active)) active.refreshCursor();
  },
  setRoute: (route: RoutePolicy) => {
    set({ route });
    saveLocal(ROUTE_KEY, route);
  },
  setPlayRemoteSound: (playRemoteSound: boolean) => {
    if (playRemoteSound === state.playRemoteSound) return;
    set({ playRemoteSound, soundSaveFailed: !saveLocal(PLAY_REMOTE_SOUND_KEY, playRemoteSound ? "1" : "0") });
  },
  setToolbar: (change: Partial<ToolbarPreferences>) => {
    const toolbar = { ...state.toolbar, ...change };
    if (toolbar.edge === state.toolbar.edge && toolbar.pinned === state.toolbar.pinned) return;
    const saved = saveLocal(TOOLBAR_EDGE_KEY, toolbar.edge) && saveLocal(TOOLBAR_PINNED_KEY, toolbar.pinned ? "1" : "0");
    set({ toolbar, toolbarSaveFailed: !saved });
  },
  /** 画面增强：记下来，所有会话马上按它重画 */
  setEnhance: (enhance: EnhanceLevel) => {
    if (enhance === state.enhance) return;
    saveLocal(ENHANCE_KEY, enhance);
    set({ enhance });
    for (const s of state.sessions.filter(isDesktop)) s.refreshLayout();
  },
  /** 画面里有光标时显不显示本机的光标：记下来，所有会话马上换指针 */
  setLocalCursor: (localCursor: boolean) => {
    if (localCursor === state.localCursor) return;
    saveLocal(LOCAL_CURSOR_KEY, localCursor ? "1" : "0");
    set({ localCursor });
    for (const s of state.sessions.filter(isDesktop)) s.refreshCursor();
  },
  /** 滚屏方式：记下来，下一次移动指针时生效 */
  setScrollStyle: (scrollStyle: ScrollStyle) => {
    if (scrollStyle === state.scrollStyle) return;
    saveLocal(SCROLL_STYLE_KEY, scrollStyle);
    set({ scrollStyle });
  },

  // ── 标签 ──

  /** 回到主页，键盘放到控制码的输入框里（标签栏的 +） */
  goHome: () => set({ view: "home", immersive: false, homeFocus: state.homeFocus + 1 }),
  patchDraft: (patch: Partial<Draft>) => set({ draft: { ...state.draft, ...patch } }),
  setDeviceConnection: (deviceConnection: DeviceConnection | null) => set({ deviceConnection }),
  /** 打开设置（`section`：直接到那一部分）。再打开一次是关掉 */
  openSettings: (section?: SettingsSection) => {
    if (state.view === "settings" && !section) return store.closeSettings();
    set({
      view: "settings",
      settingsFrom: state.view === "settings" ? state.settingsFrom : state.view,
      settingsSection: section ?? state.settingsSection,
      immersive: false,
    });
  },
  setSettingsSection: (settingsSection: SettingsSection) => set({ settingsSection }),
  /** 关掉设置：回到打开它之前的地方（那个会话已经关了的话回主页） */
  closeSettings: () => {
    if (state.view !== "settings") return;
    const back = state.settingsFrom;
    const ok = back === "grid" ? showGrid(state) : state.sessions.some((s) => s.id === back);
    set({ view: ok ? back : "home" });
  },
  /** 只有手动连接成功才清空输入。连续打开仅观看会话时不能自动切回控制。 */
  add: (s: Session, source: "manual" | "device" = "device") =>
    set({
      sessions: [...state.sessions, s],
      view: s.id,
      deviceConnection: null,
      draft: source === "device" ? state.draft : { ...emptyDraft(), lan: state.draft.lan, preset: state.draft.preset, resolution: state.draft.resolution,
        mode: isDesktop(s) && (s.initialMode === "viewOnly" || s.extension) ? s.initialMode : "desktop" },
    }),
  /** 关闭会话标签（断开连接）。和浏览器一样，关掉当前标签后显示右边的，没有就显示左边的 */
  remove: (id: string) => {
    const idx = state.sessions.findIndex((s) => s.id === id);
    if (idx < 0) return;
    const s = state.sessions[idx];
    s.dispose();
    const sessions = state.sessions.filter((x) => x.id !== id);
    let { view } = state;
    if (view === id || (view === "grid" && !sessions.some(isDesktop))) {
      view = sessions[idx]?.id ?? sessions[idx - 1]?.id ?? "home";
    }
    set({ sessions, view, immersive: view === state.view ? state.immersive : false });
  },
  /** 拖动标签：把会话移到第 `to` 个（只在会话之间排序） */
  move: (id: string, to: number) => {
    const from = state.sessions.findIndex((s) => s.id === id);
    if (from < 0 || from === to || to < 0 || to >= state.sessions.length) return;
    const sessions = [...state.sessions];
    const [s] = sessions.splice(from, 1);
    sessions.splice(to, 0, s);
    set({ sessions });
  },
  setDevices: (devices: SavedDevice[]) => set({ devices }),
  setConfirm: (confirm: Confirm) => set({ confirm }),
};

export function useStore<T>(select: (s: State) => T): T {
  return useSyncExternalStore(store.subscribe, () => select(state));
}

/** 会话显示的名字：在我的设备里起过名字就用它，否则用对方的设备名，都没有就是控制码 */
export function useSessionTitle(s: Session): string {
  const alias = useStore((st) => st.devices.find((d) => sameDevice(d, s))?.alias ?? null);
  const name = alias || s.hostName || fmtCode(s.code);
  return s.kind === "terminal" && s.number !== null ? `#${s.number} · ${name}` : name;
}

/** 订阅单个会话的变化 */
export function useSession(s: Session | undefined): number {
  const sub = useCallback(
    (fn: () => void) => {
      if (!s) return () => {};
      const off = s.subscribe(fn);
      return () => void off();
    },
    [s],
  );
  const get = useCallback(() => (s ? s.getVersion() : 0), [s]);
  return useSyncExternalStore(sub, get);
}
