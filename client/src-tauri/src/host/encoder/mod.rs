//! 视频编码。
//!
//! * **硬件编码**（优先）：Windows Media Foundation 硬件 MFT（NVENC / Quick Sync / AMF），
//!   支持 H.264 / H.265 / AV1；macOS VideoToolbox，支持 H.264 / H.265。几乎不占用 CPU；
//! * **软件编码**（兜底）：OpenH264 屏幕内容模式。
//!
//! 被控端只在画面变化时才编码，静止画面完全不占带宽。
//!
//! # 画面怎么到编码器
//!
//! * **GPU 零拷贝**（硬件编码、画面在 GPU 上时）：画面不离开显卡。Windows 用 `ID3D11VideoProcessor` 缩放并转成 NV12，
//!   `MFCreateDXGISurfaceBuffer` 直接交给硬件 MFT（见 mf.rs）；macOS 的 ScreenCaptureKit 采集时就按编码尺寸输出 NV12，
//!   `CVPixelBuffer` 原样交给 VideoToolbox（见 vt.rs、`capture/sck.rs`）。省掉了读回、大块拷贝、CPU 缩放和色彩转换
//!   （4K、Retina 屏上这些加起来每帧十几毫秒）；
//! * **CPU 回退**：软件编码、Linux 或显卡不支持零拷贝时，读出 BGRA，按需缩放并转换成 YUV 4:2:0。

#[cfg(windows)]
mod mf;
#[cfg(windows)]
mod nv12_shader;
#[cfg(windows)]
mod nvidia_diagnostic;
#[cfg(windows)]
pub use nvidia_diagnostic::nvidia_performance_test;
#[cfg(windows)]
pub use nvidia_diagnostic::nvidia_self_test;
mod software;
#[cfg(target_os = "macos")]
mod vt;

use std::sync::OnceLock;

use airhand_proto::session::{Codec, EncoderInfo, Notice, QualitySettings};
use anyhow::{Context, Result, anyhow, bail};
use fast_image_resize as fir;
use tracing::info;
#[cfg(any(windows, target_os = "macos"))]
use tracing::warn;

use super::capture::{Frame, GpuFrame};

/// 硬件编码器普遍支持的最大分辨率（同时也是 OpenH264 Level 5.2 的上限）
const MAX_LONG: u32 = 3840;
const MAX_SHORT: u32 = 2160;

/// 缩放时每条至少这么多行：太小的画面分条不划算
const MIN_STRIPE_ROWS: u32 = 128;

/// 缩放分成几条同时做（编码线程自己做其中一条）：一半的核，最多 4 条。
///
/// 缩放在每一帧的关键路径上（采集 → 缩放 → 色彩转换 → 编码 → 发送），省下的时间直接就是每帧的延迟。
/// 实测 Apple M1、30 fps、2880×1800 → 1728×1080：单线程约 18.5 ms，分 4 条约 9 ms；
/// 代价是 CPU 总时间多出约 80%（多出来的核频率低一些，有的落在能效核上）。只在画面变化、需要缩放时才有
fn resize_threads() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| {
        std::thread::available_parallelism()
            .map_or(1, |n| n.get() / 2)
            .clamp(1, 4)
    })
}

