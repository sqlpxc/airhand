export const MIN_BITRATE_KBPS = 500;
export const RELAY_MAX_BITRATE_KBPS = 100_000;
export const LAN_MAX_BITRATE_KBPS = 500_000;

export const maxBitrateKbps = (lan: boolean): number => lan ? LAN_MAX_BITRATE_KBPS : RELAY_MAX_BITRATE_KBPS;

export const clampBitrate = (kbps: number, maxKbps: number): number =>
  kbps >= MIN_BITRATE_KBPS ? Math.min(maxKbps, kbps) : MIN_BITRATE_KBPS;

/** 滑块位置为 0 到 100，低码率有更多可调空间。 */
export function bitrateToSlider(kbps: number, maxKbps: number): number {
  const bounded = clampBitrate(kbps, maxKbps);
  return (Math.log(bounded / MIN_BITRATE_KBPS) / Math.log(maxKbps / MIN_BITRATE_KBPS)) * 100;
}

export function sliderToBitrate(value: number, maxKbps: number): number {
  if (!(value > 0)) return MIN_BITRATE_KBPS;
  if (value >= 100) return maxKbps;
  const kbps = MIN_BITRATE_KBPS * (maxKbps / MIN_BITRATE_KBPS) ** (value / 100);
  const step = kbps >= 100_000 ? 5_000 : kbps >= 10_000 ? 1_000 : 100;
  return clampBitrate(Math.round(kbps / step) * step, maxKbps);
}
