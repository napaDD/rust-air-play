//! Integration tests for `MediaPipelineBuilder`, `TeeMediaSink`, and async `H264FileSink`.

use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use airplay_core::{
    AudioCodec, AudioPacket, AudioStreamParams, ColorRange, ColorSpace, DecodedVideoFrame,
    FramePlanes, MediaSink, QualityMode, SessionEvent, VideoCodec, VideoPacket,
};
use airplay_media::{
    AudioDecoder, H264FileSink, MediaError, MediaPipelineBuilder, TeeMediaSink, VideoDecoder,
    test_audio_handle,
};

struct SlowMockVideoDecoder {
    resets: Arc<AtomicUsize>,
    decoded_pts: Arc<Mutex<Vec<u64>>>,
    delay: Duration,
}

impl VideoDecoder for SlowMockVideoDecoder {
    fn decode(&mut self, packet: &VideoPacket) -> Result<Vec<DecodedVideoFrame>, MediaError> {
        if !self.delay.is_zero() {
            std::thread::sleep(self.delay);
        }
        self.decoded_pts.lock().expect("lock").push(packet.pts_us);
        Ok(vec![DecodedVideoFrame {
            width: 4,
            height: 4,
            pts_us: packet.pts_us,
            color_range: ColorRange::Limited,
            color_space: ColorSpace::Bt709,
            planes: FramePlanes::Yuv420p {
                y: vec![16; 16],
                u: vec![128; 4],
                v: vec![128; 4],
            },
        }])
    }

    fn flush(&mut self) -> Result<Vec<DecodedVideoFrame>, MediaError> {
        Ok(Vec::new())
    }

