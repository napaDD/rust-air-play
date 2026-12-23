//! Non-blocking Annex-B H.264 file dump sink backed by a dedicated writer thread.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use airplay_core::{AudioPacket, CoreError, MediaSink, SessionEvent, VideoPacket};
use tracing::{info, warn};

const FILE_QUEUE_CAPACITY: usize = 256;

enum FileCmd {
    Write(VideoPacket),
    Flush(SyncSender<Result<(), std::io::Error>>),
    FlushAndReset(SyncSender<Result<(), std::io::Error>>),
}

/// Writes incoming Annex-B video packets to a raw `.h264` file on a background writer thread.
pub struct H264FileSink {
    path: PathBuf,
    cmd_tx: Mutex<Option<SyncSender<FileCmd>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
    frames_written: AtomicU64,
    bytes_written: AtomicU64,
}

impl H264FileSink {
    /// Creates or truncates the output `.h264` file at `path` and starts the writer thread.
    pub fn create(path: impl AsRef<Path>) -> Result<Self, CoreError> {
        let path = path.as_ref().to_path_buf();
        let file = File::create(&path)?;
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<FileCmd>(FILE_QUEUE_CAPACITY);

        let worker_path = path.clone();
        let handle = thread::Builder::new()
            .name(String::from("airplay-h264-writer"))
            .spawn(move || run_writer(file, worker_path, cmd_rx))?;

        Ok(Self {
            path,
            cmd_tx: Mutex::new(Some(cmd_tx)),
            worker: Mutex::new(Some(handle)),
            frames_written: AtomicU64::new(0),
            bytes_written: AtomicU64::new(0),
        })
    }

    /// Returns the destination file path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the total number of non-config video frames queued/written.
    #[must_use]
    pub fn frames_written(&self) -> u64 {
        self.frames_written.load(Ordering::Relaxed)
    }

    /// Returns the total number of Annex-B bytes queued/written (including SPS/PPS headers).
    #[must_use]
    pub fn bytes_written(&self) -> u64 {
        self.bytes_written.load(Ordering::Relaxed)
    }

    /// Flushes buffered data to disk synchronously by synchronizing with the writer thread.
    pub fn flush(&self) -> Result<(), CoreError> {
        self.send_flush_cmd(false)
    }

    fn send_flush_cmd(&self, reset_stats_timer: bool) -> Result<(), CoreError> {
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        let cmd = if reset_stats_timer {
            FileCmd::FlushAndReset(ack_tx)
        } else {
            FileCmd::Flush(ack_tx)
        };

        let send_res = {
            let guard = self
                .cmd_tx
                .lock()
                .map_err(|_| CoreError::Sink(String::from("H264FileSink mutex poisoned")))?;
            let Some(tx) = guard.as_ref() else {
                return Ok(());
            };
            tx.send(cmd)
        };

        send_res.map_err(|_| CoreError::Sink(String::from("H264FileSink writer thread exited")))?;

        let io_res = ack_rx
            .recv()
            .map_err(|_| CoreError::Sink(String::from("H264FileSink flush ACK dropped")))?;
        io_res?;
        Ok(())
    }
}

fn run_writer(file: File, path: PathBuf, cmd_rx: mpsc::Receiver<FileCmd>) {
    let mut writer = BufWriter::new(file);
    let mut started_at: Option<Instant> = None;
    let mut session_frames = 0u64;
    let mut session_bytes = 0u64;

    while let Ok(cmd) = cmd_rx.recv() {
        match cmd {
            FileCmd::Write(packet) => {
                if started_at.is_none() {
                    started_at = Some(Instant::now());
                }
                if let Err(err) = writer.write_all(&packet.data) {
                    warn!(path = %path.display(), error = %err, "failed writing H.264 packet");
                    continue;
                }
                session_bytes = session_bytes.saturating_add(packet.data.len() as u64);
                if !packet.is_config {
                    session_frames += 1;
                    if session_frames.is_multiple_of(60) {
                        let elapsed_secs = started_at.map_or(0.0, |t| t.elapsed().as_secs_f64());
                        let fps = if elapsed_secs > 0.0 {
                            session_frames as f64 / elapsed_secs
                        } else {
                            0.0
                        };
                        let kbps = if elapsed_secs > 0.0 {
                            (session_bytes as f64 * 8.0 / 1000.0) / elapsed_secs
                        } else {
                            0.0
                        };
                        info!(
                            frames = session_frames,
                            total_bytes = session_bytes,
                            fps = format_args!("{fps:.1}"),
                            kbps = format_args!("{kbps:.0}"),
                            "H264FileSink stream stats"
                        );
                    }
                }
            }
            FileCmd::Flush(ack) => {
                let _ = ack.send(writer.flush());
            }
            FileCmd::FlushAndReset(ack) => {
                let res = writer.flush();
                started_at = None;
                session_frames = 0;
                session_bytes = 0;
                let _ = ack.send(res);
            }
        }
    }

    let _ = writer.flush();
}

