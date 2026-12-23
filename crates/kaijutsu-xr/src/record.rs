//! Pure-Rust YUV4MPEG2 (`.y4m`) clip recorder for shareable 16:9 VR captures.
//!
//! Writes uncompressed I420 (4:2:0) frames directly to timestamped `.y4m` files
//! inside a target directory with zero external crate dependencies and zero
//! subprocess spawning. Encode later with a single command:
//! `ffmpeg -i <clip.y4m> -c:v libx264 -crf 18 -pix_fmt yuv420p <clip.mp4>`.

use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{SystemTime, UNIX_EPOCH};

/// Default capture dimensions and cadence (1280x720 @ 30 fps ≈ 41 MB/s I420).
pub const DEFAULT_RECORD_WIDTH: u32 = 1280;
pub const DEFAULT_RECORD_HEIGHT: u32 = 720;
pub const DEFAULT_RECORD_FPS: u32 = 30;

/// Summary emitted when a clip finishes flushing to disk.
#[derive(Debug, Clone)]
pub struct CaptureSummary {
    pub path: PathBuf,
    pub frames: u64,
    pub dropped: u64,
}

/// Format the ASCII YUV4MPEG2 header for progressive 4:2:0 frames.
pub fn y4m_header(width: u32, height: u32, fps: u32) -> Vec<u8> {
    format!("YUV4MPEG2 W{width} H{height} F{fps}:1 Ip A1:1 C420\n").into_bytes()
}

/// Convert packed RGBA8 pixels (sRGB) into BT.709 limited-range I420 planes.
///
/// Requires even `width` and `height`. `out` is resized to `width * height * 3 / 2`.
pub fn rgba_to_i420(rgba: &[u8], width: usize, height: usize, out: &mut Vec<u8>) {
    debug_assert_eq!(width % 2, 0);
    debug_assert_eq!(height % 2, 0);
    debug_assert_eq!(rgba.len(), width * height * 4);

    let y_size = width * height;
    let uv_size = (width / 2) * (height / 2);
    out.resize(y_size + uv_size * 2, 0);
    let (y_plane, uv_planes) = out.split_at_mut(y_size);
    let (u_plane, v_plane) = uv_planes.split_at_mut(uv_size);

    for row in 0..height {
        let r_off = row * width * 4;
        let y_off = row * width;
        for col in 0..width {
            let p = r_off + col * 4;
            let r = i32::from(rgba[p]);
            let g = i32::from(rgba[p + 1]);
            let b = i32::from(rgba[p + 2]);
            // BT.709 studio-swing luma (16..235) in fixed point (scale 256).
            let y = ((47 * r + 157 * g + 16 * b + 128) >> 8) + 16;
            y_plane[y_off + col] = y.clamp(16, 235) as u8;
        }
    }

    let uv_w = width / 2;
    for row in 0..(height / 2) {
        let r0 = (row * 2) * width * 4;
        let r1 = (row * 2 + 1) * width * 4;
        for col in 0..uv_w {
            let c0 = col * 2 * 4;
            let c1 = c0 + 4;
            // Average 2x2 block before chroma conversion.
            let r = (i32::from(rgba[r0 + c0])
                + i32::from(rgba[r0 + c1])
                + i32::from(rgba[r1 + c0])
                + i32::from(rgba[r1 + c1]))
                >> 2;
            let g = (i32::from(rgba[r0 + c0 + 1])
                + i32::from(rgba[r0 + c1 + 1])
                + i32::from(rgba[r1 + c0 + 1])
                + i32::from(rgba[r1 + c1 + 1]))
                >> 2;
            let b = (i32::from(rgba[r0 + c0 + 2])
                + i32::from(rgba[r0 + c1 + 2])
                + i32::from(rgba[r1 + c0 + 2])
                + i32::from(rgba[r1 + c1 + 2]))
                >> 2;
            // BT.709 studio-swing chroma (16..240) in fixed point (scale 256).
            let u = ((-26 * r - 87 * g + 112 * b + 128) >> 8) + 128;
            let v = ((112 * r - 102 * g - 10 * b + 128) >> 8) + 128;
            let idx = row * uv_w + col;
            u_plane[idx] = u.clamp(16, 240) as u8;
            v_plane[idx] = v.clamp(16, 240) as u8;
        }
    }
}

