// 远程终端里的文字处理（见 terminal.ts）：不依赖 xterm，单独测试。

/**
 * 在 `at` 附近切开一段文字的位置：不把一个字符的代理对拆开（拆开的半个 JSON 里是孤立的代理，Rust 那边解不了，
 * 整条输入就丢了）。`at` 超过长度时是整段
 */
export function cut(s: string, at: number): number {
  if (at >= s.length) return s.length;
  if (at <= 0) return 0;
  const c = s.charCodeAt(at - 1);
  return c >= 0xd800 && c <= 0xdbff ? at - 1 : at;
}

/** 把一段输入按最多 `max` 个 UTF-16 单元切成几条（不拆开代理对） */
export function chunks(s: string, max: number): string[] {
  const out: string[] = [];
  for (let i = 0; i < s.length; ) {
    let end = cut(s, i + max);
    // `max` 是 1、又正好碰到代理对：至少整个字符一起发
    if (end <= i) end = Math.min(s.length, i + 2);
    out.push(s.slice(i, end));
    i = end;
  }
  return out;
}
