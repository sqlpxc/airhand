// 连接后自动全屏：桌面版偏好初始化与触发条件判定（状态持久化由 Rust 端写入 config.toml）。

/** 读取桌面端启动脚本注入的自动全屏开关（未注入或非布尔 true 时默认关闭） */
export function initialAutoFullscreen(
  injected: unknown = (globalThis as { __AIRHAND_AUTO_FULLSCREEN__?: unknown }).__AIRHAND_AUTO_FULLSCREEN__,
): boolean {
  return injected === true;
}

export interface AutoFullscreenCheck {
  isDesktop: boolean;
  enabled: boolean;
  alreadyTriggered: boolean;
  isActiveView: boolean;
}

/** 仅桌面端、开启偏好、本次连接尚未触发且当前标签正显示该会话时自动进入全屏 */
export function shouldAutoFullscreen(check: AutoFullscreenCheck): boolean {
  return check.isDesktop && check.enabled && !check.alreadyTriggered && check.isActiveView;
}