/// 把 `src` 缩放进 `dst`（紧密排列的 `w`×`h` BGRA）：按输出的行分成几条，每条用自己的缩放器同时缩放。
///
/// 每条只裁出对应的源区域，卷积仍然会用到区域外的像素，所以结果与整幅缩放逐像素相同
///（见测试 `striped_resize_matches_whole`）。
fn resize_striped(
    src: &fir::images::ImageRef,
    (src_w, src_h): (u32, u32),
    dst: &mut [u8],
    (w, h): (u32, u32),
    resizers: &mut [fir::Resizer],
) -> Result<()> {
    let n = (resizers.len() as u32).min(h / MIN_STRIPE_ROWS).max(1);
    let rows = h.div_ceil(n);
    let scale = src_h as f64 / h as f64;
    let job = |r: &mut fir::Resizer, y0: u32, band: &mut [u8]| -> Result<()> {
        let rows = (band.len() / (w as usize * 4)) as u32;
        let mut img = fir::images::Image::from_slice_u8(w, rows, band, fir::PixelType::U8x4)
            .map_err(|e| anyhow!("invalid target image: {e}"))?;
        let opts = fir::ResizeOptions::new()
            .resize_alg(fir::ResizeAlg::Convolution(fir::FilterType::CatmullRom))
            .use_alpha(false)
            .crop(0.0, y0 as f64 * scale, src_w as f64, rows as f64 * scale);
        r.resize(src, &mut img, &opts).context("scaling failed")
    };
    let job = &job;
    let mut bands = dst
        .chunks_mut((rows * w * 4) as usize)
        .zip(resizers.iter_mut())
        .enumerate();
    let Some((_, (first, first_resizer))) = bands.next() else {
        return Ok(());
    };
    std::thread::scope(|s| {
        let others: Vec<_> = bands
            .map(|(i, (band, r))| {
                s.spawn(move || {
                    super::capture::raise_priority();
                    job(r, i as u32 * rows, band)
                })
            })
            .collect();
        let mine = job(first_resizer, 0, first);
        for t in others {
            t.join()
                .map_err(|_| anyhow!("a scaling thread panicked"))??;
        }
        mine
    })
}

#[derive(Default)]
pub struct EncodedFrame {
    pub data: Vec<u8>,
    pub key: bool,
    /// 编码器报告的长期参考帧（只有 [`VideoEncoder::ltr_slots`] 不为 0 的编码器才有）
    pub ltr: Option<LtrReport>,
}

/// 下一帧的长期参考帧控制（见 `airhand_link::refs`）。只对 [`VideoEncoder::ltr_slots`] 不为 0 的编码器有意义，
/// 编完那一帧就失效
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LtrControl {
    /// 把这一帧标成长期参考帧，放进这个槽位（替换掉槽位里原来的）
    pub mark: Option<u8>,
    /// 这一帧只参考这个槽位里的长期参考帧；之后的帧也不再参考这一帧之前的短期参考帧、别的槽位
    /// （参考帧失效：它们控制端可能没有）
    pub recover: Option<u8>,
}

/// 编码器报告的这一帧的长期参考帧（编码器在关键帧之后可能自己标几帧）
pub use airhand_link::refs::LtrReport;

pub trait VideoEncoder {
    fn info(&self) -> &EncoderInfo;
    /// 运行时调整码率（不重建编码器、不产生关键帧）。
    fn set_bitrate(&mut self, kbps: u32);
    /// 能控制几个长期参考帧的槽位（0：不能，丢了帧只能编关键帧，见 `airhand_link::refs`）
    fn ltr_slots(&self) -> u8 {
        0
    }
    /// 下一帧的长期参考帧控制（[`Self::ltr_slots`] 为 0 时不用调用）
    fn set_ltr(&mut self, _ctl: LtrControl) {}
    /// 编码一帧 BGRA（尺寸已经等于输出尺寸，stride = width * 4）。
    fn encode(&mut self, bgra: &[u8], force_key: bool) -> Result<Option<EncodedFrame>>;
    /// 这个编码器直接编码 GPU 上的画面（[`Self::encode_gpu`]）。是的话只会收到同一路采集的画面
    fn takes_gpu(&self) -> bool {
        false
    }
    fn gpu_zero_copy(&self) -> bool {
        self.takes_gpu()
    }
    fn gpu_nv12_readback(&self) -> bool {
        false
    }
    fn gpu_shader_readback(&self) -> bool {
        false
    }
    /// 编码 GPU 上的一帧：尺寸是采集的尺寸，编码器自己在 GPU 上缩放、转换颜色
    fn encode_gpu(&mut self, _frame: &GpuFrame, _force_key: bool) -> Result<Option<EncodedFrame>> {
        bail!("this encoder only takes frames in memory")
    }
}

fn crop_only((src_w, src_h): (u32, u32), (w, h): (u32, u32)) -> bool {
    src_w >= w && src_h >= h && src_w - w <= 1 && src_h - h <= 1
}

