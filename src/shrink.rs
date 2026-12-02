//! Making images and videos smaller: images are scaled down and, for
//! JPEG, compressed again, here in Rust; videos are encoded again with
//! `ffmpeg`, when it is installed (desktop only). The result is a new
//! version of the file (see [`crate::repo::Repo::replace_blob`]): the
//! original stays as its previous version.

use crate::repo;
use image::{DynamicImage, ImageDecoder, ImageEncoder, ImageFormat};
use std::io::{BufRead, BufReader, BufWriter, Read};
use std::path::{Path, PathBuf};

/// The longest side of a shrunk image, in pixels.
pub const IMAGE_MAX_SIDE: u32 = 2560;
/// The quality JPEG images are compressed again with, of 100.
pub const JPEG_QUALITY: u8 = 85;
/// The longest side of a shrunk video, in pixels.
pub const VIDEO_MAX_SIDE: u32 = 1920;

const IMAGE_EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "webp"];
const VIDEO_EXTENSIONS: &[&str] = &["mp4", "m4v", "mov", "mkv", "webm", "avi", "3gp"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Image,
    Video,
}

/// Whether the file at `path` (in the folder) can be shrunk on this
/// device, and how: told by its extension.
pub fn kind(path: &str) -> Option<Kind> {
    let ext = extension(path)?;
    if IMAGE_EXTENSIONS.contains(&ext.as_str()) {
        Some(Kind::Image)
    } else if VIDEO_EXTENSIONS.contains(&ext.as_str()) && ffmpeg_available() {
        Some(Kind::Video)
    } else {
        None
    }
}

fn extension(path: &str) -> Option<String> {
    Path::new(path)
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
}

/// Whether `ffmpeg` and `ffprobe` can be run (asked once).
#[cfg(not(target_os = "android"))]
pub fn ffmpeg_available() -> bool {
    static FOUND: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *FOUND.get_or_init(|| {
        ["ffmpeg", "ffprobe"].iter().all(|tool| {
            command(tool)
                .arg("-version")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        })
    })
}

#[cfg(target_os = "android")]
pub fn ffmpeg_available() -> bool {
    false
}

