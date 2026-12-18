//! macOS 控制端：一个前台画面一个解码线程。网络任务只移交压缩包，AppKit 主线程只管视图。
//! 没有窗口、设备或解码器不可用、处理不过来时，本次连接退回 Worker（切换时总是重新要关键帧）。
mod sample;
#[cfg(target_os = "macos")]
mod surface;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use airhand_link::console::{NativeVideo, VideoNotify, VideoRect, VideoStatus};
use airhand_proto::media::{self, VideoHeader};
use airhand_proto::session::Codec;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

#[cfg(target_os = "macos")]
pub fn enabled() -> bool {
    std::env::var_os("AIRHAND_DISABLE_METAL").is_none()
}

/// `WebviewWindow::set_background_color` 同时设置窗口和 WebView；只清除 WebView 的底色。
/// 窗口保持不透明，平时仍由网页绘制整张背景，不需要透明窗口或更改窗口样式。
#[cfg(target_os = "macos")]
pub fn clear_webview_background(window: &tauri::WebviewWindow) {
    if enabled() {
        let _ = window
            .as_ref()
            .set_background_color(Some(tauri::window::Color(0, 0, 0, 0)));
    }
}

#[cfg(target_os = "macos")]
pub fn output(app: &tauri::AppHandle) -> Option<Arc<dyn NativeVideo>> {
    if !enabled() {
        return None;
    }
    let app = app.clone();
    Some(Arc::new(Output {
        slot: Mutex::default(),
        open: Arc::new(move |rect| surface::open(&app, rect)),
    }))
}

trait Renderer {
    fn layout(&mut self, rect: VideoRect);
    fn configure(&mut self, config: &Config) -> bool;
    fn decode(&mut self, bytes: &[u8], pts: u64) -> bool;
    fn draw(&mut self) -> bool;
    /// drawable 的呈现回调计数，不是网络包数或提交的命令缓冲数。
    fn presented(&self) -> Option<u64>;
}

struct Output {
    slot: Mutex<Option<Slot>>,
    open: Arc<dyn Fn(VideoRect) -> Option<Box<dyn Renderer>> + Send + Sync>,
}

struct Slot {
    ch: u32,
    generation: u32,
    live: Arc<AtomicBool>,
    prepared: Arc<AtomicBool>,
    tx: mpsc::SyncSender<Input>,
    budget: Arc<Semaphore>,
    notify: VideoNotify,
}

enum Input {
    Layout(VideoRect),
    Frame(VideoHeader, Vec<u8>, OwnedSemaphorePermit),
}

impl Slot {
    fn push(&self, input: Option<Input>) {
        if input.is_some_and(|i| self.tx.try_send(i).is_ok()) {
            return;
        }
        // 不允许无限积压，也不能跳过参考帧继续解后面的增量帧。
        if self.live.swap(false, Ordering::AcqRel) {
            tracing::warn!("Metal input queue stalled, switching to WebCodecs");
            (self.notify)(VideoStatus::Failed);
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.live.store(false, Ordering::Release);
    }
}

impl NativeVideo for Output {
    fn layout(&self, ch: u32, generation: u32, rect: VideoRect, notify: VideoNotify) {
        if !(rect.w > 0.0
            && rect.h > 0.0
            && rect.x >= -0.01
            && rect.y >= -0.01
            && rect.x + rect.w <= 1.01
            && rect.y + rect.h <= 1.01)
        {
            self.close(ch);
            notify(VideoStatus::Failed);
            return;
        }
        let mut slot = self.slot.lock().unwrap();
        if let Some(current) = slot.as_ref()
            && (current.ch, current.generation) == (ch, generation)
        {
            current.push(Some(Input::Layout(rect)));
            return;
        }
        *slot = None;
        let (tx, rx) = mpsc::sync_channel(24);
        let live = Arc::new(AtomicBool::new(true));
        let prepared = Arc::new(AtomicBool::new(false));
        let ready = prepared.clone();
        let running = live.clone();
        let report = notify.clone();
        let open = self.open.clone();
        let result = std::thread::Builder::new()
            .name("airhand-metal".into())
            .spawn(move || {
                if !running.load(Ordering::Acquire) {
                    return;
                }
                let Some(mut renderer) = open(rect) else {
                    if running.swap(false, Ordering::AcqRel) {
                        report(VideoStatus::Failed);
                    }
                    return;
                };
                if !running.load(Ordering::Acquire) {
                    return;
                }
                // 首次编译管线可能比在途窗口还慢。准备好才接管，之前 Worker 照常解码和确认。
                ready.store(true, Ordering::Release);
                report(VideoStatus::Prepared);
                if let Err(why) = play(&mut *renderer, rx, &running, &report)
                    && running.swap(false, Ordering::AcqRel)
                {
                    tracing::warn!("Metal: {why}, switching to WebCodecs");
                    report(VideoStatus::Failed);
                }
            });
        if result.is_err() {
            notify(VideoStatus::Failed);
            return;
        }
        *slot = Some(Slot {
            ch,
            generation,
            live,
            prepared,
            tx,
            notify,
            budget: Arc::new(Semaphore::new(media::MAX_VIDEO_PACKET)),
        });
    }

