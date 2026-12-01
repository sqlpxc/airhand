// 中转服务器设置的检查（桌面版的控制台里改服务器地址和证书指纹，见 AppMenu.tsx 的 ServerForm）。
// 规则和 Rust 端的 config::ServerChoice::new、Android 设置里的 validServer 相同：Rust 端会再检查一遍。

/** 主机名里不能有的：空白和控制字符 */
const BAD_HOST_CHAR = /[\s\u0000-\u001f\u007f-\u009f]/;

/** 服务器地址 host:port：端口 1~65535，主机名里不能有空白，IPv6 地址写在方括号里（[2001:db8::1]:4433） */
export function validServer(value: string): boolean {
  const s = value.trim();
  const i = s.lastIndexOf(":");
  if (i <= 0) return false;
  const host = s.slice(0, i);
  const port = s.slice(i + 1);
  if (!/^\d+$/.test(port)) return false;
  const n = Number(port);
  if (n < 1 || n > 65535) return false;
  if (BAD_HOST_CHAR.test(host)) return false;
  const bracketed = host.startsWith("[");
  return bracketed === host.endsWith("]") && (bracketed || !host.includes(":"));
}

/**
 * 证书指纹：64 位十六进制，可以用 `:` 和空白分隔，大小写都行。返回整理后的（64 位小写，没有分隔符，
 * 和服务器日志里打印的一样）；空的是 ""（不固定指纹）；写得不对是 null
 */
export function normalizeFingerprint(value: string): string | null {
  if (/[^0-9a-fA-F:\s]/.test(value)) return null;
  const hex = value.replace(/[:\s]/g, "").toLowerCase();
  return hex.length === 0 || hex.length === 64 ? hex : null;
}