impl MediaSink for H264FileSink {
    fn on_video(&self, packet: VideoPacket) -> Result<(), CoreError> {
        let len = packet.data.len() as u64;
        let is_config = packet.is_config;

        let guard = self
            .cmd_tx
            .lock()
            .map_err(|_| CoreError::Sink(String::from("H264FileSink mutex poisoned")))?;
        let Some(tx) = guard.as_ref() else {
            return Ok(());
        };

        match tx.try_send(FileCmd::Write(packet)) {
            Ok(()) => {
                self.bytes_written.fetch_add(len, Ordering::Relaxed);
                if !is_config {
                    self.frames_written.fetch_add(1, Ordering::Relaxed);
                }
            }
            Err(TrySendError::Full(_)) => {
                warn!("H264FileSink queue full; dropped packet");
            }
            Err(TrySendError::Disconnected(_)) => {
                warn!("H264FileSink writer thread disconnected");
            }
        }

        Ok(())
    }

    fn on_audio(&self, _packet: AudioPacket) -> Result<(), CoreError> {
        Ok(())
    }

    fn on_event(&self, event: SessionEvent) -> Result<(), CoreError> {
        match event {
            SessionEvent::Connected { client_addr } => {
                info!(%client_addr, "session connected");
            }
            SessionEvent::StreamConfigured {
                width,
                height,
                codec,
            } => {
                info!(width, height, ?codec, "video stream configured");
            }
            SessionEvent::LinkQuality { .. } | SessionEvent::VolumeChanged { .. } => {}
            SessionEvent::Disconnected => {
                self.send_flush_cmd(true)?;
                info!(
                    frames = self.frames_written(),
                    bytes = self.bytes_written(),
                    path = %self.path.display(),
                    "session disconnected; flushed H.264 capture"
                );
            }
        }
        Ok(())
    }
}

impl Drop for H264FileSink {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.cmd_tx.lock() {
            guard.take();
        }
        if let Ok(mut guard) = self.worker.lock()
            && let Some(handle) = guard.take()
        {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    use airplay_core::VideoCodec;

    use super::*;

    #[test]
    fn h264_file_sink_writes_config_and_frames_and_tracks_counts() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let temp_path = std::env::temp_dir().join(format!("airplay_sink_test_{unique}.h264"));

        let sink = H264FileSink::create(&temp_path).expect("create sink");
        let sps_pps = vec![0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0, 0, 0, 1, 0x68, 0xEE];
        let idr = vec![0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21];

        sink.on_video(VideoPacket {
            pts_us: 0,
            is_config: true,
            codec: VideoCodec::H264,
            data: sps_pps.clone(),
        })
        .expect("write config");
        sink.on_video(VideoPacket {
            pts_us: 16_666,
            is_config: false,
            codec: VideoCodec::H264,
            data: idr.clone(),
        })
        .expect("write idr");
        sink.on_event(SessionEvent::Disconnected).expect("flush");

        assert_eq!(sink.frames_written(), 1);
        assert_eq!(sink.bytes_written(), (sps_pps.len() + idr.len()) as u64);

        let disk_bytes = fs::read(&temp_path).expect("read captured file");
        let mut expected = sps_pps;
        expected.extend_from_slice(&idr);
        assert_eq!(disk_bytes, expected);

        drop(sink);
        let _ = fs::remove_file(&temp_path);
    }
}
