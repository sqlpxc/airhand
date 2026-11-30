//! Cross-adapter capture: shader resize/rotation/BT.709 conversion before compact readback.
//! Uses the capture GPU's 3D engine; NVENC still performs the actual video encoding.
use crate::host::capture::GpuFrame;
use anyhow::{Context, Result, ensure};
use windows::{
    Win32::Graphics::{
        Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, Fxc::*},
        Direct3D11::*,
        Dxgi::Common::*,
    },
    core::{PCSTR, s},
};

pub(super) struct Nv12Shader {
    source: u64,
    source_size: (u32, u32),
    rotation: u32,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    commands: ID3D11DeviceContext,
    vertex: ID3D11VertexShader,
    pixel: ID3D11PixelShader,
    constants: ID3D11Buffer,
    sampler: ID3D11SamplerState,
    output: ID3D11Texture2D,
    output_view: ID3D11RenderTargetView,
    staging: ID3D11Texture2D,
    width: u32,
    height: u32,
}

fn compile(entry: PCSTR, profile: PCSTR) -> Result<Vec<u8>> {
    let source = include_bytes!("nv12.hlsl");
    let mut blob = None;
    unsafe {
        D3DCompile(
            source.as_ptr().cast(),
            source.len(),
            s!("nv12.hlsl"),
            None,
            None,
            entry,
            profile,
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut blob,
            None,
        )
        .context("compile compact NV12 shader")?;
        let blob = blob.context("empty NV12 bytecode")?;
        Ok(
            std::slice::from_raw_parts(blob.GetBufferPointer().cast(), blob.GetBufferSize())
                .to_vec(),
        )
    }
}

impl Nv12Shader {
    pub(super) fn new(frame: &GpuFrame, w: u32, h: u32) -> Result<Self> {
        ensure!(
            w >= 2 && h >= 2 && w % 2 == 0 && h % 2 == 0,
            "NV12 needs even dimensions"
        );
        let device = frame.d3d().device().clone();
        let context = frame.d3d().context().clone();
        let (sw, sh) = frame.texture_size();
        let rotation = frame.rotation_degrees();
        let (fw, fh) = if rotation % 180 == 90 {
            (sh, sw)
        } else {
            (sw, sh)
        };
        let (cw, ch) = if super::crop_only((fw, fh), (w, h)) {
            (w, h)
        } else {
            (fw, fh)
        };
        let dims = [
            w as f32,
            h as f32,
            sw as f32,
            sh as f32,
            cw as f32,
            ch as f32,
            f32::from_bits(rotation),
            0.,
        ];
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h + h / 2,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            ..Default::default()
        };
        let (mut output, mut output_view, mut staging, mut commands) = (None, None, None, None);
        let (mut vertex, mut pixel, mut constants, mut sampler) = (None, None, None, None);
        unsafe {
            device.CreateTexture2D(&desc, None, Some(&mut output))?;
            let output = output.as_ref().context("null NV12 target")?;
            device.CreateRenderTargetView(output, None, Some(&mut output_view))?;
            let staging_desc = D3D11_TEXTURE2D_DESC {
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                ..desc
            };
            device.CreateTexture2D(&staging_desc, None, Some(&mut staging))?;
            device.CreateDeferredContext(0, Some(&mut commands))?;
            device.CreateVertexShader(
                &compile(s!("vertex"), s!("vs_4_0"))?,
                None,
                Some(&mut vertex),
            )?;
            device.CreatePixelShader(
                &compile(s!("pixel"), s!("ps_4_0"))?,
                None,
                Some(&mut pixel),
            )?;
            let desc = D3D11_BUFFER_DESC {
                ByteWidth: 32,
                Usage: D3D11_USAGE_IMMUTABLE,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                ..Default::default()
            };
            device.CreateBuffer(
                &desc,
                Some(&D3D11_SUBRESOURCE_DATA {
                    pSysMem: dims.as_ptr().cast(),
                    ..Default::default()
                }),
                Some(&mut constants),
            )?;
            let desc = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MaxLOD: f32::MAX,
                ..Default::default()
            };
            device.CreateSamplerState(&desc, Some(&mut sampler))?;
        }
        Ok(Self {
            source: frame.source(),
            source_size: (sw, sh),
            rotation,
            device,
            context,
            commands: commands.context("null NV12 deferred context")?,
            vertex: vertex.context("null NV12 vertex shader")?,
            pixel: pixel.context("null NV12 pixel shader")?,
            constants: constants.context("null NV12 constants")?,
            sampler: sampler.context("null NV12 sampler")?,
            output: output.context("null NV12 output")?,
            output_view: output_view.context("null NV12 RTV")?,
            staging: staging.context("null NV12 staging")?,
            width: w,
            height: h,
        })
    }

    pub(super) fn read(&mut self, frame: &GpuFrame, destination: &mut [u8]) -> Result<()> {
        ensure!(
            destination.len() >= self.width as usize * (self.height + self.height / 2) as usize,
            "NV12 destination is too small"
        );
        ensure!(
            frame.source() == self.source
                && frame.texture_size() == self.source_size
                && frame.rotation_degrees() == self.rotation,
            "NV12 shader input changed"
        );
        unsafe {
            let mut srv = None;
            self.device
                .CreateShaderResourceView(frame.texture(), None, Some(&mut srv))?;
            let cmd = &self.commands;
            cmd.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            cmd.RSSetViewports(Some(&[D3D11_VIEWPORT {
                Width: self.width as f32,
                Height: (self.height + self.height / 2) as f32,
                MaxDepth: 1.,
                ..Default::default()
            }]));
            cmd.VSSetShader(&self.vertex, None);
            cmd.PSSetShader(&self.pixel, None);
            cmd.PSSetShaderResources(0, Some(&[srv]));
            cmd.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            cmd.PSSetConstantBuffers(0, Some(&[Some(self.constants.clone())]));
            cmd.OMSetRenderTargets(Some(&[Some(self.output_view.clone())]), None);
            cmd.Draw(3, 0);
            cmd.OMSetRenderTargets(None, None);
            cmd.CopyResource(&self.staging, &self.output);
            let mut list = None;
            cmd.FinishCommandList(false, Some(&mut list))?;
            self.context
                .ExecuteCommandList(&list.context("null NV12 command list")?, true);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let result = (|| -> Result<()> {
                let w = self.width as usize;
                let pitch = mapped.RowPitch as usize;
                ensure!(
                    pitch >= w && !mapped.pData.is_null(),
                    "invalid NV12 shader mapping"
                );
                for y in 0..(self.height + self.height / 2) as usize {
                    std::ptr::copy_nonoverlapping(
                        (mapped.pData as *const u8).add(y * pitch),
                        destination.as_mut_ptr().add(y * w),
                        w,
                    );
                }
                Ok(())
            })();
            self.context.Unmap(&self.staging, 0);
            result
        }
    }
}
