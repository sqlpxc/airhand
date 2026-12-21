//! Windows x64：沿用采集设备，不把桌面跨显卡搬到另一块 GPU。
//! RIV 在纹理上分析变化，按需读回无损区域，视频部分由 NVENC 编码。

use airhand_proto::session::{Codec, EncoderInfo};
use anyhow::{Result, bail, ensure};
use riv_gpu::d3d11::{Device, Path, Stream};
use windows::Win32::Graphics::Direct3D11::ID3D11VideoProcessorOutputView;
use windows::Win32::Graphics::Dxgi::{Common::DXGI_FORMAT_B8G8R8A8_UNORM, IDXGIDevice};
use windows::core::Interface;

use super::{EncodedFrame, GpuFrame, VideoEncoder, budget, encoded, session};
use crate::host::{capture::Rotation, encoder::mf::VideoBlit};

pub(super) struct GpuEncoder {
    info: EncoderInfo,
    stream: Stream,
    kbps: u32,
    source: u64,
    blit: Option<VideoBlit>,
    targets: Vec<(GpuFrame, ID3D11VideoProcessorOutputView)>,
}

impl GpuEncoder {
    pub(super) fn new(
        frame: &GpuFrame,
        (width, height): (u32, u32),
        fps: u8,
        kbps: u32,
    ) -> Result<Self> {
        let device = frame.d3d().device();
        let adapter = unsafe { device.cast::<IDXGIDevice>()?.GetAdapter()?.GetDesc()? };
        ensure!(adapter.VendorId == 0x10de, "capture is not on NVIDIA");
        let session = session((width, height), fps)?;
        // D3dSource 在创建设备时开启多线程保护。RIV 独占计算着色器槽位；
        // 其他采集 / 编码路径只做复制、视频处理，或提交恢复上下文的命令列表。
        let device = unsafe { Device::attach_shared(device.clone(), session.size())? };
        let blit = if frame.rotation_degrees() == 0 && frame.texture_size() == (width, height) {
            None
        } else {
            Some(VideoBlit::new(
                frame,
                width,
                height,
                fps,
                DXGI_FORMAT_B8G8R8A8_UNORM,
            )?)
        };
        let stream = Stream::new(device, session, kbps, Path::Interactive)?;
        ensure!(
            stream.supports_dynamic_bitrate(),
            "NVENC cannot change bitrate"
        );
        Ok(Self {
            info: EncoderInfo {
                codec: Codec::Riv,
                name: "RIV Hybrid / D3D11 + NVENC H.264".into(),
                hardware: true,
                width,
                height,
                stream: 0,
            },
            stream,
            kbps,
            source: frame.source(),
            blit,
            targets: Vec::new(),
        })
    }

    fn input(&mut self, frame: &GpuFrame) -> Result<riv_gpu::d3d11::Frame> {
        ensure!(self.source == frame.source(), "capture device changed");
        let source = if let Some(blit) = &self.blit {
            // RIV 可能长期保留无损桌面，不能像普通视频编码器那样轮换覆盖纹理。
            // 最多上一张采集、无损参考图和本次输出三张。
            let index = match self.targets.iter().position(|(g, _)| !g.leased()) {
                Some(i) => i,
                None => {
                    ensure!(self.targets.len() < 3, "no free RIV texture");
                    let target = GpuFrame::new(
                        frame.d3d().clone(),
                        self.info.width,
                        self.info.height,
                        Rotation::None,
                    )?;
                    let view = blit.output_view(target.texture())?;
                    self.targets.push((target, view));
                    self.targets.len() - 1
                }
            };
            let (target, view) = &self.targets[index];
            blit.render(frame, view)?;
            target
        } else {
            frame
        };
        // 两个池（采集池、上面的缩放池）都检查同一份租约，最后一份引用释放前不写入。
        unsafe {
            self.stream
                .device()
                .import_leased(source.texture().clone(), source.lease())
        }
    }
}

impl VideoEncoder for GpuEncoder {
    fn info(&self) -> &EncoderInfo {
        &self.info
    }

    fn takes_gpu(&self) -> bool {
        true
    }

    fn set_bitrate(&mut self, kbps: u32) {
        self.kbps = kbps;
    }

    fn request_refinement(&mut self) -> bool {
        self.stream.request_refinement()
    }

    fn encode(&mut self, _: &[u8], _: bool) -> Result<Option<EncodedFrame>> {
        bail!("RIV GPU requires a D3D11 capture")
    }

