import assert from "node:assert/strict";
import { test } from "node:test";
import { availablePresets, matchPreset, presetForMode, presetSettings } from "../src/lib/presets.ts";
import {
  LAN_MAX_BITRATE_KBPS, MIN_BITRATE_KBPS, RELAY_MAX_BITRATE_KBPS,
  bitrateToSlider, clampBitrate, maxBitrateKbps, sliderToBitrate,
} from "../src/lib/quality.ts";

test("both logarithmic scales have exact endpoints and clamp out-of-range values", () => {
  assert.equal(maxBitrateKbps(false), RELAY_MAX_BITRATE_KBPS);
  assert.equal(maxBitrateKbps(true), LAN_MAX_BITRATE_KBPS);
  for (const max of [RELAY_MAX_BITRATE_KBPS, LAN_MAX_BITRATE_KBPS]) {
    assert.equal(bitrateToSlider(0, max), 0);
    assert.equal(bitrateToSlider(MIN_BITRATE_KBPS, max), 0);
    assert.equal(bitrateToSlider(max, max), 100);
    assert.equal(bitrateToSlider(Infinity, max), 100);
    assert.equal(sliderToBitrate(-1, max), MIN_BITRATE_KBPS);
    assert.equal(sliderToBitrate(0, max), MIN_BITRATE_KBPS);
    assert.equal(sliderToBitrate(100, max), max);
    assert.equal(sliderToBitrate(110, max), max);
    assert.equal(clampBitrate(max + 500_000, max), max);
    let previous = MIN_BITRATE_KBPS;
    for (let step = 0; step <= 100; step += 0.5) {
      const next = sliderToBitrate(step, max);
      assert.ok(next >= previous && next <= max, `slider at ${step}, maximum ${max}`);
      previous = next;
    }
  }
});

test("bitrate conversion round trips within the selected Mbps increments", () => {
  for (const max of [RELAY_MAX_BITRATE_KBPS, LAN_MAX_BITRATE_KBPS]) {
    for (const [input, expected] of [
      [554, 600], [1_064, 1_100], [9_931, 9_900], [10_530, 11_000], [99_600, 100_000],
      ...(max > RELAY_MAX_BITRATE_KBPS ? [[126_100, 125_000], [302_700, 305_000], [499_800, 500_000]] : []),
    ]) {
      assert.equal(sliderToBitrate(bitrateToSlider(input, max), max), expected, `${input} kbps at ${max}`);
    }
  }
});

test("the 150 Mbps preset belongs to LAN sessions and falls back to native in relay mode", () => {
  assert.deepEqual(availablePresets(false).map((p) => p.id), ["saver", "balanced", "smooth", "hd", "native"]);
  assert.equal(availablePresets(true).at(-1)?.id, "lan");
  const lan = presetSettings("lan", "h264", true);
  assert.deepEqual(lan, { fps: 60, bitrateKbps: 150_000, maxShort: 0, adaptive: true, codec: "h264" });
  assert.equal(matchPreset(lan, true), "lan");
  assert.equal(matchPreset(lan, false), null);
  assert.equal(presetForMode("lan", false), "native");
  assert.deepEqual(presetSettings("lan", "h264", false), presetSettings("native", "h264"));
});
