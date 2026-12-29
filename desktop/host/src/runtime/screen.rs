//! 控制端主动把一个会话的解码画面输出到本机的 Airhand Screen。
//! 只在用户开启时创建；关闭、切换会话或断开时丢弃，工作线程清屏并拔掉设备。

use airhand_proto::session::CameraState;
use anyhow::Result;

pub const SCREEN_FPS: u32 = 60;

#[cfg(not(any(windows, target_os = "linux")))]
pub enum Screen {}

#[cfg(not(any(windows, target_os = "linux")))]
impl Screen {
    pub fn start(_: u32, _: u32, _: impl Fn(bool) + Send + 'static) -> Result<Self> {
        anyhow::bail!("Airhand Screen is not supported on this platform")
    }

    pub fn state(&self) -> CameraState {
        CameraState::Unsupported
    }

    pub fn submit(&self, _: u32, _: u32, _: Vec<u8>) {}
}

#[cfg(any(windows, target_os = "linux"))]
pub use usb::Screen;

#[cfg(any(windows, target_os = "linux"))]
mod usb {
    use super::*;
    use crate::runtime::camera::usb::{self, SCREEN};
    use airhand_dock::{CameraConfig, VideoFormat};
    use fast_image_resize as fir;
    use fir::PixelType::U8x4;
    use fir::images::{CroppedImageMut, Image, ImageRef};
    use std::sync::mpsc::{SyncSender, sync_channel};
    use std::sync::{Arc, Mutex, Weak};
    use std::time::{Duration, Instant};
    use tokio::sync::watch;
    use yuvutils_rs::{
        BufferStoreMut, YuvBiPlanarImageMut, YuvConversionMode, YuvRange, YuvStandardMatrix,
    };

    const FPS: u32 = super::SCREEN_FPS;
    const MAX_PIXELS: u32 = 8192 * 4320;

    pub struct Screen {
        state: watch::Receiver<CameraState>,
        latest: Weak<Latest>,
        wake: SyncSender<()>,
    }

    impl Screen {
        /// 固定本次插入的 UVC 模式。插设备不阻塞调用者，结果由 `state` 报告。
        pub fn start(
            width: u32,
            height: u32,
            on_reader: impl Fn(bool) + Send + 'static,
        ) -> Result<Self> {
            let config = config(width, height)?;
            let mut output = Output::new(config.width.into(), config.height.into());
            let pending = Arc::new(Latest::default());
            let latest = Arc::downgrade(&pending);
            let (wake, rx) = sync_channel(1);
            let mut was_reading = false;
            let state = usb::start(&SCREEN, config, move |camera, reading, tx| {
                if reading != was_reading {
                    // Invalidate the previous reader before clearing the
                    // pending conversion and the dock's repeating NV12 image.
                    on_reader(reading);
                    if !reading {
                        pending.swap(None);
                        camera.clear();
                    }
                    was_reading = reading;
                }
                if let Some(nv12) = output.poll(&pending, reading, Instant::now())? {
                    if tx.is_closed() {
                        return Ok(());
                    }
                    // dock 交换缓冲，按设备帧率重复末帧。静止时不再读回或转换。
                    camera.swap_frame(nv12)?;
                }
                let timeout = if reading && pending.has_frame() {
                    output.next.saturating_duration_since(Instant::now())
                } else {
                    Duration::from_millis(80)
                };
                // 新帧、到下一帧的时间或 Screen 被丢弃（发送端关闭）都会唤醒。
                let _ = rx.recv_timeout(timeout);
                Ok(())
            })
            .map_err(|state| anyhow::anyhow!("can't start Airhand Screen: {state:?}"))?;
            Ok(Self {
                state,
                latest,
                wake,
            })
        }

        /// Available：正在插入；Ready：已插好；Streaming：有本机程序在读。
        pub fn state(&self) -> CameraState {
            let closed = self.state.is_closed();
            match *self.state.borrow() {
                CameraState::Available | CameraState::Ready | CameraState::Streaming if closed => {
                    CameraState::Failed
                }
                state => state,
            }
        }

        /// 传入紧密排列的 RGBA。读者离开时允许保留最后一次在途转换。
        pub fn submit(&self, width: u32, height: u32, rgba: Vec<u8>) {
            if !valid_size(width, height)
                || rgba.len() != (width * height * 4) as usize
                || rgba.capacity() > (MAX_PIXELS * 4) as usize
            {
                return;
            }
            let Some(latest) = self.latest.upgrade() else {
                return;
            };
            let frame = Frame {
                width,
                height,
                rgba,
            };
            if latest.swap(Some(frame)).is_none() {
                let _ = self.wake.try_send(());
            }
        }
    }

    struct Frame {
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    }

    // 单槽、覆盖而不排队。锁内只交换 Vec 的所有权；释放、转换和 USB I/O 均在锁外。
    #[derive(Default)]
    struct Latest(Mutex<Option<Frame>>);

