/** 默认目标端口，与 airhand_proto::DEFAULT_LAN_PORT 一致。 */
export const DEFAULT_LAN_PORT = 4434;

export function validLanPort(value: string | number): number | null {
  if (typeof value === "string" && !/^\d+$/.test(value.trim())) return null;
  const port = Number(value);
  return Number.isInteger(port) && port >= 1 && port <= 65535 ? port : null;
}

function ipv4(input: string): boolean {
  const parts = input.split(".");
  return parts.length === 4 && parts.every((part) => /^(?:0|[1-9]\d{0,2})$/.test(part) && Number(part) <= 255);
}

function ipv6(input: string): string | null {
  if (!input.includes(":") || !/^[\da-f:.]+$/i.test(input)) return null;
  try {
    // 用 URL 解析方括号内的 IPv6 字面量，压缩零段并统一大小写。
    const host = new URL(`http://[${input}]/`).hostname.slice(1, -1);
    // Rust 将 IPv4 映射地址的末 32 位写成点分十进制。
    const mapped = /^::ffff:([\da-f]+):([\da-f]+)$/.exec(host);
    if (!mapped) return host;
    const high = parseInt(mapped[1], 16);
    const low = parseInt(mapped[2], 16);
    return `::ffff:${high >> 8}.${high & 255}.${low >> 8}.${low & 255}`;
  } catch {
    return null;
  }
}

/** 返回与 Rust 一致的 IP:端口。裸 IPv6 的末尾字段是地址的一部分，指定端口时用方括号。 */
export function parseLanAddr(value: string): string | null {
  const input = value.trim();
  const bracketed = /^\[([^\]]+)\](?::(\d+))?$/.exec(input);
  if (bracketed) {
    const port = bracketed[2] === undefined ? DEFAULT_LAN_PORT : validLanPort(bracketed[2]);
    const [ip, scope, ...extra] = bracketed[1].split("%");
    const host = ipv6(ip);
    const scopeId = scope === undefined ? 0 : Number(scope);
    if (!host || port === null || extra.length || (scope !== undefined && (
      bracketed[2] === undefined || !/^\d+$/.test(scope) || scopeId > 0xffff_ffff
    ))) return null;
    return `[${host}${scopeId ? `%${scopeId}` : ""}]:${port}`;
  }
  const v4 = /^([\d.]+)(?::(\d+))?$/.exec(input);
  if (v4 && ipv4(v4[1])) {
    const port = v4[2] === undefined ? DEFAULT_LAN_PORT : validLanPort(v4[2]);
    return port === null ? null : `${v4[1]}:${port}`;
  }
  const host = ipv6(input);
  return host === null ? null : `[${host}]:${DEFAULT_LAN_PORT}`;
}

export const isLanTarget = (target: string): boolean => parseLanAddr(target) !== null;

/** 中转设备用严格的六位数字做键，局域网设备用规范化地址做键。 */
export const normalizeTarget = (target: string): string | null =>
  /^[1-9]\d{5}$/.test(target) ? target : parseLanAddr(target);
