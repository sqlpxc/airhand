// Virtual-display selection: resolution and refresh rate are independent choices.
// Controller values are detected from the Windows native display mode when available.
import type { ControllerDisplay, PrivacyScreen } from "./api";

export interface PrivacyResolution {
  id: string;
  width: number;
  height: number;
  label: string;
}

export const PRIVACY_RESOLUTIONS: PrivacyResolution[] = [
  { id: "1280x720", width: 1280, height: 720, label: "1280 × 720" },
  { id: "1920x1080", width: 1920, height: 1080, label: "1920 × 1080" },
  { id: "2560x1440", width: 2560, height: 1440, label: "2560 × 1440" },
  { id: "3440x1440", width: 3440, height: 1440, label: "3440 × 1440" },
  { id: "3840x2160", width: 3840, height: 2160, label: "3840 × 2160" },
];

export const PRIVACY_REFRESH_RATES = [30, 50, 60, 75, 90, 100, 120, 144, 165, 240] as const;

export type PrivacyResolutionChoice = "controller" | string;
export type PrivacyRefreshChoice = "controller" | string;

export interface PrivacySelection {
  resolution: PrivacyResolutionChoice;
  refresh: PrivacyRefreshChoice;
}

const RESOLUTION_KEY = "airhand.privacyResolution";
const REFRESH_KEY = "airhand.privacyRefresh";
const LEGACY_KEY = "airhand.privacyScreen";

function validResolution(value: string): boolean {
  return value === "controller" || PRIVACY_RESOLUTIONS.some((p) => p.id === value);
}

function validRefresh(value: string): boolean {
  return value === "controller" || PRIVACY_REFRESH_RATES.some((hz) => String(hz) === value);
}

export function sanitizePrivacyScreen(screen: PrivacyScreen | null | undefined): PrivacyScreen | null {
  if (!screen) return null;
  const width = Math.round(screen.width);
  const height = Math.round(screen.height);
  const hz = Math.round(screen.hz);
  if (width < 320 || width > 16384 || height < 200 || height > 16384 || hz < 24 || hz > 240) {
    return null;
  }
  return { width, height, hz };
}

export function loadPrivacySelection(): PrivacySelection {
  try {
    const resolution = globalThis.localStorage?.getItem(RESOLUTION_KEY);
    const refresh = globalThis.localStorage?.getItem(REFRESH_KEY);
    if (resolution && refresh && validResolution(resolution) && validRefresh(refresh)) {
      return { resolution, refresh };
    }
    // Migrate a -3 combination (for example 2560x1440@120) when possible.
    const legacy = globalThis.localStorage?.getItem(LEGACY_KEY);
    if (legacy && legacy.includes("@")) {
      const [size, hz] = legacy.split("@", 2);
      if (validResolution(size) && validRefresh(hz)) return { resolution: size, refresh: hz };
    }
  } catch {
    // Storage disabled: use the controller defaults for this run.
  }
  return { resolution: "controller", refresh: "controller" };
}

export function savePrivacySelection(selection: PrivacySelection) {
  try {
    globalThis.localStorage?.setItem(RESOLUTION_KEY, selection.resolution);
    globalThis.localStorage?.setItem(REFRESH_KEY, selection.refresh);
    globalThis.localStorage?.removeItem(LEGACY_KEY);
  } catch {
    // Keep the selection for this run only.
  }
}

export function privacyScreenForSelection(
  selection: PrivacySelection,
  controller: PrivacyScreen | null,
): PrivacyScreen | null {
  const resolution = selection.resolution === "controller"
    ? controller
    : PRIVACY_RESOLUTIONS.find((p) => p.id === selection.resolution);
  const hz = selection.refresh === "controller"
    ? controller?.hz
    : Number(selection.refresh);
  if (!resolution || !hz) return null;
  return sanitizePrivacyScreen({
    width: resolution.width,
    height: resolution.height,
    hz,
  });
}

/** Current controller physical size; refresh is initially 60 until native detection finishes. */
export function controllerResolution(): PrivacyScreen {
  const view = globalThis.screen;
  const dpr = Number(globalThis.devicePixelRatio) || 1;
  const width = Math.round((view?.width || 1920) * dpr);
  const height = Math.round((view?.height || 1080) * dpr);
  return sanitizePrivacyScreen({ width, height, hz: 60 }) ?? { width: 1920, height: 1080, hz: 60 };
}

function snapRefreshRate(raw: number): number {
  const common = [24, 25, 30, 48, 50, 60, 72, 75, 90, 100, 120, 144, 165, 180, 240];
  const nearest = common.reduce((best, v) => Math.abs(v - raw) < Math.abs(best - raw) ? v : best, common[0]);
  if (Math.abs(nearest - raw) <= 3) return nearest;
  return Math.max(24, Math.min(240, Math.round(raw)));
}

export async function detectRefreshRate(): Promise<number> {
  const raf = globalThis.requestAnimationFrame;
  if (!raf || globalThis.document?.visibilityState === "hidden") return 60;
  const samples: number[] = [];
  let previous = performance.now();
  const started = previous;
  for (let i = 0; i < 40 && performance.now() - started < 800; i++) {
    await new Promise<void>((resolve) => raf(() => resolve()));
    const now = performance.now();
    const delta = now - previous;
    previous = now;
    if (i >= 4 && delta >= 2 && delta <= 100) samples.push(delta);
  }
  if (samples.length < 6) return 60;
  samples.sort((a, b) => a - b);
  const median = samples[Math.floor(samples.length / 2)];
  return snapRefreshRate(1000 / median);
}

export function pickControllerDisplay(
  displays: readonly ControllerDisplay[] | null | undefined,
  fallback: PrivacyScreen,
): PrivacyScreen | null {
  if (!displays?.length) return null;
  const exact = displays.find((d) => d.width === fallback.width && d.height === fallback.height);
  const chosen = exact ?? displays.find((d) => d.primary) ?? displays[0];
  return sanitizePrivacyScreen(chosen);
}

export async function detectControllerScreen(
  nativeDisplays?: readonly ControllerDisplay[] | null,
): Promise<PrivacyScreen> {
  const base = controllerResolution();
  const native = pickControllerDisplay(nativeDisplays, base);
  if (native) return native;
  return { ...base, hz: await detectRefreshRate() };
}

// 独立虚拟屏幕沿用同一份选择逻辑；保留旧导出名，避免已有调用和测试失效。
export const VIRTUAL_SCREEN_RESOLUTIONS = PRIVACY_RESOLUTIONS;
export const VIRTUAL_SCREEN_REFRESH_RATES = PRIVACY_REFRESH_RATES;
export type VirtualScreenSelection = PrivacySelection;
export type VirtualScreenResolutionChoice = PrivacyResolutionChoice;
export type VirtualScreenRefreshChoice = PrivacyRefreshChoice;
export const loadVirtualScreenSelection = loadPrivacySelection;
export const saveVirtualScreenSelection = savePrivacySelection;
export const virtualScreenForSelection = privacyScreenForSelection;
