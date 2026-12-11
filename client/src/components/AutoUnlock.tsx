import { useEffect, useId, useRef, useState } from "react";
import type { Backend, Platform, UnlockResult } from "../lib/api";
import { useT, type MsgKey } from "../lib/i18n";
import { IconKey } from "./Icons";

export function AutoUnlock({ hostKey, platform, storage, result, onOpen }: {
  hostKey: string;
  platform: Platform | null;
  storage: NonNullable<Backend["autoUnlock"]>;
  result: UnlockResult | null;
  onOpen: () => void;
}) {
  const t = useT();
  const dialog = useRef<HTMLDialogElement>(null);
  const password = useRef<HTMLInputElement>(null);
  const id = useId();
  const [enabled, setEnabled] = useState<boolean | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<MsgKey | null>(null);
  const [shownResult, setShownResult] = useState(result);

  useEffect(() => {
    let current = true;
    void storage.stored(hostKey).then(
      (value) => { if (current) setEnabled(value); },
      () => { if (current) setError("autoUnlock.storageError"); },
    );
    return () => { current = false; };
  }, [hostKey, storage]);

  useEffect(() => setShownResult(result), [result]);
  const manualHint = platform === "windows" ? "autoUnlock.windowsManualRequired" : "autoUnlock.manualRequired";
  const issue = shownResult === "manualRequired" ? t(manualHint) : shownResult === "failed" ? t("autoUnlock.failed") : null;

  const open = () => {
    onOpen();
    dialog.current?.showModal();
    if (enabled === null && error) {
      setError(null);
      void storage.stored(hostKey).then(setEnabled, () => setError("autoUnlock.storageError"));
    }
  };

  const configure = async (action: "save" | "remove") => {
    if (busy || enabled === null) return;
    setError(null);
    const value = password.current?.value ?? "";
    if (action === "save" && (value.length === 0 || new TextEncoder().encode(value).length > 1024)) {
      setError("autoUnlock.invalidPassword");
      return;
    }
    if (password.current) password.current.value = "";
    setBusy(true);
    try {
      if (action === "save") await storage.save({ key: hostKey, password: value });
      else await storage.remove(hostKey);
      setEnabled(action === "save");
      setShownResult(null);
      dialog.current?.close();
    } catch {
      setError("autoUnlock.storageError");
    } finally {
      setBusy(false);
    }
  };

  const title = t(enabled ? "autoUnlock.on" : "autoUnlock.title");
  return (
    <>
      <button
        type="button"
        className={`tb-btn icon ${enabled ? "on" : ""} ${issue ? "unlock-warning" : ""}`}
        aria-label={title}
        aria-haspopup="dialog"
        title={issue ?? title}
        onClick={open}
      >
        <IconKey size={17} />
      </button>
      <dialog
        ref={dialog}
        className="dialog"
        aria-labelledby={`${id}-title`}
        data-tauri-drag-region="false"
        onCancel={(e) => { if (busy) e.preventDefault(); }}
        onClose={() => { if (password.current) password.current.value = ""; }}
      >
        <h1 id={`${id}-title`} className="dialog-title">{t("autoUnlock.title")}</h1>
        <p className="dialog-body">{t("autoUnlock.hint")}</p>
        <form onSubmit={(e) => { e.preventDefault(); void configure("save"); }}>
          <div className="field unlock-field">
            <label htmlFor={id} className="field-label">{t("autoUnlock.password")}</label>
            <input
              ref={password}
              id={id}
              type="password"
              className="text-input"
              autoComplete="off"
              autoCapitalize="off"
              required
              disabled={busy || enabled === null}
              onCopy={(e) => e.preventDefault()}
              onCut={(e) => e.preventDefault()}
            />
            {(error || issue) && <p role="status" className="field-error">{error ? t(error) : issue}</p>}
          </div>
          <div className="dialog-actions unlock-actions">
            {enabled && (
              <button type="button" className="ghost-btn" disabled={busy} onClick={() => void configure("remove")}>
                {t("autoUnlock.disable")}
              </button>
            )}
            <button type="button" className="ghost-btn" disabled={busy} onClick={() => dialog.current?.close()}>
              {t("confirm.cancel")}
            </button>
            <button type="submit" className="primary-btn" disabled={busy || enabled === null}>
              {t(enabled ? "autoUnlock.update" : "autoUnlock.save")}
            </button>
          </div>
        </form>
      </dialog>
    </>
  );
}
