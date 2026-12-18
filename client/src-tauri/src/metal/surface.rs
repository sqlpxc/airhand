//! player.m 的所有权边界。主线程创建视图，随后只有解码线程持有句柄。
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::mpsc;
use std::time::Duration;

use super::{Config, Renderer, VideoRect};
use tauri::{AppHandle, Manager};

#[repr(C)]
struct Parameter {
    ptr: *const u8,
    len: usize,
}

unsafe extern "C" {
    fn ah_metal_open(webview: *mut c_void, rect: VideoRect) -> *mut c_void;
    fn ah_metal_prepare(player: *mut c_void, source: *const u8, size: usize) -> bool;
    fn ah_metal_layout(player: *mut c_void, rect: VideoRect);
    fn ah_metal_configure(
        player: *mut c_void,
        codec: u8,
        width: u16,
        height: u16,
        params: *const Parameter,
    ) -> bool;
    fn ah_metal_decode(player: *mut c_void, data: *const u8, len: usize, pts: i64) -> bool;
    fn ah_metal_draw(player: *mut c_void) -> bool;
    fn ah_metal_presented(player: *mut c_void) -> i64;
    fn ah_metal_close(player: *mut c_void);
}

struct Surface(NonNull<c_void>);

// SAFETY: 句柄只移交一次，不共享。player.m 把所有 NSView 操作派回主线程。
unsafe impl Send for Surface {}

pub(super) fn open(app: &AppHandle, rect: VideoRect) -> Option<Box<dyn Renderer>> {
    let window = app.get_webview_window(crate::CONSOLE)?;
    let (tx, rx) = mpsc::sync_channel(1);
    window
        .with_webview(move |wv| {
            // SAFETY: with_webview 在主线程执行，调用期间 inner 是有效的 WKWebView。
            let ptr = unsafe { ah_metal_open(wv.inner().cast(), rect) };
            let _ = tx.send(NonNull::new(ptr).map(Surface));
        })
        .ok()?;
    let surface = rx.recv_timeout(Duration::from_secs(2)).ok()??;
    // 管线编译不占用 AppKit 主线程。着色器打进可执行文件，不依赖用户的 Xcode。
    let source = include_bytes!("video.metal");
    // SAFETY: 字节串在进程内一直有效。
    if !unsafe { ah_metal_prepare(surface.0.as_ptr(), source.as_ptr(), source.len()) } {
        return None;
    }
    Some(Box::new(surface))
}

impl Renderer for Surface {
    fn layout(&mut self, rect: VideoRect) {
        // SAFETY: 句柄有效，坐标按值传入。
        unsafe { ah_metal_layout(self.0.as_ptr(), rect) }
    }

    fn configure(&mut self, config: &Config) -> bool {
        let params = config.parameters.each_ref().map(|p| Parameter {
            ptr: p.as_ptr(),
            len: p.len(),
        });
        // SAFETY: 三个参数集都至少存活到函数返回，CoreMedia 自己持有格式描述。
        unsafe {
            ah_metal_configure(
                self.0.as_ptr(),
                config.codec.code() as u8,
                config.width,
                config.height,
                params.as_ptr(),
            )
        }
    }

    fn decode(&mut self, bytes: &[u8], pts: u64) -> bool {
        // SAFETY: player.m 复制压缩样本，返回后不再引用 bytes。
        unsafe { ah_metal_decode(self.0.as_ptr(), bytes.as_ptr(), bytes.len(), pts as i64) }
    }

    fn draw(&mut self) -> bool {
        // SAFETY: 句柄在本线程独占。
        unsafe { ah_metal_draw(self.0.as_ptr()) }
    }

    fn presented(&self) -> Option<u64> {
        // SAFETY: 句柄有效，呈现计数和错误标志是原子量。
        u64::try_from(unsafe { ah_metal_presented(self.0.as_ptr()) }).ok()
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        // SAFETY: 唯一对应 ah_metal_open 的 +1 引用，且不再有 Rust 调用。
        unsafe { ah_metal_close(self.0.as_ptr()) }
    }
}
