//! Wayland 桌面门户（`ScreenCast`）的 PipeWire 视频流与 `SPA_META_Cursor` 光标采集器。
//!
//! * 当门户支持 `CURSOR_METADATA`（GNOME Mutter、KDE KWin 等）时：原始画面不含光标，光标图像、热点、位置与隐藏状态
//!   从 `SPA_META_Cursor` 读取；若有游戏模式订阅者要带光标的画面（`draw == true`），则用 [`overlay`] 把光标合成到最新原始画面上；
//! * 当门户只支持 `CURSOR_EMBEDDED` 时：合成器已经把光标画进画面里，向控制端报告 [`CursorVisibility::InFrame`]；
//! * PipeWire 流在用户从系统顶栏点击"停止共享"时断开，采集器通知 [`portal::invalidate_session`] 标记会话结束，避免重复弹窗。

use std::ffi::{CStr, c_char, c_int, c_void};
use std::os::fd::IntoRawFd;
use std::ptr::NonNull;
use std::sync::Arc;
use std::time::{Duration, Instant};

use airhand_proto::session::{CursorShape, CursorVisibility};
use anyhow::{Result, anyhow, bail};

use super::portal::{self, CURSOR_EMBEDDED, CURSOR_METADATA, PortalSession, PortalStream};
use crate::host::capture::overlay::{self, CursorBitmap};
use crate::host::capture::{CaptureUpdate, Capturer, Frame, FramePool};

const MAX_CURSOR_BYTES: usize = 256 * 256 * 4;

#[repr(C)]
#[derive(Default)]
struct RawCursorOut {
    seq: u64,
    bitmap_seq: u64,
    x: i32,
    y: i32,
    width: u16,
    height: u16,
    hot_x: u16,
    hot_y: u16,
    visible: u8,
    has_position: u8,
    has_bitmap: u8,
}

#[cfg(target_os = "linux")]
unsafe extern "C" {
    fn ah_pw_open(pw_fd: c_int, node_id: u32, error: *mut c_char, err_size: usize) -> *mut c_void;
    fn ah_pw_poll(
        handle: *mut c_void,
        timeout_ms: u32,
        io_frame_seq: *mut u64,
        after_cursor_seq: u64,
        dst_bgra: *mut u8,
        dst_cap: usize,
        out_w: *mut u32,
        out_h: *mut u32,
        out_has_frame: *mut u8,
        cursor_out: *mut RawCursorOut,
        dst_cursor_rgba: *mut u8,
        after_bitmap_seq: u64,
        out_disconnected: *mut u8,
        error: *mut c_char,
        err_size: usize,
    ) -> c_int;
    fn ah_pw_close(handle: *mut c_void);
}

#[cfg(not(target_os = "linux"))]
unsafe fn ah_pw_open(
    pw_fd: c_int,
    _node_id: u32,
    error: *mut c_char,
    err_size: usize,
) -> *mut c_void {
    unsafe {
        libc::close(pw_fd);
        if err_size > 0 {
            *error = 0;
        }
    }
    std::ptr::null_mut()
}

#[cfg(not(target_os = "linux"))]
unsafe fn ah_pw_poll(
    _handle: *mut c_void,
    _timeout_ms: u32,
    _io_frame_seq: *mut u64,
    _after_cursor_seq: u64,
    _dst_bgra: *mut u8,
    _dst_cap: usize,
    _out_w: *mut u32,
    _out_h: *mut u32,
    _out_has_frame: *mut u8,
    _cursor_out: *mut RawCursorOut,
    _dst_cursor_rgba: *mut u8,
    _after_bitmap_seq: u64,
    _out_disconnected: *mut u8,
    error: *mut c_char,
    err_size: usize,
) -> c_int {
    unsafe {
        if err_size > 0 {
            *error = 0;
        }
    }
    -1
}

#[cfg(not(target_os = "linux"))]
unsafe fn ah_pw_close(_handle: *mut c_void) {}

