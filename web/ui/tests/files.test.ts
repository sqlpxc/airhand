// 剪贴板里的文件（src/lib/files.ts）：粘贴键、内存里拼的 ZIP
import assert from "node:assert/strict";
import { test } from "node:test";
import { crc32, download, isPasteKey, LocalFiles, ZipWriter } from "../src/lib/files.ts";

test("选择保存位置期间断线：不再打开目标文件，也不使用新连接的同号会话", async (t) => {
  const grant = new AbortController();
  const host = globalThis as any;
  const previous = host.window;
  t.after(() => { if (previous === undefined) delete host.window; else host.window = previous; });
  let picks = 0;
  host.window = {
    async showSaveFilePicker() {
      picks++;
      grant.abort();
      return { createWritable() { assert.fail("expired picker opened a file"); } };
    },
  };
  const item = { path: ["same.txt"], kind: "file" as const, size: 1, mtime: null };
  assert.equal(await download({} as any, 3, 1, [item], grant.signal, () => {}), false);
  assert.equal(picks, 1);
});

test("下载中撤销：在旧连接关闭文件一次，不提交迟到的数据", async (t) => {
  const grant = new AbortController();
  const host = globalThis as any;
  const previous = host.window;
  t.after(() => { if (previous === undefined) delete host.window; else host.window = previous; });
  const calls: string[] = [];
  host.window = {
    async showSaveFilePicker() {
      return { createWritable: async () => ({
        write() { calls.push("write"); },
        close() { calls.push("commit"); },
        abort() { calls.push("abort"); },
      }) };
    },
  };
  const link = {
    async remoteRead() {
      grant.abort();
      calls.push("replacement");
      return new Uint8Array([1]);
    },
    remoteClose(sid: number) { calls.push(`close:${sid}`); },
  };
  const item = { path: ["same.txt"], kind: "file" as const, size: 1, mtime: null };
  assert.equal(await download(link as any, 3, 1, [item], grant.signal, () => {}), false);
  assert.deepEqual(calls, ["close:3", "replacement", "abort"]);
});

test("文件选择按本次粘贴保存快照，同名同大小同时间的文件也各自读取", async () => {
  const select = (text: string) => {
    const file = new File([text], "same.txt", { lastModified: 123 });
    return LocalFiles.fromDataTransfer({
      items: [{ kind: "file", getAsFile: () => file }],
    } as unknown as DataTransfer)!;
  };
  const a = select("first");
  const b = select("other");
  assert.deepEqual(a.items(), b.items());
  assert.equal(new TextDecoder().decode(await a.read(["same.txt"], 1, 3)), "irs");
  assert.equal(new TextDecoder().decode(await b.read(["same.txt"], 1, 3)), "the");
  await assert.rejects(a.read(["same.txt", "child"], 0, 1), (e) => e === "notFound");
  await assert.rejects(b.list(["same.txt"]), (e) => e === "notFound");
});

test("粘贴键：Ctrl+V、⌘V、Shift+Insert，别的组合不算", () => {
  const key = (code: string, mods: Partial<KeyboardEvent> = {}) =>
    ({ code, ctrlKey: false, metaKey: false, altKey: false, shiftKey: false, ...mods }) as KeyboardEvent;
  assert.ok(isPasteKey(key("KeyV", { ctrlKey: true })));
  assert.ok(isPasteKey(key("KeyV", { metaKey: true })));
  assert.ok(isPasteKey(key("Insert", { shiftKey: true })));
  assert.ok(!isPasteKey(key("KeyV")));
  for (const extra of [{ altKey: true }, { shiftKey: true }, { metaKey: true }]) {
    assert.ok(!isPasteKey(key("KeyV", { ctrlKey: true, ...extra })));
  }
  for (const extra of [{ altKey: true }, { ctrlKey: true }, { metaKey: true }]) {
    assert.ok(!isPasteKey(key("Insert", { shiftKey: true, ...extra })));
  }
  assert.ok(!isPasteKey(key("KeyC", { ctrlKey: true })));
});

test("CRC-32 和标准的一样", () => {
  const enc = new TextEncoder();
  assert.equal(crc32([enc.encode("123456789")]), 0xcbf43926);
  // 分成几段算的和整段一样
  assert.equal(crc32([enc.encode("1234"), enc.encode("56789")]), 0xcbf43926);
  assert.equal(crc32([]), 0);
});

test("ZIP：本地头、中央目录、结尾的偏移和个数对得上，名字是 UTF-8", async () => {
  const zip = new ZipWriter();
  zip.dir("文件夹");
  zip.file("文件夹/a.txt", [new TextEncoder().encode("hello")], Date.UTC(2024, 0, 2, 3, 4, 6));
  const bytes = new Uint8Array(await zip.finish().arrayBuffer());
  const dv = new DataView(bytes.buffer);
  assert.equal(dv.getUint32(0, true), 0x04034b50);
  // 第 11 位：UTF-8
  assert.equal(dv.getUint16(6, true) & 0x0800, 0x0800);
  const end = bytes.length - 22;
  assert.equal(dv.getUint32(end, true), 0x06054b50);
  assert.equal(dv.getUint16(end + 10, true), 2);
  const cdSize = dv.getUint32(end + 12, true);
  const cdOffset = dv.getUint32(end + 16, true);
  assert.equal(cdOffset + cdSize, end);
  assert.equal(dv.getUint32(cdOffset, true), 0x02014b50);
  // 第二个条目（文件）：中央目录里记着它的本地头在哪、CRC
  const nameLen = dv.getUint16(cdOffset + 28, true);
  const second = cdOffset + 46 + nameLen;
  assert.equal(dv.getUint32(second + 16, true), crc32([new TextEncoder().encode("hello")]));
  const local = dv.getUint32(second + 42, true);
  assert.equal(dv.getUint32(local, true), 0x04034b50);
  const n = dv.getUint16(local + 26, true);
  assert.equal(new TextDecoder().decode(bytes.subarray(local + 30, local + 30 + n)), "文件夹/a.txt");
  assert.equal(new TextDecoder().decode(bytes.subarray(local + 30 + n, local + 30 + n + 5)), "hello");
});
