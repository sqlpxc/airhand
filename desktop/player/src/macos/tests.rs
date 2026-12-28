use super::*;

#[test]
fn rejects_non_nv12_codecs_and_invalid_dimensions() {
    assert_eq!(fourcc(Codec::H264), Some(0x61766331));
    assert_eq!(fourcc(Codec::H265), Some(0x68766331));
    assert_eq!(fourcc(Codec::AV1), Some(0x61763031));
    assert!(!supported(Codec::AV1High));
    assert!(!supported(Codec::Riv));
    assert!(Decoder::new(Codec::H264, 0, 1080, true).is_err());
    assert!(Decoder::new(Codec::H265, u16::MAX, u16::MAX, false).is_err());
}

// Single solid-red 160x128 keyframes, generated with ffmpeg's color source
// and libx264, libx265 (both without SEI), and libaom-av1 respectively.
const RED: [(Codec, &str); 3] = [
    (
        Codec::H264,
        "00000001674d400ad902846c0440000003004000000302a3c489920000000168\
         ebc3cb2000000165888404affee8c9fccb2b2fe3d437b34629b349a71cc23d1d\
         30eaf51ca3e436ae253277d921465792b7555b24065c0053c100000165052221\
         012bfffee8c9fccb2b2fe3d437b34629b349a71cc23d1d30eaf51ca3e436ae25\
         3277d921465792b7555b24065c0053c1",
    ),
    (
        Codec::H265,
        "0000000140010c01ffff01600000030090000003000003001e92809000000001\
         42010101600000030090000003000003001ea01420205964a924caf016808000\
         000300800000030284000000014401c172b462400000012801af745a40eb0201\
         ffedd1fff693e97b61ad454611ee49729a40a5bd1590171a60",
    ),
    (
        Codec::AV1,
        "12000a0a00000003b4fff36be401321910008400000080000000ebc86e881126\
         c56537afa345a89ec0",
    ),
];

#[test]
fn retained_nv12_outlives_decoder_and_cpu_mode_reads_back() -> Result<()> {
    for (codec, hex) in RED {
        let keyframe: Vec<_> = (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect();
        let sample = sample::parse(codec, &keyframe, (160, 128)).unwrap();
        assert!(sample.has_picture && !sample.parameters[0].is_empty());
        if !supported(codec) {
            continue;
        }
        for gpu in [true, false] {
            let mut decoder = Decoder::new(codec, 160, 128, gpu)?;
            assert!(decoder.decode(&keyframe, u64::MAX).is_err());
            // VTIsHardwareDecodeSupported is codec-wide. A hosted Mac can
            // still have no decoder for this particular profile and size.
            // Only kVTCouldNotFindVideoDecoderErr permits the fallback path.
            let (frame, expect_gpu) = match decoder.decode(&keyframe, 0) {
                Err(e)
                    if matches!(e.downcast_ref::<SessionError>(), Some(SessionError(-12906))) =>
                {
                    let mut stream = crate::StreamDecoder::new(gpu);
                    let header = crate::VideoHeader {
                        codec,
                        width: 160,
                        height: 128,
                        key: true,
                        ..Default::default()
                    };
                    let result = stream.decode(header, &keyframe, false);
                    if codec == Codec::H265 {
                        // HEVC has no software backend; the caller must renegotiate.
                        assert!(result.is_err());
                        continue;
                    }
                    (result?, false)
                }
                other => (other?, gpu),
            };
            let frame = frame.context("missing keyframe")?;
            drop(decoder);
            assert_eq!((frame.width, frame.height), (160, 128));
            assert_eq!(matches!(frame.pixels, Pixels::Gpu(_)), expect_gpu);
            let rgba = std::thread::spawn(move || frame.into_rgba())
                .join()
                .unwrap()?;
            assert_eq!(rgba.len(), 160 * 128 * 4);
            for pixel in [&rgba[..4], &rgba[rgba.len() - 4..]] {
                assert!(
                    matches!(pixel, [210..=255, 0..=50, 0..=50, 255]),
                    "{codec:?}: {pixel:?}"
                );
            }
        }
    }
    Ok(())
}
