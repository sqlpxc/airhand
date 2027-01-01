//! Shared-mode WASAPI, always on the USB container that owns the HID.
//! Channels 0/1 are speaker/headphones, 2/3 are the two haptic actuators.
use anyhow::{Context, Result, ensure};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Devices::Properties::DEVPKEY_Device_ContainerId,
        Foundation::PROPERTYKEY,
        Media::Audio::*,
        System::{
            Com::{
                CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
                CoUninitialize, STGM_READ, StructuredStorage::PropVariantClear,
            },
            Variant::VT_CLSID,
        },
    },
    core::GUID,
};

const FRAME: usize = 8;
const PRIME: usize = 768 * FRAME; // 16 ms
const LIMIT: usize = 65536;

struct Com;
impl Drop for Com {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

fn container_id(device: &IMMDevice) -> Option<GUID> {
    let key = PROPERTYKEY {
        fmtid: DEVPKEY_Device_ContainerId.fmtid,
        pid: DEVPKEY_Device_ContainerId.pid,
    };
    unsafe {
        let store = device.OpenPropertyStore(STGM_READ).ok()?;
        let mut value = store.GetValue(&key).ok()?;
        let v = &value.Anonymous.Anonymous;
        let id = if v.vt == VT_CLSID {
            v.Anonymous.puuid.as_ref().copied()
        } else {
            None
        };
        let _ = PropVariantClear(&mut value);
        id
    }
}

fn endpoint(id: GUID, flow: EDataFlow) -> Result<IMMDevice> {
    unsafe {
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let devices = en.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)?;
        let mut matched = None;
        for i in 0..devices.GetCount()? {
            let Ok(d) = devices.Item(i) else { continue };
            if container_id(&d) == Some(id) {
                ensure!(matched.is_none(), "Ambiguous DualSense audio endpoints");
                matched = Some(d);
            }
        }
        matched.context("No enabled audio endpoint on the DualSense USB device")
    }
}

fn client(id: GUID, flow: EDataFlow) -> Result<IAudioClient> {
    let d = endpoint(id, flow)?;
    let channels = if flow == eRender { 4 } else { 2 };
    // Negotiate interleaved PCM16 directly. Never let the mixer downmix
    // the haptic channels to a stereo speaker endpoint.
    unsafe {
        let client: IAudioClient = d.Activate(CLSCTX_ALL, None)?;
        let mix = client.GetMixFormat()?;
        let available = (*mix).nChannels;
        CoTaskMemFree(Some(mix.cast()));
        ensure!(
            available == channels,
            "Expected {channels} channels, Windows reports {available}"
        );
        let wave = WAVEFORMATEXTENSIBLE {
            Format: WAVEFORMATEX {
                wFormatTag: 0xfffe,
                nChannels: channels,
                nSamplesPerSec: 48000,
                nAvgBytesPerSec: 48000 * u32::from(channels) * 2,
                nBlockAlign: channels * 2,
                wBitsPerSample: 16,
                cbSize: 22,
            },
            Samples: WAVEFORMATEXTENSIBLE_0 {
                wValidBitsPerSample: 16,
            },
            dwChannelMask: if channels == 4 { 0x33 } else { 3 },
            SubFormat: GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71),
        };
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            400_000,
            0,
            (&raw const wave).cast(),
            None,
        )?;
        Ok(client)
    }
}

struct Capture {
    service: IAudioCaptureClient,
    client: IAudioClient,
    samples: VecDeque<u8>,
}

impl Drop for Capture {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

impl Capture {
    fn open(id: GUID) -> Result<Self> {
        let client = client(id, eCapture)?;
        unsafe {
            let service = client.GetService()?;
            client.Start()?;
            Ok(Self {
                service,
                client,
                samples: VecDeque::with_capacity(8192),
            })
        }
    }

    fn read(&mut self, block: &mut [u8; 768]) -> Result<bool> {
        // WASAPI packets need not be multiples of our 4 ms network block.
        if self.samples.len() < block.len() {
            unsafe {
                if self.service.GetNextPacketSize()? == 0 {
                    return Ok(false);
                }
                let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0, 0);
                self.service
                    .GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                let bytes = frames as usize * 4;
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                    self.samples.resize(self.samples.len() + bytes, 0);
                } else {
                    self.samples.extend(std::slice::from_raw_parts(data, bytes));
                }
                self.service.ReleaseBuffer(frames)?;
            }
        }
        if self.samples.len() < block.len() {
            return Ok(false);
        }
        take(&mut self.samples, block);
        Ok(true)
    }
}

fn take(samples: &mut VecDeque<u8>, out: &mut [u8]) {
    let (a, b) = samples.as_slices();
    let split = a.len().min(out.len());
    let (first, second) = out.split_at_mut(split);
    first.copy_from_slice(&a[..split]);
    second.copy_from_slice(&b[..second.len()]);
    samples.drain(..out.len());
}

#[derive(Default)]
struct Playback {
    bytes: VecDeque<u8>,
    waiting: Option<Instant>,
    primed: bool,
}

