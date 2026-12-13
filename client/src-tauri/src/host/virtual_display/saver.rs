//! Windows 隐私屏保。只在被控端选方式、选图片；各控制端仍共用原来的防窥开关。
//! 托盘以登录用户的身份读图片，服务只接受有大小限制的静态 PNG，不以 SYSTEM 身份打开托盘给的路径。

mod cover;

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use airhand_proto::files::MAX_CLIPBOARD_PNG;
use anyhow::{Context, Result, ensure};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};
use tracing::warn;

use super::{HUB, block::Blocker, manager, publish};
use crate::host::{desktop, power};
use crate::status::{PrivacySettings, StatusHub};
use crate::{clipboard, config};

/// 更早的系统会把 WDA_EXCLUDEFROMCAPTURE 当成 WDA_MONITOR，控制端也会黑屏。
pub(super) fn supported() -> bool {
    crate::sysinfo::windows_build() >= 19041
}

fn image_path() -> Option<PathBuf> {
    Some(config::path()?.with_file_name("airhand-privacy.png"))
}

pub(crate) fn settings() -> Option<PrivacySettings> {
    (supported() && super::allowed()).then(|| PrivacySettings {
        saver: HUB.wants.lock().unwrap().saver,
        image: image_path().is_some_and(|path| path.is_file()),
        ..Default::default()
    })
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Change {
    Saver(bool),
    Image(Option<String>),
}

// app_action 会写日志，不能把用户的图片也写进去。
impl std::fmt::Debug for Change {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Saver(on) => write!(f, "Saver({on})"),
            Self::Image(data) => write!(f, "Image({})", data.is_some()),
        }
    }
}

pub(crate) fn set(hub: &StatusHub, change: Change) {
    // 多个托盘可能同时修改，保存和通知按同一顺序进行。不要拿着管理线程的锁解码或写文件。
    static SAVE: Mutex<()> = Mutex::new(());
    let _guard = SAVE.lock().unwrap();
    let Some(mut settings) = hub.borrow().host.privacy_settings else {
        return;
    };
    let result = match change {
        Change::Saver(on) => config::save_privacy_saver(on).map(|()| {
            settings.saver = on;
            let mut w = HUB.wants.lock().unwrap();
            w.saver = on;
            if !w.privacy(Instant::now()) {
                w.failed = None;
            }
            publish(&w);
        }),
        Change::Image(data) => image_path()
            .context("no configuration directory")
            .and_then(|path| save_image(&path, data.as_deref()))
            .map(|()| settings.image = data.is_some()),
    };
    settings.revision = settings.revision.wrapping_add(1);
    settings.failed = result.is_err();
    if let Err(e) = result {
        warn!("can't save the privacy screen setting: {e:#}");
    }
    hub.send_modify(|s| s.host.privacy_settings = Some(settings));
}

fn save_image(path: &Path, data: Option<&str>) -> Result<()> {
    let Some(data) = data else {
        return match fs::remove_file(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            r => Ok(r?),
        };
    };
    ensure!(
        data.len() <= MAX_CLIPBOARD_PNG.div_ceil(3) * 4,
        "image too large"
    );
    let png = STANDARD.decode(data)?;
    ensure!(
        clipboard::decode_png(&png).is_some(),
        "invalid privacy image"
    );
    // 读到的一定是上一张或这一张完整的图片；写失败仍保留上一张。
    let tmp = path.with_extension("png.tmp");
    let _ = fs::remove_file(&tmp);
    let mut file = fs::File::create_new(&tmp)?;
    let result = file.write_all(&png);
    drop(file);
    if let Err(e) = result.and_then(|()| fs::rename(&tmp, path)) {
        let _ = fs::remove_file(tmp);
        return Err(e.into());
    }
    Ok(())
}

fn load_image(path: &Path) -> Option<arboard::ImageData<'static>> {
    let mut png = Vec::new();
    fs::File::open(path)
        .ok()?
        .take(MAX_CLIPBOARD_PNG as u64 + 1)
        .read_to_end(&mut png)
        .ok()?;
    clipboard::decode_png(&png)
}

/// 管理线程在这里运行窗口的消息循环，期间不走 VDD 的计划，不改显示设置。
/// 退出本函数（包括中途出错）就销毁所有窗口、卸下键鼠钩子；进程异常退出时由 Windows 回收。
pub(super) fn run() -> Result<()> {
    ensure!(
        supported(),
        "the privacy screen requires Windows 10 2004 or later"
    );
    let image = image_path().and_then(|path| load_image(&path));
    desktop::follow();
    ensure!(
        desktop::user_desktop(),
        "unlock Windows before using the privacy screen"
    );
    let mut cover = cover::Cover::new(image)?;
    // 解码大图时可能已经断开或关掉，不再挡输入。
    if !HUB.wants.lock().unwrap().wants_saver(Instant::now()) {
        return Ok(());
    }
    let blocker = Blocker::start()?;
    let mut wake = true;
    while HUB.wants.lock().unwrap().wants_saver(Instant::now()) {
        ensure!(blocker.running(), "the local input hooks stopped");
        cover.pump();
        // 安全桌面不在屏保保护范围内。保留原来的窗口，切回来时桌面仍盖着，不在安全桌面展示用户图片。
        let active = desktop::user_desktop();
        if active {
            cover.refresh()?;
            if wake {
                // 先盖住再唤醒：重连时也要采集原来的桌面。
                power::wake_display();
                wake = false;
            }
        }
        {
            let mut w = HUB.wants.lock().unwrap();
            if !w.wants_saver(Instant::now()) {
                break;
            }
            if w.on != active {
                w.on = active;
                publish(&w);
            }
        }
        manager::wait(Duration::from_millis(100));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_is_local_validated_and_replaceable() {
        let path =
            std::env::temp_dir().join(format!("airhand-privacy-{}.png", rand::random::<u64>()));
        let mut png = Vec::new();
        let mut encoder = png::Encoder::new(&mut png, 1, 1);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&[1, 2, 3, 4]).unwrap();
        writer.finish().unwrap();
        let data = STANDARD.encode(&png);
        assert!(!format!("{:?}", Change::Image(Some(data.clone()))).contains(&data));
        save_image(&path, Some(&data)).unwrap();
        assert!(save_image(&path, Some(r"\\server\private.png")).is_err());
        assert!(save_image(&path, Some(&STANDARD.encode(b"not a PNG"))).is_err());
        assert_eq!(load_image(&path).unwrap().bytes.as_ref(), &[1, 2, 3, 4]);
        save_image(&path, Some(&data)).unwrap();
        fs::write(&path, &png[..10]).unwrap();
        assert!(
            load_image(&path).is_none(),
            "damaged images fall back to black"
        );
        save_image(&path, None).unwrap();
        assert!(!path.exists() && !path.with_extension("png.tmp").exists());
        save_image(&path, None).unwrap();
    }
}
