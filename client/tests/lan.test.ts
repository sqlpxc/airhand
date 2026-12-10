import assert from "node:assert/strict";
import { test } from "node:test";
import { isLanTarget, normalizeTarget, parseLanAddr, validLanPort } from "../src/lib/lan.ts";

test("LAN IP literals are normalized and get the default port when omitted", () => {
  for (const [input, expected] of [
    [" 192.168.1.10 ", "192.168.1.10:4434"],
    ["192.168.1.10:65535", "192.168.1.10:65535"],
    ["FD00:0000:0:0::0001", "[fd00::1]:4434"],
    ["[fd00::1]", "[fd00::1]:4434"],
    ["[fd00::1]:1", "[fd00::1]:1"],
    ["fd00::1:4434", "[fd00::1:4434]:4434"],
    ["[fe80::1%3]:4434", "[fe80::1%3]:4434"],
    ["::FFFF:c000:201", "[::ffff:192.0.2.1]:4434"],
  ]) {
    assert.equal(parseLanAddr(input), expected, input);
    assert.equal(parseLanAddr(expected), expected, "normalization is idempotent");
    assert.equal(isLanTarget(input), true);
  }
});

test("LAN targets reject hostnames, shorthand IPv4, invalid ports and malformed literals", () => {
  for (const invalid of [
    "", " ", "123456", "example.org", "lan.local:4434", "127.1", "127.000.0.1", "256.0.0.1",
    "192.168.1.10:0", "192.168.1.10:65536", "192.168.1.10: 4434", "[192.168.1.10]", "192.168.1.10/",
    "[::1]:0", "[::1]:65536", "[::1]:", "[::1", ":::", "[fe80::1%en0]:4434", "[fe80::1%4]",
  ]) {
    assert.equal(parseLanAddr(invalid), null, invalid);
    assert.equal(isLanTarget(invalid), false);
  }
  assert.equal(normalizeTarget("123456"), "123456");
  assert.equal(normalizeTarget("012345"), null);
  assert.equal(normalizeTarget("[::1]"), "[::1]:4434");
});

test("the listening port accepts only decimal integers in range", () => {
  assert.equal(validLanPort(" 4434 "), 4434);
  assert.equal(validLanPort(1), 1);
  assert.equal(validLanPort(65535), 65535);
  for (const invalid of ["", "0", 0, -1, "65536", 65536, "1e2", "0x10", "1.0", 1.25, Infinity, NaN]) {
    assert.equal(validLanPort(invalid), null, String(invalid));
  }
});