    fn encode_gpu(&mut self, frame: &GpuFrame, force_key: bool) -> Result<Option<EncodedFrame>> {
        let input = self.input(frame)?;
        let budget = budget(self.kbps, self.stream.session());
        let packet = self
            .stream
            .submit_framed(&input, self.kbps, budget, force_key)?;
        Ok(packet.map(encoded))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::capture::{D3dSource, FramePool, create_device, hardware_adapters};
    use crate::host::encoder::Encoder;
    use airhand_proto::session::QualitySettings;
    use openh264::formats::YUVSource;
    use riv_hybrid::{HEADER, Mode, Partition, Region, Session, SurfaceReceiver};
    use std::sync::Arc;

    fn source() -> Result<Arc<D3dSource>> {
        for (_, adapter) in hardware_adapters()? {
            if unsafe { adapter.GetDesc1()? }.VendorId == 0x10de {
                let (d, ctx, video) = create_device(&adapter)?;
                ensure!(video, "missing D3D11 video support");
                return Ok(Arc::new(D3dSource::new(d, ctx)?));
            }
        }
        bail!("no NVIDIA adapter")
    }

    fn capture(src: &Arc<D3dSource>, rotation: Rotation, color: [u8; 4]) -> Result<GpuFrame> {
        let frame = GpuFrame::new(src.clone(), 640, 360, rotation)?;
        let pixels = vec![color; 640 * 360];
        unsafe {
            src.context().UpdateSubresource(
                frame.texture(),
                0,
                None,
                pixels.as_ptr().cast(),
                640 * 4,
                0,
            );
        }
        Ok(frame)
    }

    #[test]
    #[ignore = "requires a Windows NVIDIA adapter with H.264 NVENC"]
    fn direct_capture_lease_hold_nvenc_and_recovery() -> Result<()> {
        let src = source()?;
        let mut pool = FramePool::default();
        let mut frame = pool.checkout(640, 360);
        Arc::get_mut(&mut frame).unwrap().gpu = Some(capture(&src, Rotation::None, [0; 4])?);
        let settings = QualitySettings {
            codec: Codec::Riv,
            max_short: 0,
            ..Default::default()
        };
        for (hw, gpu) in [(false, true), (true, false)] {
            let fallback = Encoder::new(&frame, &settings, 8000, hw, gpu)?;
            assert_eq!(fallback.info().codec, Codec::Riv);
            assert!(!fallback.uses_gpu() && !fallback.info().hardware);
        }
        let mut enc = Encoder::new(&frame, &settings, 8000, true, true)?;
        assert!(enc.uses_gpu() && enc.info().hardware, "{}", enc.info().name);
        let first = enc.encode(&frame, true)?.unwrap();
        assert!(first.key);
        let session = Session::parse(&first.data[..HEADER])?;
        assert_eq!(session.inspect(&first.data[HEADER..])?.mode, Mode::Screen);
        assert!(enc.encode(&frame, false)?.is_none());
        assert!(frame.gpu.as_ref().unwrap().leased());
        pool.keep(&frame);
        drop(frame);
        let next = pool.checkout_with(640, 360, |_| true);
        assert!(next.gpu.is_none(), "a retained predictor was recycled");
        drop(enc);

        // 强制分区，保证测到真实的 H.264 访问单元，而非只测初始化。
        let black = capture(&src, Rotation::None, [0; 4])?;
        let white = capture(&src, Rotation::None, [255; 4])?;
        let mut gpu = GpuEncoder::new(&black, (640, 360), 60, 8000)?;
        let rect = Region {
            left: 64,
            top: 32,
            right: 384,
            bottom: 212,
        };
        gpu.stream.set_partition(Partition::Fixed(rect))?;
        let first = gpu.encode_gpu(&black, true)?.unwrap();
        let session = Session::parse(&first.data[..HEADER])?;
        let record = session.inspect(&first.data[HEADER..])?;
        assert_eq!(record.mode, Mode::Spatial(rect));
        let mut decoder = openh264::decoder::Decoder::new()?;
        let image = decoder.decode(record.overlay.unwrap().data)?.unwrap();
        assert_eq!(image.dimensions(), (320, 180));
        assert!(image.y()[0] < 40);
        assert!(gpu.encode_gpu(&black, false)?.is_none());
        gpu.set_bitrate(4000);
        let next = gpu.encode_gpu(&white, false)?.unwrap();
        assert!(!next.key);
        let unit = session.inspect(&next.data)?.overlay.unwrap();
        assert!(decoder.decode(unit.data)?.unwrap().y()[0] > 200);
        let refresh = gpu.encode_gpu(&white, true)?.unwrap();
        assert!(refresh.key);
        assert_eq!(Session::parse(&refresh.data[..HEADER])?, session);
        let record = session.inspect(&refresh.data[HEADER..])?;
        assert_eq!((record.base, record.overlay.unwrap().base), (0, 0));
        Ok(())
    }

    #[test]
    #[ignore = "requires a Windows NVIDIA adapter with H.264 NVENC"]
    fn scaled_rotated_capture_preserves_the_desktop() -> Result<()> {
        let src = source()?;
        let input = capture(&src, Rotation::R90, [0, 0, 255, 255])?;
        // 左红右蓝，顺时针旋转并缩小后应当是上红下蓝。
        let right = windows::Win32::Graphics::Direct3D11::D3D11_BOX {
            left: 320,
            right: 640,
            bottom: 360,
            back: 1,
            ..Default::default()
        };
        let blue = vec![[255u8, 0, 0, 255]; 320 * 360];
        unsafe {
            src.context().UpdateSubresource(
                input.texture(),
                0,
                Some(&right),
                blue.as_ptr().cast(),
                320 * 4,
                0,
            );
        }
        let mut gpu = GpuEncoder::new(&input, (180, 320), 30, 4000)?;
        let first = gpu.encode_gpu(&input, true)?.unwrap();
        let session = Session::parse(&first.data[..HEADER])?;
        let mut rx = SurfaceReceiver::<()>::new(session);
        rx.apply_with(&first.data[HEADER..], |_, _| unreachable!())?;
        let rgb = rx.screen_update(None).unwrap().rgb;
        assert_eq!(&rgb[..3], &[255, 0, 0]);
        assert_eq!(&rgb[rgb.len() - 3..], &[0, 0, 255]);
        for _ in 0..5 {
            assert!(gpu.encode_gpu(&input, false)?.is_none());
        }
        assert_eq!(gpu.targets.len(), 2);
        Ok(())
    }
}