impl Playback {
    fn push(&mut self, b: &[u8], now: Instant) {
        if b.is_empty() || b.len() % FRAME != 0 || b.len() > LIMIT {
            return;
        }
        if self.bytes.is_empty() && !self.primed {
            if b.iter().all(|&v| v == 0) {
                return;
            }
            self.waiting = Some(now);
        }
        let excess = (self.bytes.len() + b.len()).saturating_sub(LIMIT);
        self.bytes.drain(..excess);
        self.bytes.extend(b);
    }

    fn ready(&self, now: Instant) -> bool {
        !self.bytes.is_empty()
            && (self.primed
                || self.bytes.len() >= PRIME
                || self
                    .waiting
                    .is_some_and(|t| now.duration_since(t) >= Duration::from_millis(16)))
    }
}

pub(super) struct Audio {
    id: GUID,
    playback: Playback,
    running: bool,
    frames: u32,
    render: IAudioRenderClient,
    client: IAudioClient,
    mic: Option<Capture>,
    // Drop all COM interfaces before uninitializing this worker's apartment.
    _com: Com,
}

impl Audio {
    pub(super) fn open(id: GUID) -> Result<Self> {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            let com = Com;
            let client = client(id, eRender).context("DualSense 48 kHz / 4 ch output")?;
            let frames = client.GetBufferSize()?;
            let render = client.GetService()?;
            Ok(Self {
                id,
                playback: Playback::default(),
                running: false,
                frames,
                render,
                client,
                mic: None,
                _com: com,
            })
        }
    }

    pub(super) fn push(&mut self, b: &[u8]) {
        self.playback.push(b, Instant::now());
    }

    pub(super) fn render(&mut self) -> Result<()> {
        let p = &mut self.playback;
        if !p.ready(Instant::now()) {
            return Ok(());
        }
        unsafe {
            let padding = self.client.GetCurrentPadding()?;
            let n = self
                .frames
                .saturating_sub(padding)
                .min((p.bytes.len() / FRAME) as u32);
            if n == 0 {
                return Ok(());
            }
            let data = self.render.GetBuffer(n)?;
            take(
                &mut p.bytes,
                std::slice::from_raw_parts_mut(data, n as usize * FRAME),
            );
            self.render.ReleaseBuffer(n, 0)?;
            p.primed = true;
            if !self.running {
                self.client.Start()?;
                self.running = true;
            }
        }
        Ok(())
    }

    pub(super) fn idle(&mut self) {
        if self.running {
            unsafe {
                let _ = self.client.Stop();
                let _ = self.client.Reset();
            }
            self.running = false;
        }
        self.playback = Playback::default();
    }

    pub(super) fn record(&mut self, on: bool) -> Result<()> {
        if !on {
            self.mic = None;
        } else if self.mic.is_none() {
            self.mic = Some(Capture::open(self.id)?);
        }
        Ok(())
    }

    pub(super) fn read(&mut self, pcm: &mut [u8; 768]) -> Result<bool> {
        match &mut self.mic {
            Some(mic) => mic.read(pcm),
            None => Ok(false),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silent_start_short_effect_and_channel_order() {
        let mut p = Playback::default();
        let now = Instant::now();
        p.push(&[0; 1536], now);
        assert!(p.bytes.is_empty());
        let block = [1, 0, 2, 0, 3, 0, 4, 0].repeat(192);
        p.push(&block, now);
        assert!(!p.ready(now));
        assert!(p.ready(now + Duration::from_millis(16)));
        let mut out = [0; 1536];
        take(&mut p.bytes, &mut out);
        assert_eq!(out.as_slice(), block);
        assert!(!p.ready(now + Duration::from_secs(1)));
        for _ in 0..4 {
            p.push(&block, now);
        }
        assert!(p.ready(now));
    }

    #[test]
    fn backlog_discards_whole_frames_and_stereo_packets_split_cleanly() {
        let mut p = Playback::default();
        let now = Instant::now();
        p.push(&vec![1; LIMIT], now);
        p.push(&[2; 1536], now);
        p.push(&[3; 7], now);
        assert_eq!(p.bytes.len(), LIMIT);
        let mut out = vec![0; LIMIT];
        take(&mut p.bytes, &mut out);
        assert!(out[..LIMIT - 1536].iter().all(|&v| v == 1));
        assert!(out[LIMIT - 1536..].iter().all(|&v| v == 2));

        // Two 10 ms capture packets yield five exact 4 ms stereo frames.
        let samples: Vec<u8> = (0..=255).cycle().take(3840).collect();
        let mut pending = VecDeque::new();
        let mut result = vec![];
        for packet in samples.chunks_exact(1920) {
            pending.extend(packet);
            while pending.len() >= 768 {
                let mut block = [0; 768];
                take(&mut pending, &mut block);
                result.extend(block);
            }
        }
        assert!(pending.is_empty());
        assert_eq!(result, samples);
    }
}