/// 根据短边上限计算输出分辨率（偶数、不超过编码器上限）。`max_short = 0` 表示不限制。
pub fn target_size(src_w: u32, src_h: u32, max_short: u16) -> (u32, u32) {
    let (mut w, mut h) = (src_w as f64, src_h as f64);
    let short = w.min(h);
    if max_short > 0 && short > max_short as f64 {
        let f = max_short as f64 / short;
        w *= f;
        h *= f;
    }
    let (max_w, max_h) = if w >= h {
        (MAX_LONG, MAX_SHORT)
    } else {
        (MAX_SHORT, MAX_LONG)
    };
    let f = (max_w as f64 / w).min(max_h as f64 / h).min(1.0);
    w *= f;
    h *= f;
    let even = |v: f64| ((v.round() as u32) & !1).max(64);
    (even(w), even(h))
}

/// 被控端支持的编码格式（H.264 永远可用，其余取决于是否有硬件编码器）。
pub fn available_codecs() -> Vec<Codec> {
    static CACHE: OnceLock<Vec<Codec>> = OnceLock::new();
    CACHE
        .get_or_init(|| {
            #[allow(unused_mut)]
            let mut list = vec![Codec::H264];
            #[cfg(any(windows, target_os = "macos"))]
            for c in [Codec::H265, Codec::AV1] {
                if has_hardware(c) {
                    list.push(c);
                }
            }
            info!(?list, "available codecs");
            list
        })
        .clone()
}

