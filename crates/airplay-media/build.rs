//! Copies FFmpeg shared DLLs into the Cargo target output directory on Windows.

use std::env;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

fn main() {
    println!("cargo:rerun-if-env-changed=FFMPEG_DIR");
    println!("cargo:rerun-if-changed=../../third_party/ffmpeg/bin");

    if env::var_os("CARGO_FEATURE_FFMPEG").is_none() {
        return;
    }

    let Some(bin_dir) = resolve_ffmpeg_bin_dir() else {
        return;
    };
    let Ok(out_dir) = env::var("OUT_DIR") else {
        return;
    };
    let Ok(profile) = env::var("PROFILE") else {
        return;
    };

    let Some(profile_dir) = Path::new(&out_dir)
        .ancestors()
        .find(|p| p.file_name() == Some(OsStr::new(&profile)))
        .map(Path::to_path_buf)
    else {
        return;
    };

    let Ok(entries) = fs::read_dir(&bin_dir) else {
        return;
    };

    for entry in entries.flatten() {
        let src = entry.path();
        if src.extension().and_then(|ext| ext.to_str()) != Some("dll") {
            continue;
        }
        let Some(name) = src.file_name() else {
            continue;
        };
        let dst = profile_dir.join(name);
        if needs_copy(&src, &dst)
            && let Err(err) = fs::copy(&src, &dst)
        {
            println!(
                "cargo:warning=failed to copy FFmpeg DLL {}: {err}",
                src.display()
            );
        }
    }
}

fn resolve_ffmpeg_bin_dir() -> Option<PathBuf> {
    if let Ok(ffmpeg_dir) = env::var("FFMPEG_DIR") {
        let path = PathBuf::from(ffmpeg_dir);
        let candidate = if path.is_relative() {
            env::var("CARGO_MANIFEST_DIR")
                .map(|manifest| {
                    PathBuf::from(manifest)
                        .join("../../")
                        .join(&path)
                        .join("bin")
                })
                .unwrap_or_else(|_| path.join("bin"))
        } else {
            path.join("bin")
        };
        if candidate.is_dir() {
            return Some(candidate);
        }
    }

    let manifest_dir = env::var("CARGO_MANIFEST_DIR").ok()?;
    let fallback = PathBuf::from(manifest_dir).join("../../third_party/ffmpeg/bin");
    if fallback.is_dir() {
        Some(fallback)
    } else {
        None
    }
}

fn needs_copy(src: &Path, dst: &Path) -> bool {
    let Ok(src_meta) = fs::metadata(src) else {
        return false;
    };
    let Ok(dst_meta) = fs::metadata(dst) else {
        return true;
    };
    if src_meta.len() != dst_meta.len() {
        return true;
    }
    match (src_meta.modified(), dst_meta.modified()) {
        (Ok(src_time), Ok(dst_time)) => src_time > dst_time,
        _ => false,
    }
}
