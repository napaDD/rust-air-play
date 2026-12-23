//! AirPlay Mirroring receiver application for Windows (FFmpeg D3D11VA + audio + GPU window).

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use airplay_app::{
    DecoderChoice, QualityPreset, build_filter_spec, create_video_decoder, setup_audio_pipeline,
};
use airplay_core::{DeviceConfig, MediaSink, VolumeControl};
use airplay_media::{H264FileSink, MediaPipelineBuilder, TeeMediaSink};
use airplay_protocol::AirPlayServer;
use airplay_ui::{RendererConfig, UiHandle};
use anyhow::{Context, Result};
use clap::Parser;
use tokio::sync::watch;
use tracing::{error, info};
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "airplay-app",
    version,
    about = "Rust AirPlay Mirroring receiver (FFmpeg D3D11VA + AAC-ELD audio + wgpu display)"
)]
struct Cli {
    /// Advertised device name shown in iOS Screen Mirroring.
    #[arg(long)]
    name: Option<String>,

    /// TCP port for the RTSP control server.
    #[arg(long)]
    rtsp_port: Option<u16>,

    /// TCP port for the mirroring video stream.
    #[arg(long)]
    mirror_port: Option<u16>,

    /// UDP port for the RAOP audio stream.
    #[arg(long)]
    audio_port: Option<u16>,

    /// UDP port for timing synchronization.
    #[arg(long)]
    timing_port: Option<u16>,

    /// Advertised display quality preset (`balanced` = 1080p@60, `4k` = 2160p@60, `low` = 720p@30).
    #[arg(long, value_enum, default_value_t = QualityPreset::Balanced)]
    quality: QualityPreset,

    /// Enable 4K UHD (`3840x2160 @ 60`) advertised display resolution.
    #[arg(long = "4k", default_value_t = false)]
    uhd_4k: bool,

    /// Override advertised display width in pixels.
    #[arg(long)]
    width: Option<u32>,

    /// Override advertised display height in pixels.
    #[arg(long)]
    height: Option<u32>,

    /// Override advertised refresh rate / max FPS.
    #[arg(long)]
    fps: Option<u32>,

    /// Video decoder backend (`auto` prefers FFmpeg D3D11VA with OpenH264 fallback).
    #[arg(long, value_enum, default_value_t = DecoderChoice::Auto)]
    decoder: DecoderChoice,

    /// Initial app-only audio volume percentage (`0..=100`).
    #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u8).range(0..=100))]
    volume: u8,

    /// Start with app audio muted.
    #[arg(long, default_value_t = false)]
    muted: bool,

    /// Disable audio playback output.
    #[arg(long, default_value_t = false)]
    no_audio: bool,

    /// Optional output path to also dump raw Annex-B H.264 stream (defaults to capture.h264 in --headless mode).
    #[arg(long)]
    dump_h264: Option<PathBuf>,

    /// Run without a GUI window (captures H.264 stream to disk until Ctrl+C).
    #[arg(long, default_value_t = false)]
    headless: bool,

    /// Disable automatic update check on startup.
    #[arg(long, default_value_t = false)]
    no_update_check: bool,

    /// Force update check on startup (including in debug builds).
    #[arg(long, default_value_t = false)]
    check_updates: bool,

    /// Log filter level (e.g. error, warn, info, debug, trace).
    #[arg(long, default_value = "info")]
    log_level: String,
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    let filter_spec = build_filter_spec(&cli.log_level);
    let env_filter = EnvFilter::try_new(&filter_spec)
        .or_else(|_| EnvFilter::try_from_default_env())
        .unwrap_or_else(|_| EnvFilter::new("info"));

    tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_target(true)
        .init();

    let defaults = DeviceConfig::default();
    let (display_width, display_height, refresh_rate) = cli
        .quality
        .resolve_display(cli.uhd_4k, cli.width, cli.height, cli.fps);
    let config = DeviceConfig {
        name: cli.name.unwrap_or(defaults.name),
        rtsp_port: cli.rtsp_port.unwrap_or(defaults.rtsp_port),
        mirror_port: cli.mirror_port.unwrap_or(defaults.mirror_port),
        audio_port: cli.audio_port.unwrap_or(defaults.audio_port),
        timing_port: cli.timing_port.unwrap_or(defaults.timing_port),
        display_width,
        display_height,
        refresh_rate,
        ..defaults
    };
    config
        .validate()
        .context("invalid receiver configuration")?;

    let volume = Arc::new(VolumeControl::new(f32::from(cli.volume) / 100.0, cli.muted));

