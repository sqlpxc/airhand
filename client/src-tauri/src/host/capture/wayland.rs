//! xdg-desktop-portal ScreenCast 的 PipeWire 画面采集。

use std::{
    cell::RefCell,
    io::Cursor,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use airhand_proto::session::CursorVisibility;
use anyhow::{Context, Result, anyhow, bail};
use pipewire as pw;
use pw::{properties::properties, spa};

use super::{CaptureUpdate, Capturer, FramePool};
use crate::host::wayland::PortalSession;

struct RawFrame {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
    captured: Instant,
}

#[derive(Default)]
struct Pending {
    frame: Option<RawFrame>,
    error: Option<String>,
}

struct UserData {
    format: spa::param::video::VideoInfoRaw,
    pending: Rc<RefCell<Pending>>,
}

pub(super) struct WaylandCapturer {
    // 这些对象按依赖顺序释放：listener -> stream -> core -> context -> mainloop。
    _listener: pw::stream::StreamListener<UserData>,
    _stream: pw::stream::StreamRc,
    _core: pw::core::CoreRc,
    _context: pw::context::ContextRc,
    mainloop: pw::main_loop::MainLoopRc,
    portal: Arc<PortalSession>,
    pending: Rc<RefCell<Pending>>,
    cursor_announced: bool,
}

impl WaylandCapturer {
    pub(super) fn open(index: u8) -> Result<Self> {
        let portal = crate::host::wayland::session()?;
        let display = portal
            .displays()
            .into_iter()
            .find(|display| display.index == index)
            .ok_or_else(|| anyhow!("Wayland display {index} is no longer available"))?;
        let (node, fd) = match portal.pipewire(index) {
            Ok(remote) => remote,
            Err(error) => {
                crate::host::wayland::invalidate(&portal, format!("{error:#}"));
                return Err(error);
            }
        };

        pw::init();
        let mainloop =
            pw::main_loop::MainLoopRc::new(None).context("creating the PipeWire main loop")?;
        let context = pw::context::ContextRc::new(&mainloop, None)
            .context("creating the PipeWire context")?;
        let core = context
            .connect_fd_rc(fd, None)
            .context("connecting to the portal PipeWire remote")?;
        let stream = pw::stream::StreamRc::new(
            core.clone(),
            "Airhand Wayland screen capture",
            properties! {
                *pw::keys::MEDIA_TYPE => "Video",
                *pw::keys::MEDIA_CATEGORY => "Capture",
                *pw::keys::MEDIA_ROLE => "Screen",
            },
        )
        .context("creating the PipeWire capture stream")?;

        let pending = Rc::new(RefCell::new(Pending::default()));
        let listener = stream
            .add_local_listener_with_user_data(UserData {
                format: Default::default(),
                pending: pending.clone(),
            })
            .state_changed(|_, data, _, state| {
                if let pw::stream::StreamState::Error(error) = state {
                    data.pending.borrow_mut().error = Some(error);
                }
            })
            .param_changed(|_, data, id, param| {
                if id != spa::param::ParamType::Format.as_raw() {
                    return;
                }
                let Some(param) = param else { return };
                if spa::param::format_utils::parse_format(param).is_ok_and(|(ty, subtype)| {
                    ty == spa::param::format::MediaType::Video
                        && subtype == spa::param::format::MediaSubtype::Raw
                }) && let Err(error) = data.format.parse(param)
                {
                    data.pending.borrow_mut().error =
                        Some(format!("can't parse the PipeWire video format: {error:?}"));
                }
            })
            .process(|stream, data| {
                let Some(mut buffer) = stream.dequeue_buffer() else {
                    return;
                };
                let Some(plane) = buffer.datas_mut().first_mut() else {
                    return;
                };
                match copy_frame(data.format, plane) {
                    Ok(frame) => data.pending.borrow_mut().frame = Some(frame),
                    Err(error) => data.pending.borrow_mut().error = Some(error.to_string()),
                }
            })
            .register()
            .context("registering the PipeWire stream listener")?;

        let values = format_params(display.width, display.height)?;
        let mut params = [spa::pod::Pod::from_bytes(&values)
            .ok_or_else(|| anyhow!("building the PipeWire format parameter"))?];
        stream
            .connect(
                spa::utils::Direction::Input,
                Some(node),
                pw::stream::StreamFlags::AUTOCONNECT
                    | pw::stream::StreamFlags::MAP_BUFFERS
                    | pw::stream::StreamFlags::DONT_RECONNECT,
                &mut params,
            )
            .context("connecting the PipeWire screen stream")?;

        Ok(Self {
            _listener: listener,
            _stream: stream,
            _core: core,
            _context: context,
            mainloop,
            portal,
            pending,
            cursor_announced: false,
        })
    }
}

impl Capturer for WaylandCapturer {
    fn next(
        &mut self,
        timeout: Duration,
        pool: &mut FramePool,
        _draw: bool,
    ) -> Result<CaptureUpdate> {
        self.mainloop
            .loop_()
            .iterate(pw::loop_::Timeout::Finite(timeout));
        let mut pending = self.pending.borrow_mut();
        if let Some(error) = pending.error.take() {
            crate::host::wayland::invalidate(&self.portal, error.clone());
            bail!("the Wayland PipeWire stream failed ({error})");
        }
        let frame = pending.frame.take().map(|raw| {
            let mut frame = pool.checkout(raw.width, raw.height);
            let target = Arc::get_mut(&mut frame).expect("newly checked out frame is unique");
            target.pixels_mut().copy_from_slice(&raw.pixels);
            target.captured = raw.captured;
            pool.keep(&frame);
            frame
        });
        let cursor_visibility = (!self.cursor_announced).then_some(CursorVisibility::Shown);
        self.cursor_announced = true;
        Ok(CaptureUpdate {
            frame,
            cursor_visibility,
            ..CaptureUpdate::default()
        })
    }
}

fn format_params(width: u32, height: u32) -> Result<Vec<u8>> {
    let object = spa::pod::object!(
        spa::utils::SpaTypes::ObjectParamFormat,
        spa::param::ParamType::EnumFormat,
        spa::pod::property!(
            spa::param::format::FormatProperties::MediaType,
            Id,
            spa::param::format::MediaType::Video
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::MediaSubtype,
            Id,
            spa::param::format::MediaSubtype::Raw
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            spa::param::video::VideoFormat::BGRx,
            spa::param::video::VideoFormat::BGRx,
            spa::param::video::VideoFormat::BGRA,
            spa::param::video::VideoFormat::RGBx,
            spa::param::video::VideoFormat::RGBA
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            spa::utils::Rectangle { width, height },
            spa::utils::Rectangle {
                width: 1,
                height: 1
            },
            spa::utils::Rectangle {
                width: 16_384,
                height: 16_384
            }
        )
    );
    Ok(spa::pod::serialize::PodSerializer::serialize(
        Cursor::new(Vec::new()),
        &spa::pod::Value::Object(object),
    )
    .context("serializing the PipeWire format parameter")?
    .0
    .into_inner())
}

fn copy_frame(
    format: spa::param::video::VideoInfoRaw,
    plane: &mut spa::buffer::Data,
) -> Result<RawFrame> {
    let size = format.size();
    let (width, height) = (size.width, size.height);
    if width == 0 || height == 0 {
        bail!("the PipeWire stream has no video format yet");
    }
    let pixel_format = format.format();
    if !matches!(
        pixel_format,
        spa::param::video::VideoFormat::BGRx
            | spa::param::video::VideoFormat::BGRA
            | spa::param::video::VideoFormat::RGBx
            | spa::param::video::VideoFormat::RGBA
    ) {
        bail!("unsupported PipeWire video format {pixel_format:?}");
    }
    let chunk = plane.chunk();
    let (offset, stride, chunk_size) = (
        i64::from(chunk.offset()),
        i64::from(chunk.stride()),
        usize::try_from(chunk.size()).unwrap_or(usize::MAX),
    );
    if stride == 0 || stride.unsigned_abs() < u64::from(width) * 4 {
        bail!("invalid PipeWire video stride {stride}");
    }
    let data = plane
        .data()
        .ok_or_else(|| anyhow!("the PipeWire video buffer is not mapped"))?;
    let pixels = copy_rows(
        pixel_format,
        width,
        height,
        data,
        offset,
        stride,
        chunk_size,
    )?;
    Ok(RawFrame {
        width,
        height,
        pixels,
        captured: Instant::now(),
    })
}

fn copy_rows(
    pixel_format: spa::param::video::VideoFormat,
    width: u32,
    height: u32,
    data: &[u8],
    offset: i64,
    stride: i64,
    chunk_size: usize,
) -> Result<Vec<u8>> {
    let available = data
        .len()
        .min(chunk_size.saturating_add(offset.max(0) as usize));
    let mut pixels = vec![0; width as usize * height as usize * 4];
    for y in 0..height as usize {
        let start = offset + stride * y as i64;
        let start = usize::try_from(start).context("negative PipeWire row offset")?;
        let end = start
            .checked_add(width as usize * 4)
            .ok_or_else(|| anyhow!("PipeWire row size overflow"))?;
        if end > available {
            bail!("the PipeWire video buffer is shorter than its format");
        }
        let source = &data[start..end];
        let target = &mut pixels[y * width as usize * 4..(y + 1) * width as usize * 4];
        if matches!(
            pixel_format,
            spa::param::video::VideoFormat::BGRx | spa::param::video::VideoFormat::BGRA
        ) {
            target.copy_from_slice(source);
        } else {
            let (source, source_remainder) = source.as_chunks::<4>();
            let (target, target_remainder) = target.as_chunks_mut::<4>();
            debug_assert!(source_remainder.is_empty() && target_remainder.is_empty());
            for (source, target) in source.iter().zip(target) {
                *target = [source[2], source[1], source[0], source[3]];
            }
        }
    }
    Ok(pixels)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_padded_bgrx_rows_without_padding() {
        let source = [
            1, 2, 3, 4, 5, 6, 7, 8, 99, 99, 99, 99, 9, 10, 11, 12, 13, 14, 15, 16, 99, 99, 99, 99,
        ];
        let pixels = copy_rows(
            spa::param::video::VideoFormat::BGRx,
            2,
            2,
            &source,
            0,
            12,
            source.len(),
        )
        .unwrap();
        assert_eq!(
            pixels,
            [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]
        );
    }

    #[test]
    fn converts_rgbx_to_bgra_and_handles_bottom_up_rows() {
        let source = [9, 8, 7, 6, 3, 2, 1, 0];
        let pixels = copy_rows(
            spa::param::video::VideoFormat::RGBx,
            1,
            2,
            &source,
            4,
            -4,
            source.len(),
        )
        .unwrap();
        assert_eq!(pixels, [1, 2, 3, 0, 7, 8, 9, 6]);
    }

    #[test]
    fn rejects_rows_outside_the_mapped_pipewire_buffer() {
        let error = copy_rows(
            spa::param::video::VideoFormat::BGRx,
            2,
            2,
            &[0; 12],
            0,
            8,
            12,
        )
        .unwrap_err();
        assert!(error.to_string().contains("shorter"));
    }

    /// 在真实 Wayland 会话中打开、关闭并重新打开屏幕共享，验证两次都能收到首帧。
    /// `cargo test --lib wayland_portal_capture -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn wayland_portal_capture() {
        assert!(crate::host::x11::is_wayland_session());
        for round in 1..=2 {
            eprintln!("Wayland capture attempt {round}");
            crate::host::wayland::begin_session();
            let result = first_frame();
            crate::host::wayland::end_session();
            result.unwrap_or_else(|error| panic!("Wayland capture attempt {round}: {error:#}"));
            if round == 1 {
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    }

    fn first_frame() -> Result<()> {
        let displays = crate::host::wayland::displays()?;
        let display = displays
            .first()
            .context("the portal returned no displays")?;
        let mut capture = WaylandCapturer::open(display.index)?;
        let mut pool = FramePool::default();
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            let update = capture.next(Duration::from_millis(250), &mut pool, false)?;
            if let Some(frame) = update.frame {
                assert!(frame.width > 0 && frame.height > 0);
                assert_eq!(
                    frame.pixels().unwrap().len(),
                    frame.width as usize * frame.height as usize * 4
                );
                return Ok(());
            }
        }
        bail!("the Wayland portal produced no frame within 10 seconds");
    }
}
