// 主页上的设备编号：输入时允许不完整的值，提交时才检查长度。配对码可以 0 开头。
export const codeDigits = (text: string) => text.normalize("NFKC").replace(/\D/g, "");
export const validControlCode = (code: string) => /^[1-9]\d{5}$/.test(code);
export const validPairing = (pairing: string) => /^\d{6}$/.test(pairing);

/** 粘贴整个编号时替换旧值；短片段沿用普通输入框的选区语义。不把多余数字截成另一台设备的编号。 */
export function pasteCodes(text: string, code: string, start: number, end: number) {
  const digits = codeDigits(text);
  if (digits.length === 12) return { code: digits.slice(0, 6), pairing: digits.slice(6) };
  if (digits.length === 6) return { code: digits, pairing: "" };
  const next = code.slice(0, start) + digits + code.slice(end);
  if (!digits || next.length > 6) return null;
  return { code: next, pairing: "" };
}

export function requestsPairing(kind?: string) {
  return kind === "pairingRequired" || kind === "pairingFailed" || kind === "pairingUnavailable" || kind === "hostKeyChanged";
}