    fn reset(&mut self) -> Result<(), MediaError> {
        self.resets.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

struct MockAudioDecoder {
    resets: Arc<AtomicUsize>,
}

impl AudioDecoder for MockAudioDecoder {
    fn decode(&mut self, _packet: &AudioPacket) -> Result<Vec<f32>, MediaError> {
        Ok(vec![0.1, -0.1])
    }

    fn reset(&mut self) -> Result<(), MediaError> {
        self.resets.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[test]
fn pipeline_preserves_config_under_overload_and_resets_on_disconnect() {
    let video_resets = Arc::new(AtomicUsize::new(0));
    let audio_resets = Arc::new(AtomicUsize::new(0));
    let decoded_pts = Arc::new(Mutex::new(Vec::new()));
    let emitted_frames = Arc::new(AtomicUsize::new(0));
    let emitted_frames_cb = Arc::clone(&emitted_frames);

    let audio_handle = test_audio_handle(48_000, 2);
    let pipeline = MediaPipelineBuilder::new(
        Box::new(SlowMockVideoDecoder {
            resets: Arc::clone(&video_resets),
            decoded_pts: Arc::clone(&decoded_pts),
            delay: Duration::from_millis(5),
        }),
        Box::new(move |_| {
            emitted_frames_cb.fetch_add(1, Ordering::SeqCst);
        }),
        Arc::new(|_| {}),
    )
    .with_audio_handle(
        Box::new(MockAudioDecoder {
            resets: Arc::clone(&audio_resets),
        }),
        audio_handle,
    )
    .build()
    .expect("build pipeline");

    // Flood with >32 predicted frames, then push a config packet and an IDR packet.
    for i in 1..=60u64 {
        pipeline
            .on_video(VideoPacket {
                pts_us: i,
                is_config: false,
                codec: VideoCodec::H264,
                data: vec![0, 0, 0, 1, 0x41, 0x9A],
            })
            .expect("on_video");
    }

    pipeline
        .on_video(VideoPacket {
            pts_us: 999,
            is_config: true,
            codec: VideoCodec::H264,
            data: vec![0, 0, 0, 1, 0x67, 0x64],
        })
        .expect("on_video config");

    pipeline
        .on_audio(AudioPacket {
            pts_us: 1,
            codec: AudioCodec::AacEld,
            params: AudioStreamParams::default(),
            data: vec![1, 2, 3],
        })
        .expect("on_audio");

    std::thread::sleep(Duration::from_millis(250));
    assert!(
        decoded_pts.lock().expect("lock").contains(&999),
        "config packet must not be lost under queue pressure"
    );
    assert!(emitted_frames.load(Ordering::SeqCst) > 0);

    pipeline
        .on_event(SessionEvent::Disconnected)
        .expect("disconnect");
    std::thread::sleep(Duration::from_millis(50));

    assert_eq!(video_resets.load(Ordering::SeqCst), 1);
    assert_eq!(audio_resets.load(Ordering::SeqCst), 1);
}

#[test]
fn tee_sink_with_async_h264_file_sink_flushes_on_drop() {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let temp_path = std::env::temp_dir().join(format!("airplay_tee_test_{unique}.h264"));

    let file_sink = Arc::new(H264FileSink::create(&temp_path).expect("create file sink"));
    let tee = TeeMediaSink::new(vec![Arc::clone(&file_sink) as Arc<dyn MediaSink>]);

    let sps = vec![0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28];
    let idr = vec![0, 0, 0, 1, 0x65, 0x88, 0x84];

    tee.on_video(VideoPacket {
        pts_us: 0,
        is_config: true,
        codec: VideoCodec::H264,
        data: sps.clone(),
    })
    .expect("sps");
    tee.on_video(VideoPacket {
        pts_us: 16_666,
        is_config: false,
        codec: VideoCodec::H264,
        data: idr.clone(),
    })
    .expect("idr");

    drop(tee);
    drop(file_sink);

    let bytes = fs::read(&temp_path).expect("read captured bytes");
    let mut expected = sps;
    expected.extend_from_slice(&idr);
    assert_eq!(bytes, expected);

    let _ = fs::remove_file(&temp_path);
}

#[test]
fn link_quality_events_adapt_audio_prebuffer_without_dropping_pipeline() {
    let video_resets = Arc::new(AtomicUsize::new(0));
    let audio_resets = Arc::new(AtomicUsize::new(0));
    let decoded_pts = Arc::new(Mutex::new(Vec::new()));
    let emitted_frames = Arc::new(AtomicUsize::new(0));
    let emitted_frames_cb = Arc::clone(&emitted_frames);
    let events = Arc::new(Mutex::new(Vec::new()));
    let events_cb = Arc::clone(&events);

    let audio_handle = test_audio_handle(48_000, 2);
    let audio_observer = audio_handle.clone();
    assert_eq!(audio_observer.prebuffer_samples(), 4_800);

    let pipeline = MediaPipelineBuilder::new(
        Box::new(SlowMockVideoDecoder {
            resets: Arc::clone(&video_resets),
            decoded_pts: Arc::clone(&decoded_pts),
            delay: Duration::ZERO,
        }),
        Box::new(move |_| {
            emitted_frames_cb.fetch_add(1, Ordering::SeqCst);
        }),
        Arc::new(move |ev| {
            events_cb.lock().expect("lock").push(ev);
        }),
    )
    .with_audio_handle(
        Box::new(MockAudioDecoder {
            resets: Arc::clone(&audio_resets),
        }),
        audio_handle,
    )
    .build()
    .expect("build pipeline");

    pipeline
        .on_event(SessionEvent::LinkQuality {
            mode: QualityMode::Balanced,
            video_kbps: 2_500,
            audio_loss_pct: 2,
        })
        .expect("balanced event");
    assert_eq!(audio_observer.prebuffer_samples(), 9_600);

    pipeline
        .on_event(SessionEvent::LinkQuality {
            mode: QualityMode::Resilient,
            video_kbps: 900,
            audio_loss_pct: 8,
        })
        .expect("resilient event");
    assert_eq!(audio_observer.prebuffer_samples(), 15_360);

    pipeline
        .on_event(SessionEvent::LinkQuality {
            mode: QualityMode::High,
            video_kbps: 8_000,
            audio_loss_pct: 0,
        })
        .expect("high event");
    assert_eq!(audio_observer.prebuffer_samples(), 4_800);

    pipeline
        .on_video(VideoPacket {
            pts_us: 42,
            is_config: false,
            codec: VideoCodec::H264,
            data: vec![0, 0, 0, 1, 0x65, 0x88],
        })
        .expect("on_video");
    pipeline
        .on_audio(AudioPacket {
            pts_us: 42,
            codec: AudioCodec::AacEld,
            params: AudioStreamParams::default(),
            data: vec![1, 2, 3],
        })
        .expect("on_audio");

    let deadline = Instant::now() + Duration::from_secs(2);
    while emitted_frames.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }

    assert_eq!(emitted_frames.load(Ordering::SeqCst), 1);
    assert_eq!(decoded_pts.lock().expect("lock").as_slice(), &[42]);
    assert_eq!(video_resets.load(Ordering::SeqCst), 0);
    assert_eq!(audio_resets.load(Ordering::SeqCst), 0);
    assert_eq!(events.lock().expect("lock").len(), 3);
}

struct ResolutionMockVideoDecoder {
    resets: Arc<AtomicUsize>,
}

impl VideoDecoder for ResolutionMockVideoDecoder {
    fn decode(&mut self, packet: &VideoPacket) -> Result<Vec<DecodedVideoFrame>, MediaError> {
        let (width, height) = if packet.pts_us >= 2_000 {
            (128, 96)
        } else {
            (64, 64)
        };
        let w = width as usize;
        let h = height as usize;
        let cw = w.div_ceil(2);
        let ch = h.div_ceil(2);
        Ok(vec![DecodedVideoFrame {
            width,
            height,
            pts_us: packet.pts_us,
            color_range: ColorRange::Limited,
            color_space: ColorSpace::Bt709,
            planes: FramePlanes::Yuv420p {
                y: vec![16; w * h],
                u: vec![128; cw * ch],
                v: vec![128; cw * ch],
            },
        }])
    }

    fn flush(&mut self) -> Result<Vec<DecodedVideoFrame>, MediaError> {
        Ok(Vec::new())
    }

    fn reset(&mut self) -> Result<(), MediaError> {
        self.resets.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[test]
fn pipeline_propagates_mid_stream_resolution_change_without_reset() {
    let resets = Arc::new(AtomicUsize::new(0));
    let emitted = Arc::new(Mutex::new(Vec::new()));
    let emitted_cb = Arc::clone(&emitted);

    let pipeline = MediaPipelineBuilder::new(
        Box::new(ResolutionMockVideoDecoder {
            resets: Arc::clone(&resets),
        }),
        Box::new(move |frame| {
            emitted_cb
                .lock()
                .expect("lock")
                .push((frame.width, frame.height, frame.pts_us));
        }),
        Arc::new(|_| {}),
    )
    .build()
    .expect("build pipeline");

    pipeline
        .on_event(SessionEvent::StreamConfigured {
            width: 64,
            height: 64,
            codec: VideoCodec::H264,
        })
        .expect("config 64x64");
    pipeline
        .on_video(VideoPacket {
            pts_us: 1_000,
            is_config: false,
            codec: VideoCodec::H264,
            data: vec![0, 0, 0, 1, 0x65, 0x88],
        })
        .expect("frame 64x64");

    pipeline
        .on_event(SessionEvent::StreamConfigured {
            width: 128,
            height: 96,
            codec: VideoCodec::H264,
        })
        .expect("config 128x96");
    pipeline
        .on_video(VideoPacket {
            pts_us: 2_000,
            is_config: true,
            codec: VideoCodec::H264,
            data: vec![0, 0, 0, 1, 0x67, 0x64],
        })
        .expect("sps 128x96");
    pipeline
        .on_video(VideoPacket {
            pts_us: 2_001,
            is_config: false,
            codec: VideoCodec::H264,
            data: vec![0, 0, 0, 1, 0x65, 0x88],
        })
        .expect("frame 128x96");

    let deadline = Instant::now() + Duration::from_secs(2);
    while emitted.lock().expect("lock").len() < 3 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }

    assert_eq!(
        emitted.lock().expect("lock").as_slice(),
        &[(64, 64, 1_000), (128, 96, 2_000), (128, 96, 2_001)]
    );
    assert_eq!(resets.load(Ordering::SeqCst), 0);
}

#[cfg(all(feature = "ffmpeg", feature = "openh264"))]
#[test]
fn ffmpeg_video_decoder_handles_mid_stream_resolution_change() {
    use airplay_media::FfmpegVideoDecoder;
    use openh264::encoder::Encoder;
    use openh264::formats::YUVBuffer;

    let mut encoder = Encoder::new().expect("create encoder");
    let bs_64 = encoder
        .encode(&YUVBuffer::from_vec(vec![128u8; (64 * 64 * 3) / 2], 64, 64))
        .expect("encode 64x64")
        .to_vec();
    let bs_128 = encoder
        .encode(&YUVBuffer::from_vec(
            vec![200u8; (128 * 128 * 3) / 2],
            128,
            128,
        ))
        .expect("encode 128x128")
        .to_vec();

    let mut decoder = FfmpegVideoDecoder::new(true).expect("create FFmpeg decoder");
    let mut frames = decoder
        .decode(&VideoPacket {
            pts_us: 1_000,
            is_config: false,
            codec: VideoCodec::H264,
            data: bs_64,
        })
        .expect("decode 64x64");
    frames.extend(
        decoder
            .decode(&VideoPacket {
                pts_us: 2_000,
                is_config: false,
                codec: VideoCodec::H264,
                data: bs_128,
            })
            .expect("decode 128x128"),
    );
    frames.extend(decoder.flush().expect("flush"));

    assert_eq!(frames.len(), 2);
    assert_eq!(
        (frames[0].width, frames[0].height, frames[0].pts_us),
        (64, 64, 1_000)
    );
    assert_eq!(
        (frames[1].width, frames[1].height, frames[1].pts_us),
        (128, 128, 2_000)
    );
    for frame in &frames {
        let w = frame.width as usize;
        let h = frame.height as usize;
        let cw = w.div_ceil(2);
        let ch = h.div_ceil(2);
        match &frame.planes {
            FramePlanes::Nv12 { y, uv } => {
                assert_eq!(y.len(), w * h);
                assert_eq!(uv.len(), cw * 2 * ch);
            }
            FramePlanes::Yuv420p { y, u, v } => {
                assert_eq!(y.len(), w * h);
                assert_eq!(u.len(), cw * ch);
                assert_eq!(v.len(), cw * ch);
            }
        }
    }
}