fn c_err(buf: &[c_char]) -> String {
    let s = unsafe { CStr::from_ptr(buf.as_ptr()) }.to_string_lossy();
    if s.is_empty() {
        "PipeWire screen capture error".into()
    } else {
        s.into_owned()
    }
}

pub struct PortalCapturer {
    session: Arc<PortalSession>,
    stream: PortalStream,
    index: u8,
    handle: NonNull<c_void>,
    frame_seq: u64,
    cursor_seq: u64,
    bitmap_seq: u64,
    est_w: u32,
    est_h: u32,
    cursor_scratch: Vec<u8>,
    bitmap: Option<(Arc<CursorBitmap>, (u16, u16))>,
    pointer: Option<(i32, i32)>,
    last: Option<Arc<Frame>>,
    drawn_fresh: bool,
    first: bool,
}

// PipeWire 内部使用独立的 pw_thread_loop + 互斥锁，跨线程持有安全
unsafe impl Send for PortalCapturer {}

impl PortalCapturer {
    pub fn open(index: u8, need_remote_desktop: bool) -> Result<Self> {
        let session = portal::get_or_request(need_remote_desktop)?;
        let displays = super::displays()?;
        let display = displays
            .get(index as usize)
            .ok_or_else(|| anyhow!("display {index} doesn't exist"))?;
        let stream = session
            .streams
            .iter()
            .find(|s| s.name == display.name)
            .cloned()
            .ok_or_else(|| {
                anyhow!(
                    "display {} was not shared or could not be matched to a Wayland portal stream",
                    display.name
                )
            })?;
        let pw_fd = session.dup_pipewire_fd()?;
        let mut err = [0 as c_char; 256];
        let ptr = unsafe {
            ah_pw_open(
                pw_fd.into_raw_fd(),
                stream.node_id,
                err.as_mut_ptr(),
                err.len(),
            )
        };
        let Some(handle) = NonNull::new(ptr) else {
            // 连接失败：若是门户侧会话已关闭，失效掉旧会话以便下次重建
            portal::invalidate_session(session.generation, false);
            bail!("{}", c_err(&err));
        };
        tracing::info!(
            screen = index,
            node_id = stream.node_id,
            output = %stream.name,
            w = stream.width,
            h = stream.height,
            cursor_mode = session.cursor_mode,
            "Wayland PipeWire capture opened"
        );
        Ok(Self {
            est_w: stream.width.max(1),
            est_h: stream.height.max(1),
            session,
            stream,
            index,
            handle,
            frame_seq: 0,
            cursor_seq: 0,
            bitmap_seq: 0,
            cursor_scratch: vec![0u8; MAX_CURSOR_BYTES],
            bitmap: None,
            pointer: None,
            last: None,
            drawn_fresh: false,
            first: true,
        })
    }

    fn draw_pointer(
        &self,
        base: &Arc<Frame>,
        captured: Instant,
        pool: &mut FramePool,
    ) -> Result<Arc<Frame>> {
        if self.session.cursor_mode == CURSOR_EMBEDDED {
            return Ok(base.clone());
        }
        let (Some((bitmap, (hx, hy))), Some((px, py))) = (&self.bitmap, self.pointer) else {
            return Ok(base.clone());
        };
        let (w, h) = (base.width, base.height);
        // SPA_META_Cursor 的位置是当前流缓冲坐标系内的像素坐标（个别门户给逻辑坐标时按比例缩放）
        let (sx, sy) = if (w, h) != (self.stream.logical_width, self.stream.logical_height)
            && self.stream.logical_width > 0
            && self.stream.logical_height > 0
            && px <= self.stream.logical_width as i32
            && py <= self.stream.logical_height as i32
        {
            // 注意：Mutter / KWin 的 SPA_META_Cursor 坐标已经在缓冲物理像素空间内，只有流缓冲等于逻辑尺寸时二者为 1:1
            (px, py)
        } else {
            (px, py)
        };
        let pos = (sx - *hx as i32, sy - *hy as i32);
        if overlay::bounds(bitmap, pos, (w, h)).is_none() {
            return Ok(base.clone());
        }
        let mut frame = pool.checkout(w, h);
        let f = Arc::get_mut(&mut frame).expect("unique frame");
        f.captured = captured;
        let dst = f.pixels_mut();
        dst.copy_from_slice(base.pixels()?);
        overlay::draw(bitmap, pos, (w, h), dst, |x, y| {
            Some((y as usize * w as usize + x as usize) * 4)
        });
        pool.keep(&frame);
        Ok(frame)
    }
}