/// Shrink blob `hash`, which the folder names `path`, into a file in the
/// folder's scratch space, and return that file; `None` if the result is
/// no smaller than the original (nothing is left behind then). `progress`
/// hears how far a video got, from 0 to 1; `cancelled` stops it. Slow:
/// run it off the UI thread, then [`repo::store_file`] the result.
pub fn shrink(
    root: &Path,
    hash: &str,
    path: &str,
    progress: &mut dyn FnMut(f32),
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<PathBuf>, String> {
    let kind = kind(path).ok_or_else(|| format!("{path}: can't shrink this kind of file"))?;
    let src = repo::blob_path_in(root, hash);
    let original = std::fs::metadata(&src)
        .map_err(|_| format!("{path} isn't on this device: download it first"))?
        .len();
    let dir = root.join(repo::TMP_DIR);
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", repo::TMP_DIR))?;
    let ext = extension(path).unwrap_or_default();
    let dst = dir.join(format!("{hash}.shrink.{ext}"));
    let made = match kind {
        Kind::Image => shrink_image(&src, &dst),
        Kind::Video => shrink_video(&src, &dst, progress, cancelled),
    };
    let smaller = made.and_then(|()| {
        std::fs::metadata(&dst)
            .map(|m| m.len() < original)
            .map_err(|e| e.to_string())
    });
    match smaller {
        Ok(true) => Ok(Some(dst)),
        Ok(false) => {
            std::fs::remove_file(&dst).ok();
            Ok(None)
        }
        Err(e) => {
            std::fs::remove_file(&dst).ok();
            Err(format!("{path}: {e}"))
        }
    }
}

/// Scale the image at `src` down to [`IMAGE_MAX_SIDE`] and write it to
/// `dst` in its own format: JPEG compressed again, PNG and WebP losslessly.
/// Its color profile and EXIF data (orientation included: the pixels
/// aren't turned) are kept.
fn shrink_image(src: &Path, dst: &Path) -> Result<(), String> {
    let reader = image::ImageReader::open(src)
        .and_then(|r| r.with_guessed_format())
        .map_err(|e| e.to_string())?;
    let format = reader.format().ok_or("not an image")?;
    let mut decoder = reader.into_decoder().map_err(|e| e.to_string())?;
    let icc = decoder.icc_profile().ok().flatten();
    let exif = decoder.exif_metadata().ok().flatten();
    let mut image = DynamicImage::from_decoder(decoder).map_err(|e| e.to_string())?;
    if image.width().max(image.height()) > IMAGE_MAX_SIDE {
        image = image.resize(
            IMAGE_MAX_SIDE,
            IMAGE_MAX_SIDE,
            image::imageops::FilterType::Lanczos3,
        );
    }
    let file = std::fs::File::create(dst).map_err(|e| e.to_string())?;
    let out = BufWriter::new(file);
    let written = match format {
        ImageFormat::Jpeg => {
            let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(out, JPEG_QUALITY);
            DynamicImage::ImageRgb8(image.to_rgb8())
                .write_with_encoder(with_metadata(encoder, icc, exif))
        }
        ImageFormat::Png => {
            let encoder = image::codecs::png::PngEncoder::new_with_quality(
                out,
                image::codecs::png::CompressionType::Best,
                image::codecs::png::FilterType::Adaptive,
            );
            image.write_with_encoder(with_metadata(encoder, icc, exif))
        }
        ImageFormat::WebP => {
            let encoder = image::codecs::webp::WebPEncoder::new_lossless(out);
            let image = if image.color().has_alpha() {
                DynamicImage::ImageRgba8(image.to_rgba8())
            } else {
                DynamicImage::ImageRgb8(image.to_rgb8())
            };
            image.write_with_encoder(with_metadata(encoder, icc, exif))
        }
        other => return Err(format!("can't shrink {other:?} images")),
    };
    written.map_err(|e| e.to_string())
}

/// `encoder`, told to write the profile and EXIF data, where it can.
fn with_metadata<E: ImageEncoder>(
    mut encoder: E,
    icc: Option<Vec<u8>>,
    exif: Option<Vec<u8>>,
) -> E {
    if let Some(icc) = icc {
        encoder.set_icc_profile(icc).ok();
    }
    if let Some(exif) = exif {
        encoder.set_exif_metadata(exif).ok();
    }
    encoder
}

/// Encode the video at `src` again into `dst`, in the container its
/// extension names, scaled down to [`VIDEO_MAX_SIDE`]: H.264 and AAC, or
/// VP9 and Opus for WebM.
fn shrink_video(
    src: &Path,
    dst: &Path,
    progress: &mut dyn FnMut(f32),
    cancelled: &dyn Fn() -> bool,
) -> Result<(), String> {
    let duration = probe_duration(src);
    let ext = dst.extension().map(|e| e.to_string_lossy().into_owned());
    let max = VIDEO_MAX_SIDE;
    // Even sides, which the encoders need; a portrait video is limited by
    // its height.
    let scale = format!(
        "scale=w='if(gte(iw,ih),trunc(min({max},iw)/2)*2,-2)':h='if(gte(iw,ih),-2,trunc(min({max},ih)/2)*2)'"
    );
    let mut cmd = command("ffmpeg");
    cmd.args(["-nostdin", "-hide_banner", "-loglevel", "error", "-y", "-i"])
        .arg(src)
        .args(["-map_metadata", "0", "-vf", &scale]);
    match ext.as_deref() {
        Some("webm") => cmd.args([
            "-c:v",
            "libvpx-vp9",
            "-crf",
            "34",
            "-b:v",
            "0",
            "-c:a",
            "libopus",
            "-b:a",
            "96k",
        ]),
        _ => cmd.args([
            "-c:v", "libx264", "-preset", "medium", "-crf", "26", "-c:a", "aac", "-b:a", "128k",
        ]),
    };
    if matches!(ext.as_deref(), Some("mp4" | "m4v" | "mov" | "3gp")) {
        cmd.args(["-movflags", "+faststart"]);
    }
    cmd.args(["-progress", "pipe:1", "-nostats"])
        .arg(dst)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("cannot run ffmpeg: {e}"))?;
    let mut stderr = child.stderr.take().unwrap();
    let errors = std::thread::spawn(move || {
        let mut text = String::new();
        stderr.read_to_string(&mut text).ok();
        text
    });
    let stdout = BufReader::new(child.stdout.take().unwrap());
    for line in stdout.lines() {
        if cancelled() {
            child.kill().ok();
            child.wait().ok();
            return Err("cancelled".to_owned());
        }
        let Ok(line) = line else { break };
        if let (Some(us), Some(total)) = (line.strip_prefix("out_time_us="), duration)
            && let Ok(us) = us.trim().parse::<f64>()
        {
            progress((us / 1e6 / total).clamp(0.0, 1.0) as f32);
        }
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    let errors = errors.join().unwrap_or_default();
    if status.success() {
        Ok(())
    } else {
        let last = errors.lines().last().unwrap_or("no details");
        Err(format!("ffmpeg failed: {last}"))
    }
}

/// The length of the video at `src`, in seconds, if ffprobe tells.
fn probe_duration(src: &Path) -> Option<f64> {
    let output = command("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(src)
        .output()
        .ok()?;
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .ok()
        .filter(|d: &f64| *d > 0.0)
}

/// A command for `program`, which on Windows opens no console window.
#[cfg_attr(target_os = "android", allow(dead_code))]
fn command(program: &str) -> std::process::Command {
    #[allow(unused_mut)]
    let mut cmd = std::process::Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_images_are_scaled_down_in_their_own_format() {
        let root = std::env::temp_dir().join(format!("mbr-shrink-{}", std::process::id()));
        std::fs::remove_dir_all(&root).ok();
        let hash = "ab".repeat(32);
        let blob = repo::blob_path_in(&root, &hash);
        std::fs::create_dir_all(blob.parent().unwrap()).unwrap();
        let noise = image::RgbImage::from_fn(IMAGE_MAX_SIDE * 2, 300, |x, y| {
            image::Rgb([(x * 7 + y * 13) as u8, (x ^ y) as u8, (x * y) as u8])
        });
        noise.save_with_format(&blob, ImageFormat::Png).unwrap();

        let shrunk = shrink(&root, &hash, "dir/pic.PNG", &mut |_| {}, &|| false)
            .unwrap()
            .expect("smaller");
        let image = image::open(&shrunk).unwrap();
        assert_eq!((image.width(), image.height()), (IMAGE_MAX_SIDE, 150));
        assert_eq!(
            image::ImageReader::open(&shrunk)
                .unwrap()
                .with_guessed_format()
                .unwrap()
                .format(),
            Some(ImageFormat::Png)
        );

        // Already small, and lossless: nothing to gain.
        let small = image::imageops::thumbnail(&noise, 64, 8);
        small.save_with_format(&blob, ImageFormat::Png).unwrap();
        std::fs::remove_file(&shrunk).unwrap();
        assert_eq!(
            shrink(&root, &hash, "pic.png", &mut |_| {}, &|| false).unwrap(),
            None
        );
        assert!(shrink(&root, &hash, "notes.txt", &mut |_| {}, &|| false).is_err());
        std::fs::remove_dir_all(&root).ok();
    }
}