fn timestamp_filename() -> String {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("kaijutsu-xr-{ms}.y4m")
}

/// Active background `.y4m` clip writer. Dropping stops and flushes cleanly.
pub struct Y4mRecorder {
    tx: Option<mpsc::SyncSender<Vec<u8>>>,
    worker: Option<JoinHandle<CaptureSummary>>,
    path: PathBuf,
    dropped: u64,
}

impl Y4mRecorder {
    /// Start writing a new timestamped `.y4m` file inside `dir`.
    pub fn start(dir: &Path, width: u32, height: u32, fps: u32) -> std::io::Result<Self> {
        fs::create_dir_all(dir)?;
        let path = dir.join(timestamp_filename());
        let file = File::create(&path)?;
        let mut writer = BufWriter::with_capacity(4 * 1024 * 1024, file);
        writer.write_all(&y4m_header(width, height, fps))?;

        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(4);
        let worker_path = path.clone();
        let w = width as usize;
        let h = height as usize;
        let worker = std::thread::Builder::new()
            .name("kaijutsu-xr-record".into())
            .spawn(move || {
                let mut i420 = Vec::with_capacity(w * h * 3 / 2);
                let mut frames = 0u64;
                while let Ok(rgba) = rx.recv() {
                    if rgba.len() != w * h * 4 {
                        continue;
                    }
                    rgba_to_i420(&rgba, w, h, &mut i420);
                    if writer.write_all(b"FRAME\n").is_err() || writer.write_all(&i420).is_err() {
                        break;
                    }
                    frames += 1;
                }
                let _ = writer.flush();
                CaptureSummary {
                    path: worker_path,
                    frames,
                    dropped: 0,
                }
            })?;

        Ok(Self {
            tx: Some(tx),
            worker: Some(worker),
            path,
            dropped: 0,
        })
    }

    /// Path of the active `.y4m` file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Queue one RGBA8 frame without blocking the HMD render loop.
    pub fn try_submit(&mut self, rgba: Vec<u8>) {
        if let Some(tx) = self.tx.as_ref()
            && tx.try_send(rgba).is_err()
        {
            self.dropped += 1;
        }
    }

    /// Stop recording, flush the background writer, and return capture stats.
    pub fn stop(mut self) -> CaptureSummary {
        self.tx.take();
        if let Some(handle) = self.worker.take()
            && let Ok(mut summary) = handle.join()
        {
            summary.dropped = self.dropped;
            return summary;
        }
        CaptureSummary {
            path: self.path.clone(),
            frames: 0,
            dropped: self.dropped,
        }
    }
}

impl Drop for Y4mRecorder {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn y4m_header_matches_spec() {
        assert_eq!(
            y4m_header(1280, 720, 30),
            b"YUV4MPEG2 W1280 H720 F30:1 Ip A1:1 C420\n"
        );
    }

    #[test]
    fn rgba_to_i420_packs_planes_and_studio_range() {
        // 2x2 solid white, then 2x2 solid black.
        let white = [255u8, 255, 255, 255].repeat(4);
        let mut out = Vec::new();
        rgba_to_i420(&white, 2, 2, &mut out);
        assert_eq!(out.len(), 6); // 4 Y + 1 U + 1 V
        assert!((234..=235).contains(&out[0]));
        assert!((127..=129).contains(&out[4]));
        assert!((127..=129).contains(&out[5]));

        let black = [0u8, 0, 0, 255].repeat(4);
        rgba_to_i420(&black, 2, 2, &mut out);
        assert_eq!(out[0], 16);
        assert_eq!(out[4], 128);
        assert_eq!(out[5], 128);
    }
}