    info!(
        device_name = %config.name,
        device_id = %config.mac_colon_string(),
        rtsp_port = config.rtsp_port,
        mirror_port = config.mirror_port,
        audio_port = config.audio_port,
        timing_port = config.timing_port,
        display_width = config.display_width,
        display_height = config.display_height,
        refresh_rate = config.refresh_rate,
        volume = cli.volume,
        muted = cli.muted,
        headless = cli.headless,
        "starting AirPlay Mirroring receiver"
    );
    info!(
        "Windows reminder: ensure your Wi-Fi/LAN network profile is Private and allow UDP 5353, TCP {}, TCP {}, UDP {}, UDP {} in Windows Firewall",
        config.rtsp_port, config.mirror_port, config.audio_port, config.timing_port
    );

    if cli.headless {
        let capture_path = cli
            .dump_h264
            .unwrap_or_else(|| PathBuf::from("capture.h264"));
        run_headless(config, capture_path, volume)
    } else {
        run_gui(
            config,
            cli.decoder,
            cli.no_audio,
            cli.dump_h264,
            volume,
            cli.no_update_check,
            cli.check_updates,
        )
    }
}

fn run_headless(
    config: DeviceConfig,
    capture_path: PathBuf,
    volume: Arc<VolumeControl>,
) -> Result<()> {
    let rt = tokio::runtime::Runtime::new().context("failed to initialize Tokio runtime")?;
    rt.block_on(async move {
        let sink = Arc::new(H264FileSink::create(&capture_path).with_context(|| {
            format!("failed to create capture file {}", capture_path.display())
        })?);
        info!(capture_path = %sink.path().display(), "headless H.264 capture active");

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let server = AirPlayServer::new(config, Arc::clone(&sink) as Arc<dyn MediaSink>)
            .with_volume_control(volume);
        let mut server_handle = tokio::spawn(async move { server.run(shutdown_rx).await });

        let outcome = tokio::select! {
            ctrlc_res = tokio::signal::ctrl_c() => {
                ctrlc_res.context("failed to listen for Ctrl+C")?;
                info!("Ctrl+C received, shutting down AirPlay receiver");
                let _ = shutdown_tx.send(true);
                server_handle
                    .await
                    .context("AirPlay server task panicked")?
            }
            server_res = &mut server_handle => {
                server_res.context("AirPlay server task panicked")?
            }
        };
        outcome.context("AirPlay server exited with error")?;

        sink.flush().context("failed to flush H.264 capture file")?;
        info!(
            frames = sink.frames_written(),
            bytes = sink.bytes_written(),
            path = %sink.path().display(),
            "shutdown complete"
        );
        Ok(())
    })
}