/// 会话开始时要告诉控制端的、和编码有关的情况：Windows 被标记成了 Windows To Go，因此一个硬件编码器也列不出来
/// （[`Notice::WindowsToGo`]，控制端提示怎么办）。和 [`available_codecs`] 一样只算一次：要重启才会变
pub fn environment_notice() -> Option<Notice> {
    #[cfg(windows)]
    {
        static HIDDEN: OnceLock<bool> = OnceLock::new();
        let hidden = *HIDDEN.get_or_init(|| {
            // 有硬件编码器的话就没受影响（哪天 Windows 不再这样了也不乱报）
            let hidden = mf::windows_to_go() && !mf::has_hardware(Codec::H264);
            if hidden {
                warn!(
                    "Windows is marked as Windows To Go (HKLM\\SYSTEM\\CurrentControlSet\\Control\\PortableOperatingSystem), \
                     so Media Foundation lists no hardware encoders: software encoding only"
                );
            }
            hidden
        });
        hidden.then_some(Notice::WindowsToGo)
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Windows 被标记成了 Windows To Go，用不了硬件编码（见 `mf::windows_to_go`）。只读注册表，托盘建菜单时也能马上用
#[cfg(windows)]
pub fn windows_to_go() -> bool {
    mf::windows_to_go()
}

#[cfg(windows)]
fn has_hardware(codec: Codec) -> bool {
    mf::has_preferred_hardware(codec)
}

#[cfg(target_os = "macos")]
fn has_hardware(codec: Codec) -> bool {
    vt::has_hardware(codec)
}

#[cfg(windows)]
fn hardware_encoder(
    codec: Codec,
    (w, h): (u32, u32),
    fps: u8,
    kbps: u32,
    gpu: Option<&GpuFrame>,
) -> Result<Box<dyn VideoEncoder>> {
    Ok(Box::new(mf::MfEncoder::new(codec, w, h, fps, kbps, gpu)?))
}

#[cfg(target_os = "macos")]
fn hardware_encoder(
    codec: Codec,
    (w, h): (u32, u32),
    fps: u8,
    kbps: u32,
    gpu: Option<&GpuFrame>,
) -> Result<Box<dyn VideoEncoder>> {
    Ok(Box::new(vt::VtEncoder::new(codec, w, h, fps, kbps, gpu)?))
}

/// 缩放 + 编码。持有可复用的缩放缓冲区。
pub struct Encoder {
    inner: Box<dyn VideoEncoder>,
    /// 每条一个（见 [`resize_striped`]），缓冲区逐帧复用
    resizers: Vec<fir::Resizer>,
    scaled: Vec<u8>,
    src_w: u32,
    src_h: u32,
    fps: u8,
    max_short: u16,
    codec: Codec,
    /// 创建时画面来自哪一路 GPU 采集（[`GpuFrame::source`]）。采集重新打开了就重建：
    /// GPU 零拷贝的编码器只能处理创建时那个设备上的画面，内存里的编码器也趁这个机会试试 GPU 零拷贝
    source: Option<u64>,
    /// 接收采集 GPU 的纹理（包括缩放后读回 NV12 的跨显卡路径）。
    gpu: bool,
    /// Foreign-adapter BGRA upload; NVIDIA performs scaling and NV12 conversion.
    /// Kept separate from capture-GPU texture input.
    #[cfg(windows)]
    upload: Option<GpuFrame>,
}

impl Encoder {
    /// 为 `frame` 这样的画面创建编码器：按"请求的格式硬件 → H.264 硬件 → OpenH264"顺序尝试。
    /// 画面在 GPU 上且 `allow_gpu` 时，硬件编码器先试 GPU 零拷贝（见模块说明）。
    ///
    /// 格式的优先级（AV1 > HEVC > H.264）由控制端按双方都支持的格式来选（见 [`available_codecs`]），
    /// 这里不自作主张改用别的高效格式：控制端不一定能解码，只有 H.264 是双方都一定支持的。
    pub fn new(
        frame: &Frame,
        s: &QualitySettings,
        kbps: u32,
        allow_hw: bool,
        allow_gpu: bool,
    ) -> Result<Self> {
        let started = std::time::Instant::now();
        let (src_w, src_h) = (frame.width, frame.height);
        let (w, h) = target_size(src_w, src_h, s.max_short);
        let gpu = frame.gpu.as_ref().filter(|_| allow_gpu);
        #[allow(unused_mut)]
        let mut inner: Option<Box<dyn VideoEncoder>> = None;
        #[cfg(windows)]
        let mut upload = None;

        #[cfg(any(windows, target_os = "macos"))]
        if allow_hw {
            let mut order = vec![s.codec];
            if s.codec != Codec::H264 {
                order.push(Codec::H264);
            }
            for codec in order {
                if codec != Codec::H264 && !available_codecs().contains(&codec) {
                    continue;
                }
                #[cfg(windows)]
                if allow_gpu && s.fps > 60 && crate::config::settings().encoder_vendor == "nvidia" {
                    match mf::MfEncoder::new_nvidia_processing(
                        codec,
                        (w, h),
                        (src_w, src_h),
                        s.fps,
                        kbps,
                        gpu,
                    ) {
                        Ok((e, texture)) => {
                            upload = texture;
                            inner = Some(Box::new(e));
                            break;
                        }
                        Err(e) => warn!(
                            ?codec,
                            "NVIDIA video processing unavailable; trying existing paths: {e:#}"
                        ),
                    }
                }
                match hardware_encoder(codec, (w, h), s.fps, kbps, gpu) {
                    Ok(e) => {
                        inner = Some(e);
                        break;
                    }
                    Err(e) => warn!(?codec, "hardware encoder unavailable: {e:#}"),
                }
            }
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        let _ = (allow_hw, gpu);

        let inner = match inner {
            Some(e) => e,
            None => {
                Box::new(software::OpenH264Encoder::new(w, h, s.fps, kbps).context("OpenH264")?)
            }
        };
        #[cfg(windows)]
        let zero_copy = upload.is_none();
        #[cfg(not(windows))]
        let zero_copy = true;
        let gpu = gpu.is_some() && inner.takes_gpu() && zero_copy;
        let i = inner.info();
        let took_ms = started.elapsed().as_millis() as u64;
        info!(encoder = %i.name, hw = i.hardware, gpu_input = gpu,
            zero_copy = gpu && inner.gpu_zero_copy(),
            nv12_readback = inner.gpu_nv12_readback(),
            codec = ?i.codec, src_w, src_h, w, h, kbps, took_ms, "encoder created");
        Ok(Self {
            inner,
            resizers: (0..resize_threads()).map(|_| fir::Resizer::new()).collect(),
            scaled: Vec::new(),
            src_w,
            src_h,
            fps: s.fps,
            max_short: s.max_short,
            codec: s.codec,
            source: frame.gpu.as_ref().map(GpuFrame::source),
            gpu,
            #[cfg(windows)]
            upload,
        })
    }

    /// 画面的尺寸、来源或需要重建编码器的参数发生变化时返回 false。
    pub fn compatible(&self, frame: &Frame, s: &QualitySettings) -> bool {
        self.src_w == frame.width
            && self.src_h == frame.height
            && self.source == frame.gpu.as_ref().map(GpuFrame::source)
            && self.fps == s.fps
            && self.max_short == s.max_short
            && self.codec == s.codec
    }

    pub fn info(&self) -> &EncoderInfo {
        self.inner.info()
    }

    /// 画面不离开显卡（GPU 零拷贝）
    pub fn uses_gpu(&self) -> bool {
        self.gpu && self.inner.gpu_zero_copy()
    }

    #[cfg(windows)]
    pub fn uses_gpu_nv12_readback(&self) -> bool {
        self.inner.gpu_nv12_readback()
    }

    #[cfg(windows)]
    pub fn uses_gpu_shader_readback(&self) -> bool {
        self.inner.gpu_shader_readback()
    }

    /// Includes upload-based processing, so GPU errors can disable that path
    /// without prematurely disabling hardware encoding altogether.
    pub fn uses_gpu_processing(&self) -> bool {
        #[cfg(windows)]
        if self.upload.is_some() {
            return true;
        }
        self.gpu
    }

    #[cfg(windows)]
    pub fn uses_gpu_upload(&self) -> bool {
        self.upload.is_some()
    }

    pub fn set_bitrate(&mut self, kbps: u32) {
        self.inner.set_bitrate(kbps);
    }

    /// 见 [`VideoEncoder::ltr_slots`]
    pub fn ltr_slots(&self) -> u8 {
        self.inner.ltr_slots()
    }

    /// 见 [`VideoEncoder::set_ltr`]
    pub fn set_ltr(&mut self, ctl: LtrControl) {
        self.inner.set_ltr(ctl);
    }

    pub fn encode(&mut self, frame: &Frame, force_key: bool) -> Result<Option<EncodedFrame>> {
        #[cfg(windows)]
        if let Some(upload) = &self.upload {
            anyhow::ensure!(
                (frame.width, frame.height) == (self.src_w, self.src_h),
                "the upload input dimensions changed"
            );
            let pixels = frame.pixels()?;
            unsafe {
                upload.d3d().context().UpdateSubresource(
                    upload.texture(),
                    0,
                    None,
                    pixels.as_ptr().cast(),
                    self.src_w * 4,
                    0,
                );
            }
            return self.inner.encode_gpu(upload, force_key);
        }
        if self.gpu
            && let Some(g) = &frame.gpu
        {
            return self.inner.encode_gpu(g, force_key);
        }
        let (w, h) = (self.inner.info().width, self.inner.info().height);
        let data = frame.pixels()?;
        // 尺寸一致（或仅因奇数尺寸多出 1 像素）时直接使用原图，不缩放
        let crop_only = crop_only((frame.width, frame.height), (w, h));
        let bgra: &[u8] = if crop_only && frame.width == w {
            &data[..(w * h * 4) as usize]
        } else if crop_only {
            // 宽度为奇数：逐行裁掉最后一列
            self.scaled.resize((w * h * 4) as usize, 0);
            let (src_row, dst_row) = (frame.width as usize * 4, w as usize * 4);
            for y in 0..h as usize {
                self.scaled[y * dst_row..(y + 1) * dst_row]
                    .copy_from_slice(&data[y * src_row..y * src_row + dst_row]);
            }
            &self.scaled
        } else {
            let src =
                fir::images::ImageRef::new(frame.width, frame.height, data, fir::PixelType::U8x4)
                    .map_err(|e| anyhow!("invalid source image: {e}"))?;
            self.scaled.resize((w * h * 4) as usize, 0);
            resize_striped(
                &src,
                (frame.width, frame.height),
                &mut self.scaled,
                (w, h),
                &mut self.resizers,
            )?;
            &self.scaled
        };
        self.inner.encode(bgra, force_key)
    }
}

/// 在 Annex-B 码流中查找 NAL 类型（用于判断是否包含参数集 / 关键帧）。
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
pub(crate) fn annexb_nal_types(data: &[u8], hevc: bool) -> impl Iterator<Item = u8> + '_ {
    let mut i = 0usize;
    std::iter::from_fn(move || {
        while i + 3 < data.len() {
            if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
                let b = data[i + 3];
                i += 3;
                return Some(if hevc { (b >> 1) & 0x3f } else { b & 0x1f });
            }
            i += 1;
        }
        None
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(target_size(1920, 1080, 0), (1920, 1080));
        assert_eq!(target_size(1921, 1081, 0), (1920, 1080));
        assert_eq!(target_size(5120, 2880, 0), (3840, 2160));
        assert_eq!(target_size(1440, 2560, 0), (1440, 2560));
        assert_eq!(target_size(3840, 2160, 1080), (1920, 1080));
        assert_eq!(target_size(2560, 1600, 1080), (1728, 1080));
        assert_eq!(target_size(1280, 720, 1080), (1280, 720));
        assert_eq!(target_size(1080, 1920, 720), (720, 1280));
    }

    /// Real NVENC upload -> GPU scale/NV12 -> H264/HEVC -> strict decode.
    /// Odd source dimensions and alternating colors catch stride, stale-texture,
    /// channel-order, and output-size errors that an encoder-name check misses.
    #[cfg(windows)]
    #[test]
    #[ignore = "requires NVIDIA preference, hardware, and ffmpeg"]
    fn nvidia_upload_scales_and_decodes_at_120() {
        super::super::capture::ignore_gpu_preference();
        for codec in [Codec::H264, Codec::H265] {
            let (sw, sh) = (1281, 721);
            let settings = QualitySettings {
                codec,
                fps: 120,
                max_short: 360,
                ..Default::default()
            };
            let initial = Frame::from_pixels(
                sw,
                sh,
                vec![0; (sw * sh * 4) as usize],
                std::time::Instant::now(),
            );
            let mut encoder = Encoder::new(&initial, &settings, 8000, true, true).unwrap();
            assert!(
                encoder.uses_gpu_upload(),
                "NVIDIA upload path was not selected"
            );
            assert!(
                !encoder.uses_gpu(),
                "upload must not be reported as zero-copy"
            );
            assert_eq!((encoder.info().width, encoder.info().height), (640, 360));
            let mut stream = Vec::new();
            for i in 0..8 {
                let color = if i % 2 == 0 {
                    [0, 0, 255, 255]
                } else {
                    [255, 0, 0, 255]
                };
                let pixels = color.repeat((sw * sh) as usize);
                let frame = Frame::from_pixels(sw, sh, pixels, std::time::Instant::now());
                let encoded = encoder
                    .encode(&frame, i == 0)
                    .unwrap()
                    .expect("no encoded frame");
                assert!(i != 0 || encoded.key);
                stream.extend_from_slice(&encoded.data);
                if i == 3 {
                    encoder.set_bitrate(6000);
                }
            }
            let temp = tempfile::tempdir().unwrap();
            let input = temp.path().join("synthetic.bin");
            std::fs::write(&input, stream).unwrap();
            let format = if codec == Codec::H265 { "hevc" } else { "h264" };
            let decoded = std::process::Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-err_detect",
                    "explode",
                    "-r",
                    "120",
                    "-f",
                    format,
                    "-i",
                ])
                .arg(input)
                .args([
                    "-fps_mode",
                    "passthrough",
                    "-f",
                    "rawvideo",
                    "-pix_fmt",
                    "rgb24",
                    "-",
                ])
                .output()
                .expect("ffmpeg unavailable");
            assert!(
                decoded.status.success(),
                "{}",
                String::from_utf8_lossy(&decoded.stderr)
            );
            assert!(
                decoded.stderr.is_empty(),
                "{}",
                String::from_utf8_lossy(&decoded.stderr)
            );
            let frame_bytes = 640 * 360 * 3;
            assert_eq!(decoded.stdout.len(), 8 * frame_bytes);
            for (i, frame) in decoded.stdout.chunks_exact(frame_bytes).enumerate() {
                let center = &frame[(180 * 640 + 320) * 3..(180 * 640 + 320) * 3 + 3];
                let want = if i % 2 == 0 {
                    [255u8, 0, 0]
                } else {
                    [0, 0, 255]
                };
                assert!(
                    center.iter().zip(want).all(|(a, b)| a.abs_diff(b) < 12),
                    "{codec:?} frame {i}: {center:?}"
                );
            }
            let changed =
                Frame::from_pixels(64, 64, vec![0; 64 * 64 * 4], std::time::Instant::now());
            assert!(encoder.encode(&changed, false).is_err());
            println!(
                "{codec:?}: NVIDIA upload, odd stride, resize, bitrate update, 8 alternating frames strictly decoded"
            );
        }
    }

    #[test]
    fn nal_scan() {
        let d = [0, 0, 0, 1, 0x67, 9, 0, 0, 1, 0x68, 0, 0, 0, 1, 0x65, 1];
        assert_eq!(
            annexb_nal_types(&d, false).collect::<Vec<_>>(),
            vec![7, 8, 5]
        );
    }

    fn synthetic(w: u32, h: u32) -> Frame {
        let mut data = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                data[i] = (x % 256) as u8;
                data[i + 1] = (y % 256) as u8;
                data[i + 2] = ((x / 8 + y / 8) % 2 * 255) as u8;
                data[i + 3] = 255;
            }
        }
        Frame::from_pixels(w, h, data, std::time::Instant::now())
    }

    fn check(codec: Codec, allow_hw: bool) -> Option<String> {
        let frame = synthetic(1281, 721);
        let s = QualitySettings {
            codec,
            max_short: 0,
            ..Default::default()
        };
        let mut enc = Encoder::new(&frame, &s, 3000, allow_hw, true).unwrap();
        assert!(!enc.uses_gpu());
        if enc.info().codec != codec {
            return None;
        }
        assert_eq!((enc.info().width, enc.info().height), (1280, 720));
        let mut got_key = false;
        for i in 0..10 {
            if let Some(f) = enc.encode(&frame, i == 0).unwrap() {
                got_key |= f.key;
                assert!(!f.data.is_empty());
            }
        }
        enc.set_bitrate(1000);
        let _ = enc.encode(&frame, true).unwrap();
        assert!(got_key, "{codec:?} 没有产生关键帧");
        Some(enc.info().name.clone())
    }

    /// 分条缩放与整幅缩放逐像素相同（条与条之间没有接缝）
    #[test]
    fn striped_resize_matches_whole() {
        let src = synthetic(2880, 1800);
        let img =
            fir::images::ImageRef::new(2880, 1800, src.pixels().unwrap(), fir::PixelType::U8x4)
                .unwrap();
        for (w, h) in [
            (1728u32, 1080u32),
            (1590, 994),
            (1554, 972),
            (576, 360),
            (320, 200),
        ] {
            let mut whole = vec![0u8; (w * h * 4) as usize];
            let mut one = [fir::Resizer::new()];
            resize_striped(&img, (2880, 1800), &mut whole, (w, h), &mut one).unwrap();
            for n in [2, 3, 4] {
                let mut striped = vec![1u8; whole.len()];
                let mut rs: Vec<_> = (0..n).map(|_| fir::Resizer::new()).collect();
                resize_striped(&img, (2880, 1800), &mut striped, (w, h), &mut rs).unwrap();
                assert!(striped == whole, "{w}x{h} 分 {n} 条与整幅缩放不同");
            }
        }
    }

    #[test]
    fn software_h264() {
        assert_eq!(check(Codec::H264, false).as_deref(), Some("OpenH264"));
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn hardware_all() {
        for c in available_codecs() {
            match check(c, true) {
                Some(name) => println!("{c:?}: {name}"),
                None => println!("{c:?}: 回退到其他编码器"),
            }
        }
    }
}
