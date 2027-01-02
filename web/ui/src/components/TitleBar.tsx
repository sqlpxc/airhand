// 主页和总览标签固定，会话标签支持切换、拖动排序和中键关闭。
import { useEffect, type PointerEvent as ReactPointerEvent } from "react";
import { closeTab, fmtCode } from "../lib/actions";
import { LAN_SERVER } from "../lib/devices";
import { useT } from "../lib/i18n";
import { sessionStateText } from "../lib/messages";
import {
  isDesktop,
  serverStatus,
  showGrid,
  store,
  useSession,
  useSessionTitle,
  useStore,
  type Session,
} from "../lib/store";
import {
  IconCamera,
  IconClose,
  IconEye,
  IconGrid,
  IconMic,
  IconPlus,
  IconMonitor,
  IconSettings,
  IconTerminal,
  IconAppWindow,
  IconExtension,
  IconWarn,
} from "./Icons";
import { useGlassNav } from "./LiquidGlass";
import { Logo } from "./Logo";

export function TitleBar() {
  return (
    <header className="titlebar">
      <TabStrip />
      <div className="title-actions">
        <ServerIndicator />
        <SettingsButton />
      </div>
    </header>
  );
}

// ───────────────────────── 标签 ─────────────────────────

/** 拖动多远才算拖动（不然就只是点一下） */
const DRAG_THRESHOLD = 4;

function TabStrip() {
  const t = useT();
  const sessions = useStore((s) => s.sessions);
  const view = useStore((s) => s.view);
  const grid = useStore(showGrid);
  const newTip = t("connect.title");
  const strip = useGlassNav(view);

  // 标签放不下时可以用滚轮横向滚动；切换后把当前标签滚到看得见的地方
  useEffect(() => {
    const el = strip.current!;
    const wheel = (e: WheelEvent) => {
      if (el.scrollWidth <= el.clientWidth || Math.abs(e.deltaX) > Math.abs(e.deltaY)) return;
      e.preventDefault();
      el.scrollLeft += e.deltaY;
    };
    el.addEventListener("wheel", wheel, { passive: false });
    return () => el.removeEventListener("wheel", wheel);
  }, []);
  useEffect(() => {
    strip.current?.querySelector(".tab.active")?.scrollIntoView({ block: "nearest", inline: "nearest" });
  }, [view, sessions.length]);

  /** 按下会话标签：切过去，按住拖动就排序 */
  const press = (e: ReactPointerEvent<HTMLElement>, id: string) => {
    if (e.button !== 0) return;
    store.setView(id);
    const el = e.currentTarget;
    let startX = e.clientX;
    let dragging = false;
    const move = (ev: PointerEvent) => {
      if (!el.isConnected) return up();
      let dx = ev.clientX - startX;
      if (!dragging) {
        if (Math.abs(dx) < DRAG_THRESHOLD) return;
        dragging = true;
        el.classList.add("dragging");
      }
      // 越过相邻标签的一半就交换位置。offsetLeft 不受 transform 影响，是标签本来的位置
      const tabs = [...el.parentElement!.querySelectorAll<HTMLElement>(".tab[data-session]")];
      const i = tabs.indexOf(el);
      const next = tabs[i + 1];
      const prev = tabs[i - 1];
      if (next) {
        const shift = next.offsetLeft + next.offsetWidth - (el.offsetLeft + el.offsetWidth);
        if (dx > shift / 2) {
          store.move(id, i + 1);
          startX += shift;
          dx -= shift;
        }
      }
      if (prev) {
        const shift = el.offsetLeft - prev.offsetLeft;
        if (dx < -shift / 2) {
          store.move(id, i - 1);
          startX -= shift;
          dx += shift;
        }
      }
      // 不拖出标签栏
      const first = tabs[0];
      const last = tabs[tabs.length - 1];
      const min = first.offsetLeft - el.offsetLeft;
      const max = last.offsetLeft + last.offsetWidth - (el.offsetLeft + el.offsetWidth);
      el.style.transform = `translateX(${Math.max(min, Math.min(max, dx))}px)`;
    };
    const up = () => {
      window.removeEventListener("pointermove", move);
      window.removeEventListener("pointerup", up);
      window.removeEventListener("pointercancel", up);
      el.style.transform = "";
      el.classList.remove("dragging");
    };
    window.addEventListener("pointermove", move);
    window.addEventListener("pointerup", up);
    window.addEventListener("pointercancel", up);
  };

  return (
    <nav className="tabstrip" ref={strip} aria-label={t("tabs.label")}>
      <span className="brand" title={`Airhand · ${t("tabs.web")}`}>
        <Logo size={24} />
      </span>
      <button
        type="button"
        aria-current={view === "home" ? "page" : undefined}
        className={`tab home-tab ${view === "home" ? "active" : ""}`}
        title={t("tabs.home")}
        onMouseDown={keepFocus}
        onClick={store.goHome}
      >
        <span className="tab-title">{t("tabs.home")}</span>
      </button>
      {grid && (
        <button
          type="button"
          aria-current={view === "grid" ? "page" : undefined}
          aria-label={`${t("tabs.grid")} ${sessions.filter(isDesktop).length}`}
          className={`tab pinned ${view === "grid" ? "active" : ""}`}
          title={t("tabs.grid")}
          onMouseDown={keepFocus}
          onClick={() => store.setView("grid")}
        >
          <IconGrid size={17} />
          <span className="tab-count">{sessions.filter(isDesktop).length}</span>
        </button>
      )}
      {sessions.length > 0 && <span className="tab-divider" aria-hidden />}
      {sessions.map((s) => (
        <SessionTab key={s.id} s={s} active={view === s.id} onPress={press} />
      ))}
      {sessions.length > 0 && (
        <button type="button" className="tab-add" title={newTip} aria-label={newTip} onMouseDown={keepFocus} onClick={store.goHome}>
          <IconPlus size={18} />
        </button>
      )}
    </nav>
  );
}