fn run_gui(
    config: DeviceConfig,
    decoder_choice: DecoderChoice,
    no_audio: bool,
    dump_h264: Option<PathBuf>,
    volume: Arc<VolumeControl>,
    no_update_check: bool,
    check_updates: bool,
) -> Result<()> {
    let file_sink = match dump_h264 {
        Some(path) => {
            let sink =
                Arc::new(H264FileSink::create(&path).with_context(|| {
                    format!("failed to create capture file {}", path.display())
                })?);
            info!(capture_path = %sink.path().display(), "teeing raw H.264 stream to disk");
            Some(sink)
        }
        None => None,
    };

    let video_decoder = create_video_decoder(decoder_choice)?;
    let audio_setup = setup_audio_pipeline(no_audio, Arc::clone(&volume));

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let server_thread: Arc<Mutex<Option<JoinHandle<()>>>> = Arc::new(Mutex::new(None));
    let server_error: Arc<Mutex<Option<anyhow::Error>>> = Arc::new(Mutex::new(None));

    let renderer_config = RendererConfig {
        title: config.name.clone(),
        volume: Arc::clone(&volume),
        ..RendererConfig::default()
    };

    let server_thread_ready = Arc::clone(&server_thread);
    let server_error_ready = Arc::clone(&server_error);
    let shutdown_tx_ctrlc = shutdown_tx.clone();
    let file_sink_for_thread = file_sink.clone();
    let volume_for_server = volume;

    let on_ready = move |ui: UiHandle| {
        airplay_app::updater::spawn_startup_update_check(
            ui.clone(),
            no_update_check,
            check_updates,
        );

        let ui_frame = ui.clone();
        let ui_event = ui.clone();
        let ui_ctrlc = ui;

        let mut builder = MediaPipelineBuilder::new(
            video_decoder,
            Box::new(move |frame| ui_frame.push_frame(frame)),
            Arc::new(move |event| ui_event.push_session_event(event)),
        );
        if let Some((audio_decoder, audio_output)) = audio_setup {
            builder = builder.with_audio(audio_decoder, audio_output);
        }

        let pipeline = match builder.build() {
            Ok(p) => Arc::new(p),
            Err(err) => {
                error!(error = %err, "failed to start media decoder pipeline");
                if let Ok(mut guard) = server_error_ready.lock() {
                    *guard = Some(
                        anyhow::Error::new(err).context("failed to start media decoder pipeline"),
                    );
                }
                ui_ctrlc.request_shutdown();
                return;
            }
        };

        let sink: Arc<dyn MediaSink> = match file_sink_for_thread {
            Some(fsink) => Arc::new(TeeMediaSink::new(vec![
                fsink as Arc<dyn MediaSink>,
                pipeline as Arc<dyn MediaSink>,
            ])),
            None => pipeline as Arc<dyn MediaSink>,
        };

        let server_error_bg = Arc::clone(&server_error_ready);
        let ui_bg = ui_ctrlc.clone();
        let spawn_res = thread::Builder::new()
            .name(String::from("airplay-server"))
            .spawn(move || {
                let rt = match tokio::runtime::Runtime::new() {
                    Ok(rt) => rt,
                    Err(err) => {
                        error!(error = %err, "failed to create Tokio runtime for AirPlay server");
                        if let Ok(mut guard) = server_error_bg.lock() {
                            *guard = Some(
                                anyhow::Error::new(err).context("failed to create Tokio runtime"),
                            );
                        }
                        ui_bg.request_shutdown();
                        return;
                    }
                };
                rt.block_on(async move {
                    let ctrlc_tx = shutdown_tx_ctrlc.clone();
                    let ctrlc_ui = ui_bg.clone();
                    tokio::spawn(async move {
                        if tokio::signal::ctrl_c().await.is_ok() {
                            info!("Ctrl+C received, closing mirror window");
                            let _ = ctrlc_tx.send(true);
                            ctrlc_ui.request_shutdown();
                        }
                    });

                    let server =
                        AirPlayServer::new(config, sink).with_volume_control(volume_for_server);
                    if let Err(err) = server.run(shutdown_rx).await {
                        error!(error = %err, "AirPlay server exited with error");
                        if let Ok(mut guard) = server_error_bg.lock() {
                            *guard = Some(
                                anyhow::Error::new(err).context("AirPlay server exited with error"),
                            );
                        }
                        ui_bg.request_shutdown();
                    }
                });
            });

        match spawn_res {
            Ok(handle) => {
                if let Ok(mut guard) = server_thread_ready.lock() {
                    *guard = Some(handle);
                }
            }
            Err(err) => {
                error!(error = %err, "failed to spawn AirPlay server thread");
                if let Ok(mut guard) = server_error_ready.lock() {
                    *guard = Some(
                        anyhow::Error::new(err).context("failed to spawn AirPlay server thread"),
                    );
                }
                ui_ctrlc.request_shutdown();
            }
        }
    };

    // Never block the winit UI thread on `handle.join()`; signal shutdown here and join after `run_window`.
    let on_close = move || {
        info!("window closed, signaling AirPlay server shutdown");
        let _ = shutdown_tx.send(true);
    };

    let ui_res =
        airplay_ui::run_window(renderer_config, on_ready, on_close).context("mirror window failed");

    if let Ok(mut guard) = server_thread.lock()
        && let Some(handle) = guard.take()
    {
        let _ = handle.join();
    }

    if let Some(sink) = file_sink {
        sink.flush().context("failed to flush H.264 capture file")?;
    }

    ui_res?;
    if let Ok(mut guard) = server_error.lock()
        && let Some(err) = guard.take()
    {
        return Err(err);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_volume_and_muted_defaults() {
        let cli = Cli::try_parse_from(["airplay-app"]).expect("default CLI should parse");
        assert_eq!(cli.volume, 100);
        assert!(!cli.muted);

        let vc = VolumeControl::new(f32::from(cli.volume) / 100.0, cli.muted);
        assert!((vc.volume() - 1.0).abs() < 1e-6);
        assert!(!vc.is_muted());
    }

    #[test]
    fn cli_volume_valid_boundaries_and_muted_state() {
        for (raw, expected) in [(0u8, 0.0f32), (50, 0.5), (100, 1.0)] {
            let cli = Cli::try_parse_from(["airplay-app", "--volume", &raw.to_string()])
                .expect("valid volume should parse");
            assert_eq!(cli.volume, raw);
            assert!(!cli.muted);

            let vc = VolumeControl::new(f32::from(cli.volume) / 100.0, cli.muted);
            assert!((vc.volume() - expected).abs() < 1e-6);
            assert!(!vc.is_muted());
        }

        let muted_cli = Cli::try_parse_from(["airplay-app", "--volume", "50", "--muted"])
            .expect("--muted with --volume should parse");
        assert_eq!(muted_cli.volume, 50);
        assert!(muted_cli.muted);

        let vc = VolumeControl::new(f32::from(muted_cli.volume) / 100.0, muted_cli.muted);
        assert!((vc.volume() - 0.5).abs() < 1e-6);
        assert!(vc.is_muted());
    }

    #[test]
    fn cli_volume_rejects_out_of_range() {
        assert!(Cli::try_parse_from(["airplay-app", "--volume", "101"]).is_err());
    }
}