    fn close(&self, ch: u32) {
        let mut slot = self.slot.lock().unwrap();
        if slot.as_ref().is_some_and(|s| s.ch == ch) {
            *slot = None;
        }
    }

    fn submit(&self, ch: u32, header: &VideoHeader, packet: Vec<u8>) -> Result<(), Vec<u8>> {
        let slot = self.slot.lock().unwrap();
        let Some(s) = slot.as_ref().filter(|s| {
            s.ch == ch && s.live.load(Ordering::Acquire) && s.prepared.load(Ordering::Acquire)
        }) else {
            return Err(packet);
        };
        let permit = s.budget.clone().try_acquire_many_owned(packet.len() as u32);
        s.push(permit.ok().map(|p| Input::Frame(*header, packet, p)));
        Ok(())
    }
}

struct Config {
    codec: Codec,
    width: u16,
    height: u16,
    parameters: sample::Parameters,
}

fn play(
    renderer: &mut dyn Renderer,
    rx: mpsc::Receiver<Input>,
    running: &AtomicBool,
    report: &VideoNotify,
) -> Result<(), &'static str> {
    let mut config: Option<Config> = None;
    let mut decode_ms = 0.0;
    let mut presented = 0;
    let mut observed = 0;
    let mut last_report = Instant::now();
    let mut last_draw = Instant::now();
    let mut waiting = None;
    let mut next = None;
    while running.load(Ordering::Acquire) {
        let item = next
            .take()
            .map(Ok)
            .unwrap_or_else(|| rx.recv_timeout(Duration::from_millis(250)));
        let update = item.is_ok();
        let mut changed = false;
        match item {
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
            Err(mpsc::RecvTimeoutError::Timeout) => (),
            Ok(Input::Layout(rect)) => renderer.layout(rect),
            Ok(Input::Frame(h, packet, _permit)) => {
                if config.is_none() && !h.key {
                    continue; // 接管时还在路上的增量帧
                }
                let data = media::payload(&packet).ok_or("invalid video packet")?;
                let sample = sample::parse(h.codec, data).ok_or("invalid bitstream")?;
                if h.key {
                    let new = Config {
                        codec: h.codec,
                        width: h.width,
                        height: h.height,
                        parameters: sample.parameters,
                    };
                    // 后续 IDR 可以省去相同的参数集；换格式或尺寸后不能沿用。
                    let unchanged = config.as_ref().is_some_and(|c| {
                        (c.codec, c.width, c.height) == (h.codec, h.width, h.height)
                            && (new.parameters.iter().all(Vec::is_empty)
                                || c.parameters == new.parameters)
                    });
                    if !unchanged {
                        if !renderer.configure(&new) {
                            return Err("unsupported decoder configuration");
                        }
                        config = Some(new);
                        changed = true;
                    }
                } else if config
                    .as_ref()
                    .is_none_or(|c| (c.codec, c.width, c.height) != (h.codec, h.width, h.height))
                {
                    return Err("format change without a keyframe");
                }
                let start = Instant::now();
                if !renderer.decode(&sample.bytes, h.capture_us) {
                    return Err("VideoToolbox decode failed");
                }
                let ms = start.elapsed().as_secs_f32() * 1000.0;
                decode_ms = if decode_ms == 0.0 {
                    ms
                } else {
                    decode_ms * 0.9 + ms * 0.1
                };
            }
        }
        if !running.load(Ordering::Acquire) {
            break;
        }
        next = rx.try_recv().ok();
        // 一次来了好几帧：解码保留参考关系，只画最新的，不为旧帧等待 drawable。
        if let Some(c) = &config
            && update
            && (changed || next.is_none() || last_draw.elapsed() >= Duration::from_millis(8))
        {
            if !renderer.draw() {
                return Err("Metal draw failed");
            }
            last_draw = Instant::now();
            waiting.get_or_insert(last_draw);
            if changed {
                // 先提交首帧，再让网页露出原生层。不能等 presented 回调才取消遮挡：
                // 合成器有权丢弃被完全挡住的 drawable。
                report(VideoStatus::Ready {
                    width: c.width,
                    height: c.height,
                });
            }
        }
        let count = renderer.presented().ok_or("Metal command failed")?;
        if count != observed {
            observed = count;
            waiting = None;
        }
        if waiting.is_some_and(|t: Instant| t.elapsed() > Duration::from_secs(2)) {
            return Err("no drawable presented");
        }
        let dt = last_report.elapsed().as_secs_f32();
        if dt >= 1.0 {
            report(VideoStatus::Stats {
                decode_ms,
                presented_fps: (count - presented) as f32 / dt,
            });
            last_report = Instant::now();
            presented = count;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct Fake {
        configurations: Arc<AtomicUsize>,
        draws: u64,
    }

    impl Renderer for Fake {
        fn layout(&mut self, _: VideoRect) {}

        fn configure(&mut self, config: &Config) -> bool {
            self.configurations.fetch_add(1, Ordering::Relaxed);
            config.parameters[0] == [0x67, 1] && config.parameters[1] == [0x68, 2]
        }

        fn decode(&mut self, bytes: &[u8], _: u64) -> bool {
            bytes == [0, 0, 0, 2, 0x65, 3]
        }

        fn draw(&mut self) -> bool {
            self.draws += 1;
            true
        }

        fn presented(&self) -> Option<u64> {
            Some(self.draws)
        }
    }

    const RECT: VideoRect = VideoRect {
        x: 0.,
        y: 0.,
        w: 1.,
        h: 1.,
    };

    #[test]
    fn only_the_active_channel_is_taken_and_decoder_failure_releases_it() {
        let (tx, rx) = mpsc::channel();
        let notify: VideoNotify = Arc::new(move |s| {
            let _ = tx.send(s);
        });
        let event = || rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let configs = Arc::new(AtomicUsize::new(0));
        let count = configs.clone();
        let output = Output {
            slot: Mutex::default(),
            open: Arc::new(move |_| {
                Some(Box::new(Fake {
                    configurations: count.clone(),
                    draws: 0,
                }))
            }),
        };
        let key = VideoHeader {
            key: true,
            width: 1920,
            height: 1080,
            ..Default::default()
        };
        let send = |ch, header: VideoHeader| {
            let mut packet = header.encode().to_vec();
            packet.extend_from_slice(&[0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 2, 0, 0, 0, 1, 0x65, 3]);
            output.submit(ch, &header, packet)
        };
        assert!(send(1, key).is_err());
        output.layout(1, 1, RECT, notify.clone());
        assert!(matches!(event(), VideoStatus::Prepared));
        assert!(send(2, key).is_err());
        // 切换时收到的增量帧只确认；新关键帧才开始解码。
        let delta = VideoHeader {
            key: false,
            reference: Some(5),
            ..key
        };
        output.submit(1, &delta, delta.encode().to_vec()).unwrap();
        send(1, key).unwrap();
        assert!(matches!(
            event(),
            VideoStatus::Ready {
                width: 1920,
                height: 1080
            }
        ));
        output.layout(1, 1, RECT, notify.clone());
        output.close(2);
        send(1, key).unwrap();
        send(1, delta).unwrap(); // 带 TLV 的长头
        send(
            1,
            VideoHeader {
                width: 1280,
                height: 720,
                ..key
            },
        )
        .unwrap();
        assert!(matches!(
            event(),
            VideoStatus::Ready {
                width: 1280,
                height: 720
            }
        ));
        assert_eq!(configs.load(Ordering::Relaxed), 2);
        output.submit(1, &key, key.encode().to_vec()).unwrap();
        assert!(matches!(event(), VideoStatus::Failed));
        assert!(send(1, key).is_err());
        output.layout(1, 2, RECT, notify);
        assert!(matches!(event(), VideoStatus::Prepared));
        output.close(1);
        assert!(send(1, key).is_err());
    }

    #[test]
    fn bounded_queue_does_not_block_the_network_or_repeat_failure() {
        let (tx, _rx) = mpsc::sync_channel(1);
        let (events, rx) = mpsc::channel();
        let slot = Slot {
            ch: 7,
            generation: 1,
            live: Arc::new(AtomicBool::new(true)),
            prepared: Arc::new(AtomicBool::new(true)),
            tx,
            budget: Arc::new(Semaphore::new(1)),
            notify: Arc::new(move |s| events.send(s).unwrap()),
        };
        slot.push(Some(Input::Layout(RECT)));
        slot.push(Some(Input::Layout(RECT)));
        slot.push(None);
        assert!(!slot.live.load(Ordering::Relaxed));
        assert!(matches!(rx.try_recv(), Ok(VideoStatus::Failed)));
        assert!(rx.try_recv().is_err());
    }
}