impl Drop for PortalCapturer {
    fn drop(&mut self) {
        unsafe { ah_pw_close(self.handle.as_ptr()) };
    }
}

impl Capturer for PortalCapturer {
    fn next(
        &mut self,
        timeout: Duration,
        pool: &mut FramePool,
        draw: bool,
    ) -> Result<CaptureUpdate> {
        // 门户会话已被替换或关闭时让采集线程重建
        if portal::current_session().is_none_or(|s| s.generation != self.session.generation) {
            bail!("Wayland portal session changed");
        }
        if !draw {
            self.drawn_fresh = false;
        }

        let mut candidate = pool.checkout(self.est_w, self.est_h);
        let mut out_w = self.est_w;
        let mut out_h = self.est_h;
        let mut has_frame = 0u8;
        let mut disconnected = 0u8;
        let mut cursor_out = RawCursorOut::default();
        let mut err = [0 as c_char; 256];
        let timeout_ms = if draw && !self.drawn_fresh && self.last.is_some() {
            0
        } else {
            timeout.as_millis().min(u32::MAX as u128) as u32
        };

        let poll_once = |cand: &mut Arc<Frame>,
                         wait_ms: u32,
                         frame_seq: &mut u64,
                         cursor_seq: u64,
                         bitmap_seq: u64,
                         out_w: &mut u32,
                         out_h: &mut u32,
                         has_frame: &mut u8,
                         cursor_out: &mut RawCursorOut,
                         cursor_scratch: &mut [u8],
                         disconnected: &mut u8,
                         err: &mut [c_char; 256]| {
            let fm = Arc::get_mut(cand).expect("unique frame");
            let buf = fm.pixels_mut();
            unsafe {
                ah_pw_poll(
                    self.handle.as_ptr(),
                    wait_ms,
                    frame_seq,
                    cursor_seq,
                    buf.as_mut_ptr(),
                    buf.len(),
                    out_w,
                    out_h,
                    has_frame,
                    cursor_out,
                    cursor_scratch.as_mut_ptr(),
                    bitmap_seq,
                    disconnected,
                    err.as_mut_ptr(),
                    err.len(),
                )
            }
        };

        let mut rc = poll_once(
            &mut candidate,
            timeout_ms,
            &mut self.frame_seq,
            self.cursor_seq,
            self.bitmap_seq,
            &mut out_w,
            &mut out_h,
            &mut has_frame,
            &mut cursor_out,
            &mut self.cursor_scratch,
            &mut disconnected,
            &mut err,
        );
        if rc == -2 && out_w > 0 && out_h > 0 {
            // 实际帧尺寸比预估的大（例如热切换了更高分辨率）：按实际大小重新取一块帧缓冲立即拷出
            self.est_w = out_w;
            self.est_h = out_h;
            candidate = pool.checkout(self.est_w, self.est_h);
            rc = poll_once(
                &mut candidate,
                0,
                &mut self.frame_seq,
                self.cursor_seq,
                self.bitmap_seq,
                &mut out_w,
                &mut out_h,
                &mut has_frame,
                &mut cursor_out,
                &mut self.cursor_scratch,
                &mut disconnected,
                &mut err,
            );
        }
        if rc < 0 {
            if disconnected != 0 {
                // 用户从系统顶栏点了"停止共享"（或门户关闭了流）
                portal::invalidate_session(self.session.generation, true);
            }
            bail!("{}", c_err(&err));
        }

        let mut update = CaptureUpdate::default();
        let captured = Instant::now();

        if has_frame != 0 && out_w > 0 && out_h > 0 {
            if (out_w, out_h) != (self.est_w, self.est_h) {
                // 实际帧比预估小：收紧帧的宽高与字节长度
                self.est_w = out_w;
                self.est_h = out_h;
                let fm = Arc::get_mut(&mut candidate).expect("unique frame");
                fm.width = out_w;
                fm.height = out_h;
                let _ = fm.pixels_mut();
            } else {
                Arc::get_mut(&mut candidate).expect("unique frame").captured = captured;
            }
            pool.keep(&candidate);
            self.last = Some(candidate.clone());
            update.frame = Some(candidate);
        } else {
            // 未产生新帧：把借出的帧缓冲放回池中留待下次复用
            pool.keep(&candidate);
        }

        let mut moved = false;
        let mut shape_changed = false;

        if self.session.cursor_mode == CURSOR_EMBEDDED {
            if self.first {
                update.cursor_visibility = Some(CursorVisibility::InFrame);
            }
        } else if self.session.cursor_mode == CURSOR_METADATA {
            if cursor_out.seq > self.cursor_seq {
                self.cursor_seq = cursor_out.seq;
                if cursor_out.has_position != 0 {
                    let p = Some((cursor_out.x, cursor_out.y));
                    moved = p != self.pointer;
                    self.pointer = p;
                    let (fw, fh) = (self.est_w as i32, self.est_h as i32);
                    let here = cursor_out.x >= 0
                        && cursor_out.y >= 0
                        && cursor_out.x < fw
                        && cursor_out.y < fh;
                    update.cursor_here = Some(here);
                }
                let vis = if cursor_out.visible != 0 {
                    CursorVisibility::Shown
                } else {
                    CursorVisibility::Hidden
                };
                update.cursor_visibility = Some(vis);
                if cursor_out.visible == 0 {
                    self.bitmap = None;
                }
            } else if self.first {
                update.cursor_visibility = Some(CursorVisibility::Shown);
            }

            if cursor_out.has_bitmap != 0 && cursor_out.bitmap_seq > self.bitmap_seq {
                self.bitmap_seq = cursor_out.bitmap_seq;
                let (cw, ch) = (cursor_out.width as usize, cursor_out.height as usize);
                let bytes = cw * ch * 4;
                if cw > 0 && ch > 0 && bytes <= self.cursor_scratch.len() {
                    let rgba = self.cursor_scratch[..bytes].to_vec();
                    let hot = (
                        cursor_out.hot_x.min(cursor_out.width - 1),
                        cursor_out.hot_y.min(cursor_out.height - 1),
                    );
                    self.bitmap = Some((
                        Arc::new(CursorBitmap::Rgba {
                            width: cursor_out.width as u32,
                            height: cursor_out.height as u32,
                            rgba: rgba.clone(),
                        }),
                        hot,
                    ));
                    update.cursor_shape = Some(CursorShape {
                        width: cursor_out.width,
                        height: cursor_out.height,
                        hot_x: hot.0,
                        hot_y: hot.1,
                        rgba,
                    });
                    shape_changed = true;
                }
            }
        } else if self.first {
            update.cursor_visibility = Some(CursorVisibility::Shown);
        }

        if update.frame.is_some() {
            self.first = false;
        }

        if draw
            && (update.frame.is_some() || moved || shape_changed || !self.drawn_fresh)
            && let Some(base) = self.last.clone()
        {
            update.drawn = Some(self.draw_pointer(&base, captured, pool)?);
            self.drawn_fresh = true;
        }

        Ok(update)
    }
}