    impl Latest {
        fn has_frame(&self) -> bool {
            self.0.lock().unwrap().is_some()
        }

        fn swap(&self, frame: Option<Frame>) -> Option<Frame> {
            std::mem::replace(&mut *self.0.lock().unwrap(), frame)
        }
    }

    // 与原生播放器的解码上限一致；先限边长再做乘法。
    fn valid_size(w: u32, h: u32) -> bool {
        (1..=8192).contains(&w) && (1..=8192).contains(&h) && w * h <= MAX_PIXELS
    }

    fn fit(w: u32, h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
        if w * max_h > h * max_w {
            (max_w, (h * max_w / w).max(1))
        } else {
            ((w * max_h / h).max(1), max_h)
        }
    }

    fn config(w: u32, h: u32) -> Result<CameraConfig> {
        anyhow::ensure!(valid_size(w, h), "invalid screen dimensions {w}x{h}");
        // 最大 1080p60（NV12 约 187 MB/s），也允许竖屏；不放大低分辨率画面。
        let (mw, mh) = if w >= h { (1920, 1080) } else { (1080, 1920) };
        let (w, h) = fit(w, h, w.min(mw), h.min(mh));
        let even = |n: u32| (n.max(16) & !1) as u16;
        Ok(CameraConfig::default()
            .product("Airhand Screen")
            .serial("AIRHANDSCREEN1")
            .format(VideoFormat::Nv12)
            .size(even(w), even(h))
            .fps(FPS))
    }

    struct Output {
        width: u32,
        height: u32,
        next: Instant,
        resizer: fir::Resizer,
        canvas: Option<Image<'static>>,
        content: (u32, u32),
        nv12: Vec<u8>,
    }

    impl Output {
        fn new(width: u32, height: u32) -> Self {
            Self {
                width,
                height,
                next: Instant::now(),
                resizer: fir::Resizer::new(),
                canvas: None,
                content: (0, 0),
                nv12: Vec::new(),
            }
        }