const BUSY = new Set(["connecting", "reconnecting"]);

function SessionTab({
  s,
  active,
  onPress,
}: {
  s: Session;
  active: boolean;
  onPress: (e: ReactPointerEvent<HTMLElement>, id: string) => void;
}) {
  const t = useT();
  useSession(s);
  const name = useSessionTitle(s);
  const terminal = s.kind === "terminal";
  const app = !terminal && s.application;
  const tabName = app ? s.appWindow?.title ?? t("connect.application") : name;
  const mode = t(terminal ? "terminal.label" : `connect.${s.mode}`);
  const mic = !terminal && s.micEnabled;
  const camera = !terminal && s.cameraEnabled;
  const label = [app && s.appWindow && tabName, name, mode, fmtCode(s.code),
    mic && t("session.micSharing"), camera && t("camera.sharing")].filter(Boolean).join(" · ");
  const closeTitle = t(terminal ? "terminal.disconnect" : "session.disconnect");
  return (
    <div
      data-session={s.id}
      className={`tab ${active ? "active" : ""} ${s.state} ${terminal ? "terminal" : ""}`}
      title={`${label}\n${sessionStateText(s)}`}
      onPointerDown={(e) => onPress(e, s.id)}
      onMouseDown={keepFocus}
      onAuxClick={(e) => {
        // 中键点标签 = 关闭（并且不出现中键自动滚动）
        if (e.button === 1) closeTab(s.id);
      }}
    >
      <button
        type="button"
        className="tab-select"
        aria-label={label}
        aria-current={active ? "page" : undefined}
        onClick={(e) => { if (e.detail === 0) store.setView(s.id); }}
      >
        <span className={mic || camera ? "tab-forwarding" : "tab-icon"}>
          {mic || camera ? (
            <>
              {mic && <IconMic size={16} />}
              {camera && <IconCamera size={16} />}
            </>
          ) : BUSY.has(s.state) ? (
            <span className="spinner tiny" />
          ) : s.state === "closed" ? (
            <IconWarn size={14} className="tab-warn" />
          ) : terminal ? (
            // 终端标签：用终端的图标，和同一台电脑的桌面标签区分开
            <IconTerminal size={18} className={`tab-term ${s.state}`} />
          ) : app ? (
            <IconAppWindow size={18} className={`tab-term ${s.state}`} />
          ) : s.extension ? (
            <IconExtension size={18} className={`tab-term ${s.state}`} />
          ) : s.viewOnly ? (
            <IconEye size={18} className={`tab-term ${s.state}`} />
          ) : (
            <IconMonitor size={18} className={`tab-term ${s.state}`} />
          )}
        </span>
        <span className="tab-title">{tabName}</span>
      </button>
      <button
        type="button"
        className="tab-close"
        title={closeTitle}
        aria-label={`${closeTitle} ${label}`}
        // 不要触发标签的切换和拖动
        onPointerDown={(e) => e.stopPropagation()}
        onMouseDown={keepFocus}
        onClick={() => closeTab(s.id)}
      >
        <IconClose size={14} />
      </button>
    </div>
  );
}

/**
 * 按下标签栏里的东西时不要改变焦点。标签在 pointerdown 时就切换了，新页面会把焦点放到远程画面 / 控制码输入框，
 * 之后 mousedown 的默认行为又会把焦点移走（移到 body），按键就到不了远程电脑了
 */
const keepFocus = (e: React.MouseEvent) => e.preventDefault();

// ───────────────────────── 右侧 ─────────────────────────

/** 始终同时显示指示灯和连接状态，点击直达服务器设置。 */
function ServerIndicator() {
  const t = useT();
  const relay = useStore((s) => s.relay);
  const status = serverStatus(relay);
  const lanOnly = relay.server === LAN_SERVER;
  const mode = lanOnly ? t("lan.short") : relay.lanTargets.length > 0 ? t("lan.relay") : null;
  const label = lanOnly ? `${t("lan.title")} · ${t(`server.short.${status}`)}`
    : `${t("server.title")} · ${t(`server.${relay.status.state}`)} · ${relay.server}`;
  return (
    <button
      className={`pill-btn server ${status} ${relay.status.state === "connecting" ? "trying" : ""}`}
      title={label}
      aria-label={label}
      onMouseDown={keepFocus}
      onClick={() => store.openSettings("server")}
    >
      <span className="dot" />
      <span className="pill-text">{mode && `${mode} · `}{t(`server.short.${status}`)}</span>
    </button>
  );
}

function SettingsButton() {
  const t = useT();
  const on = useStore((s) => s.view === "settings");
  const title = t("settings.title");
  return (
    <button
      className={`title-btn ${on ? "on" : ""}`}
      title={title}
      aria-label={title}
      aria-pressed={on}
      onMouseDown={keepFocus}
      onClick={() => store.openSettings()}
    >
      <IconSettings size={18} />
    </button>
  );
}
