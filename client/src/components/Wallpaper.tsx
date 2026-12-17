import { createContext, useContext, useEffect, useRef, useState, type ReactNode } from "react";
import { useT } from "../lib/i18n";
import { localImage } from "../lib/local-image";
import { IconCheck, IconImage } from "./Icons";
import { GlassOptics } from "./LiquidGlass";
import smoke from "./smoke.webp";

const presets = ["smoke", "aurora", "iris"] as const;
type Preset = typeof presets[number];
type Scene = Preset | Blob;

// 只保留当前背景，选回内置背景或重置即覆盖照片。与被控端的防窥图片、设备记录无关。
async function wallpaperDB(next?: Scene): Promise<Scene> {
  const db = await new Promise<IDBDatabase>((resolve, reject) => {
    const request = indexedDB.open("airhand.appearance", 1);
    request.onupgradeneeded = () => request.result.createObjectStore("wallpaper");
    request.onsuccess = () => resolve(request.result);
    request.onerror = () => reject(request.error);
  });
  try {
    return await new Promise<Scene>((resolve, reject) => {
      const tx = db.transaction("wallpaper", next ? "readwrite" : "readonly");
      const store = tx.objectStore("wallpaper");
      const request = next ? store.put(next, "active") : store.get("active");
      tx.onabort = () => reject(tx.error);
      tx.oncomplete = () => {
        const value = next ?? request.result;
        const isImage = value instanceof Blob && (value.type === "image/webp" || value.type === "image/png");
        resolve(isImage || presets.includes(value) ? value : "smoke");
      };
    });
  } finally {
    db.close();
  }
}

function useWallpaper() {
  const [scene, setScene] = useState<Preset | { url: string }>("smoke");
  const [busy, setBusy] = useState(true);
  const [error, setError] = useState<"wallpaper.invalid" | "wallpaper.temporary" | null>(null);
  const display = (value: Scene) => setScene(typeof value === "string" ? value : { url: URL.createObjectURL(value) });
  useEffect(() => {
    let live = true;
    void wallpaperDB().then((value) => {
      if (live) display(value);
    }, () => {
      // 私密浏览可能禁用 IndexedDB，仍允许在当前窗口预览。
    }).finally(() => { if (live) setBusy(false); });
    return () => { live = false; };
  }, []);
  useEffect(() => {
    if (typeof scene !== "string") return () => URL.revokeObjectURL(scene.url);
  }, [scene]);
  const choose = async (choice: Preset | File) => {
    if (busy) return;
    setError(null);
    setBusy(true);
    try {
      const next = typeof choice === "string" ? choice : await localImage(choice, "image/webp");
      display(next);
      await wallpaperDB(next).catch(() => setError("wallpaper.temporary"));
    } catch {
      setError("wallpaper.invalid");
    } finally {
      setBusy(false);
    }
  };
  const current = typeof scene === "string" ? scene : "photo";
  return { current, photo: typeof scene === "string" ? "" : scene.url, busy, error, choose };
}

const Appearance = createContext<ReturnType<typeof useWallpaper> | null>(null);

export function WallpaperProvider({ visible, children }: { visible: boolean; children: ReactNode }) {
  const value = useWallpaper();
  const { current, photo } = value;
  const src = current === "photo" ? photo : smoke;
  return (
    <Appearance.Provider value={value}>
      {visible && <GlassOptics />}
      {visible && src && (
        <div className={`wallpaper ${current}`} key={current + src} aria-hidden>
          <img className={`scene ${current}`} src={src} alt="" draggable={false} fetchPriority="high" />
        </div>
      )}
      {children}
    </Appearance.Provider>
  );
}

export function WallpaperPicker() {
  const t = useT();
  const picker = useRef<HTMLInputElement>(null);
  const { current, photo, busy, choose, error } = useContext(Appearance)!;
  const custom = current === "photo";
  return (
    <div className="row stack wallpaper-picker" aria-busy={busy}>
      <div className="field-label">
        <span className="row-title" id="wallpaper-label">{t("wallpaper.title")}</span>
        {current !== "smoke" && (
          <button className="text-btn" disabled={busy} onClick={() => void choose("smoke")}>{t("wallpaper.reset")}</button>
        )}
      </div>
      <div className="swatches" role="group" aria-labelledby="wallpaper-label">
        {presets.map((id) => (
          <button key={id} className="swatch" disabled={busy} aria-pressed={current === id} onClick={() => void choose(id)}>
            <img className={`scene ${id}`} src={smoke} alt="" />
            <span>{t(`wallpaper.${id}`)}</span>
            {current === id && <IconCheck size={18} />}
          </button>
        ))}
        <button className="swatch upload" disabled={busy} aria-pressed={custom} onClick={() => picker.current?.click()}>
          {custom && photo ? <img className="scene photo" src={photo} alt="" /> : <IconImage size={22} />}
          <span>{t(custom ? "wallpaper.replace" : "wallpaper.photo")}</span>
          {custom && <IconCheck size={18} />}
        </button>
        <input ref={picker} hidden disabled={busy} type="file" accept="image/png,image/jpeg,image/webp" onChange={(e) => {
          const file = e.currentTarget.files?.[0];
          e.currentTarget.value = "";
          if (file) void choose(file);
        }} />
      </div>
      <p className={error ? "field-error" : "row-desc"} role="status">{t(error ?? "wallpaper.hint")}</p>
    </div>
  );
}