        fn poll(
            &mut self,
            pending: &Latest,
            reading: bool,
            now: Instant,
        ) -> Result<Option<&mut Vec<u8>>> {
            if !reading || now < self.next {
                return Ok(None);
            }
            let Some(frame) = pending.swap(None) else {
                return Ok(None);
            };
            self.next = now + Duration::from_secs(1) / FPS;
            let (w, h) = (self.width, self.height);
            let len = (w * h) as usize;
            let rgba = if (frame.width, frame.height) == (w, h) {
                frame.rgba.as_slice()
            } else {
                let src = ImageRef::new(frame.width, frame.height, &frame.rgba, U8x4)?;
                let (fw, fh) = fit(frame.width, frame.height, w, h);
                let canvas = self.canvas.get_or_insert_with(|| Image::new(w, h, U8x4));
                // 内容区域缩小时才需要重新清黑边。
                if fw < self.content.0 || fh < self.content.1 {
                    canvas.buffer_mut().fill(0);
                }
                self.content = (fw, fh);
                let mut dst = CroppedImageMut::new(canvas, (w - fw) / 2, (h - fh) / 2, fw, fh)?;
                let options = fir::ResizeOptions::new()
                    .resize_alg(fir::ResizeAlg::Convolution(fir::FilterType::Bilinear))
                    .use_alpha(false);
                self.resizer.resize(&src, &mut dst, &options)?;
                canvas.buffer()
            };
            self.nv12.resize(len + len / 2, 0);
            let (y, uv) = self.nv12.split_at_mut(len);
            let mut dst = YuvBiPlanarImageMut {
                y_plane: BufferStoreMut::Borrowed(y),
                y_stride: w,
                uv_plane: BufferStoreMut::Borrowed(uv),
                uv_stride: w,
                width: w,
                height: h,
            };
            yuvutils_rs::rgba_to_yuv_nv12(
                &mut dst,
                rgba,
                w * 4,
                YuvRange::Limited,
                YuvStandardMatrix::Bt709,
                YuvConversionMode::Balanced,
            )?;
            Ok(Some(&mut self.nv12))
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::sync::mpsc::{Receiver, TryRecvError};

        #[test]
        fn bounded_nv12_mode_preserves_orientation() {
            for (w, h, size) in [
                (3840, 2160, (1920, 1080)),
                (2160, 3840, (1080, 1920)),
                (1920, 1920, (1080, 1080)),
                (8192, 4320, (1920, 1012)),
                (641, 479, (640, 478)),
                (1, 1, (16, 16)),
            ] {
                let c = config(w, h).unwrap();
                assert_eq!(c.product, "Airhand Screen");
                assert_eq!(c.serial.as_deref(), Some("AIRHANDSCREEN1"));
                assert_eq!(c.format, VideoFormat::Nv12);
                assert_eq!((c.width, c.height), size);
                assert_eq!(c.fps, 60);
                assert!(c.max_frame_bytes() * c.fps as usize <= 186_624_000);
            }
            assert!(config(0, 480).is_err());
            assert!(config(8192, 4321).is_err());
            assert!(config(u32::MAX, u32::MAX).is_err());
        }

        // 只接内存里的生产端、单帧槽和通知通道，不打开 dock。
        fn channel() -> (
            Screen,
            Arc<Latest>,
            watch::Sender<CameraState>,
            Receiver<()>,
        ) {
            let pending = Arc::new(Latest::default());
            let (tx, state) = watch::channel(CameraState::Available);
            let (wake, rx) = sync_channel(1);
            let screen = Screen {
                state,
                latest: Arc::downgrade(&pending),
                wake,
            };
            (screen, pending, tx, rx)
        }

        #[test]
        fn first_frame_waits_for_reader_and_later_frames_coalesce_until_due() {
            fn send_sync<T: Send + Sync>() {}
            send_sync::<Screen>();
            let (screen, pending, tx, rx) = channel();
            let mut output = Output::new(16, 16);
            let now = output.next;
            assert_eq!(screen.state(), CameraState::Available);
            screen.submit(16, 16, [255, 0, 0, 255].repeat(256));
            tx.send_replace(CameraState::Ready);
            assert!(output.poll(&pending, false, now).unwrap().is_none());
            assert!(pending.has_frame());
            assert_eq!(rx.try_recv(), Ok(()));

            tx.send_replace(CameraState::Streaming);
            assert_eq!(screen.state(), CameraState::Streaming);
            let red = output.poll(&pending, true, now).unwrap().unwrap();
            assert_eq!(red.len(), 384);
            assert!(red[..256].iter().all(|y| y.abs_diff(63) <= 1));
            assert!(
                red[256..]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .all(|[u, v]| u.abs_diff(102) <= 1 && v.abs_diff(240) <= 1)
            );
            // 模拟 dock 取走缓冲。
            let _ = std::mem::take(red);
            screen.submit(16, 16, vec![0; 1024]);
            assert!(output.poll(&pending, true, now).unwrap().is_none());
            screen.submit(16, 16, vec![255; 1024]);
            screen.submit(16, 16, vec![0; 1023]);
            screen.submit(u32::MAX, u32::MAX, vec![0; 4]);
            assert_eq!(rx.try_recv(), Ok(()));
            assert_eq!(rx.try_recv(), Err(TryRecvError::Empty));
            let white = output.poll(&pending, true, output.next).unwrap().unwrap();
            assert_eq!(&white[..256], &[235; 256]);
            assert_eq!(&white[256..], &[128; 128]);
            assert!(!pending.has_frame());
            assert!(output.canvas.is_none());
            // 静止时由 dock 重复末帧，不再做转换。
            assert!(output.poll(&pending, true, output.next).unwrap().is_none());
            drop(screen);
            assert!(tx.is_closed());
            assert_eq!(rx.try_recv(), Err(TryRecvError::Disconnected));
        }

        #[test]
        fn stopped_worker_preserves_the_driver_error_and_releases_pending_pixels() {
            let (screen, pending, tx, rx) = channel();
            tx.send_replace(CameraState::NoDriver);
            drop(tx);
            drop(pending);
            assert_eq!(screen.state(), CameraState::NoDriver);
            screen.submit(1, 1, vec![255; 4]);
            assert_eq!(rx.try_recv(), Err(TryRecvError::Empty));

            let (screen, _pending, tx, _rx) = channel();
            drop(tx);
            assert_eq!(screen.state(), CameraState::Failed);
        }

        #[test]
        fn concurrent_handoff_keeps_the_last_update_even_if_the_consumer_pauses() {
            let (screen, pending, _tx, _rx) = channel();
            let mut last = 0;
            let mut receive = || {
                if let Some(frame) = pending.swap(None) {
                    let n = u32::from_le_bytes(frame.rgba.try_into().unwrap());
                    assert!(n > last);
                    last = n;
                }
            };
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    for n in 1..=1_000u32 {
                        screen.submit(1, 1, n.to_le_bytes().to_vec());
                    }
                });
                for _ in 0..1_000 {
                    receive();
                }
            });
            receive();
            assert_eq!(last, 1_000);
            assert!(!pending.has_frame());
        }

        #[test]
        fn source_resize_replaces_both_sets_of_black_bars() {
            let (screen, pending, _tx, _rx) = channel();
            let mut output = Output::new(16, 16);
            for (w, h) in [(32, 16), (4, 8)] {
                screen.submit(w, h, vec![255; (w * h * 4) as usize]);
                let pixels = output.poll(&pending, true, output.next).unwrap().unwrap();
                for (i, &y) in pixels[..256].iter().enumerate() {
                    let pos = if w > h { i / 16 } else { i % 16 };
                    assert_eq!(y, if (4..12).contains(&pos) { 235 } else { 16 });
                }
                assert_eq!(&pixels[256..], &[128; 128]);
            }
        }
    }
}
