//! 按已配对设备记住会话窗口关闭时的几何（位置 + 大小 + 最大化状态）。
use std::collections::BTreeMap;

use gpui_kit::App;
use serde::{Deserialize, Serialize};

/// 会话窗口关闭时的几何：普通（非全屏）状态的位置与大小，外加最大化标志。
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WindowGeometry {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub maximized: bool,
}

impl WindowGeometry {
    /// 有限浮点 + 与主窗口一致的尺寸边界；非有限值还会让 serde_json 序列化失败。
    pub fn valid(&self) -> bool {
        self.x.is_finite()
            && self.y.is_finite()
            && self.width.is_finite()
            && self.height.is_finite()
            && (850.0..=16384.0).contains(&self.width)
            && (540.0..=16384.0).contains(&self.height)
    }

    /// 保存的位置是否与当前任一显示器相交；显示器被拔掉时由调用方回退居中。
    pub fn on_screen(&self, cx: &App) -> bool {
        let (x0, y0) = (self.x, self.y);
        let (x1, y1) = (self.x + self.width, self.y + self.height);
        cx.displays().into_iter().any(|display| {
            let bounds = display.bounds();
            let (dx0, dy0) = (f32::from(bounds.origin.x), f32::from(bounds.origin.y));
            let dx1 = dx0 + f32::from(bounds.size.width);
            let dy1 = dy0 + f32::from(bounds.size.height);
            // 半开区间相交判定，各平台显示器坐标系（含负坐标副屏）通用。
            x0 < dx1 && x1 > dx0 && y0 < dy1 && y1 > dy0
        })
    }
}

/// 按设备记住的会话窗口几何集合。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Geometries {
    // 以已认证主机公钥身份为键，绝不用可复用的连接码（与 Keymaps 同一安全约定）。
    pub devices: BTreeMap<String, WindowGeometry>,
}

impl Geometries {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.devices.len() > 128
            || self
                .devices
                .keys()
                .any(|k| k.len() != 64 || !k.bytes().all(|c| c.is_ascii_hexdigit()))
        {
            return Err("invalid or full window geometry list.");
        }
        if self.devices.values().any(|g| !g.valid()) {
            return Err("invalid window geometry.");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn geometry() -> WindowGeometry {
        WindowGeometry {
            x: 100.,
            y: 50.,
            width: 1280.,
            height: 800.,
            maximized: false,
        }
    }

    #[test]
    fn rejects_non_finite_and_out_of_range_geometry() {
        // NaN/Inf 会让 serde_json 序列化失败，必须在写入前挡掉。
        assert!(geometry().valid());
        let mut nan = geometry();
        nan.x = f32::NAN;
        assert!(!nan.valid());
        let mut tiny = geometry();
        tiny.width = 800.;
        assert!(!tiny.valid());
    }

    #[test]
    fn rejects_forged_or_oversized_device_keys() {
        let mut maps = Geometries::default();
        // 短键（如可复用的连接码）必须被拒绝，只认 64 位十六进制主机公钥。
        maps.devices.insert("code".into(), geometry());
        assert!(maps.validate().is_err());
        maps.devices.clear();
        maps.devices.insert("a".repeat(64), geometry());
        assert!(maps.validate().is_ok());
    }
}
