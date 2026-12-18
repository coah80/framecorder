use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use crate::gpu::Nv12Layout;

pub const TIMEOUT: Duration = Duration::from_secs(3);

pub struct Screenshots {
    requests: Receiver<PathBuf>,
    pending: Option<(PathBuf, Instant)>,
    jobs: SyncSender<(PathBuf, OwnedFd)>,
    finished: Receiver<()>,
    held: Option<usize>,
}

impl Screenshots {
    pub fn start(layout: Nv12Layout) -> Result<(Self, SyncSender<PathBuf>, thread::JoinHandle<()>)> {
        let (tx, requests) = mpsc::sync_channel(1);
        let (jobs, work) = mpsc::sync_channel::<(PathBuf, OwnedFd)>(1);
        let (done, finished) = mpsc::channel();
        let writer = thread::Builder::new().name("screenshot".into()).spawn(move || {
            crate::writer::lower_priority();
            for (path, fd) in work {
                let result = save(&path, fd, layout);
                let _ = done.send(());
                match result {
                    Ok(bytes) => println!("saved screenshot {bytes} 0 {}", path.display()),
                    Err(e) => println!("failed screenshot {e:#}"),
                }
            }
        })?;
        Ok((
            Self {
                requests,
                pending: None,
                jobs,
                finished,
                held: None,
            },
            tx,
            writer,
        ))
    }

    pub fn poll(&mut self) {
        if self.held.is_some() && self.finished.try_recv().is_ok() {
            self.held = None;
        }
        if let Ok(path) = self.requests.try_recv() {
            if self.pending.is_some() || self.held.is_some() {
                println!("failed screenshot Already saving a screenshot");
            } else {
                self.pending = Some((path, Instant::now()));
            }
        }
        if self.pending.as_ref().is_some_and(|(_, at)| at.elapsed() >= TIMEOUT) {
            self.pending = None;
            println!("failed screenshot No picture from the headset");
        }
    }

    pub fn pending(&self) -> bool {
        self.pending.is_some()
    }

    pub fn held_slot(&self) -> Option<usize> {
        self.held
    }

    pub fn capture(&mut self, fd: &OwnedFd, slot: usize) {
        let Some((path, _)) = self.pending.take() else { return };
        match fd.try_clone() {
            Ok(fd) => {
                if self.jobs.try_send((path, fd)).is_ok() {
                    self.held = Some(slot);
                } else {
                    println!("failed screenshot Screenshot writer unavailable");
                }
            }
            Err(e) => println!("failed screenshot {e}"),
        }
    }
}

fn sync(fd: &OwnedFd, flags: u64) -> io::Result<()> {
    const DMA_BUF_IOCTL_SYNC: libc::c_ulong = libc::_IOW::<u64>(b'b' as u32, 0);
    loop {
        if unsafe { libc::ioctl(fd.as_raw_fd(), DMA_BUF_IOCTL_SYNC, &flags) } == 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        if !matches!(e.kind(), io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock) {
            return Err(e);
        }
    }
}

pub fn save(path: &Path, fd: OwnedFd, layout: Nv12Layout) -> Result<u64> {
    let len = layout.size as usize;
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ,
            libc::MAP_SHARED,
            fd.as_raw_fd(),
            0,
        )
    };
    if ptr == libc::MAP_FAILED {
        return Err(io::Error::last_os_error()).context("mapping the screenshot");
    }
    const READ: u64 = 1;
    const END: u64 = 4;
    let result = sync(&fd, READ).context("reading the screenshot").and_then(|_| {
        let pixels = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) };
        let result = write_png(path, pixels, layout);
        sync(&fd, READ | END)?;
        result
    });
    unsafe { libc::munmap(ptr, len) };
    result
}

fn write_png(path: &Path, pixels: &[u8], layout: Nv12Layout) -> Result<u64> {
    crate::create_parent(path)?;
    let mut part = path.as_os_str().to_owned();
    part.push(".part");
    let file = File::create_new(&part).context("creating the screenshot")?;
    let result = (|| {
        file.try_lock()?;
        anyhow::ensure!(!path.try_exists()?, "{} already exists", path.display());
        let mut output = BufWriter::new(&file);
        let mut png = png::Encoder::new(&mut output, layout.width, layout.height);
        png.set_color(png::ColorType::Rgb);
        png.set_compression(png::Compression::Fast);
        let mut writer = png.write_header()?;
        let mut stream = writer.stream_writer()?;
        let mut row = vec![0u8; layout.width as usize * 3];
        let stride = layout.y_stride as usize;
        for y in 0..layout.height as usize {
            let luma = &pixels[y * stride..];
            let uv = &pixels[layout.uv_offset as usize + (y / 2) * stride..];
            for (x, rgb) in row.chunks_exact_mut(3).enumerate() {
                let l = 298 * (i32::from(luma[x]) - 16) + 128;
                let u = i32::from(uv[x & !1]) - 128;
                let v = i32::from(uv[x | 1]) - 128;
                let channel = |c: i32| ((l + c) >> 8).clamp(0, 255) as u8;
                rgb.copy_from_slice(&[channel(459 * v), channel(-55 * u - 136 * v), channel(541 * u)]);
            }
            stream.write_all(&row)?;
        }
        stream.finish()?;
        writer.finish()?;
        output.flush()?;
        let bytes = file.metadata()?.len();
        fs::rename(&part, path).context("finishing the screenshot")?;
        Ok(bytes)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&part);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn png_uses_visible_rows_and_limited_range_bt709() {
        let path = std::env::temp_dir().join(format!("framecorder-{}.png", std::process::id()));
        let layout = Nv12Layout {
            width: 4,
            height: 2,
            y_stride: 8,
            uv_offset: 32,
            size: 40,
        };
        let mut nv12 = [0; 40];
        nv12[..4].copy_from_slice(&[16, 235, 63, 63]);
        nv12[8..12].copy_from_slice(&[235, 16, 63, 63]);
        nv12[32..36].copy_from_slice(&[128, 128, 102, 240]);
        write_png(&path, &nv12, layout).unwrap();
        assert!(write_png(&path, &[0; 40], layout).is_err());
        assert!(!path.with_extension("png.part").exists());
        let bytes = fs::read(&path).unwrap();
        fs::remove_file(path).unwrap();
        let mut png = png::Decoder::new(io::Cursor::new(bytes)).read_info().unwrap();
        let mut pixels = [0; 24];
        let info = png.next_frame(&mut pixels).unwrap();
        assert_eq!((info.width, info.height), (4, 2));
        assert_eq!(
            pixels,
            [0, 0, 0, 255, 255, 255, 255, 1, 0, 255, 1, 0, 255, 255, 255, 0, 0, 0, 255, 1, 0, 255, 1, 0]
        );
    }
}
