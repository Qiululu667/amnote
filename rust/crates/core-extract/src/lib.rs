pub mod html;
pub mod lark_img;
pub mod markdown;
pub mod pdf;
pub mod pmingliu;
pub mod sheet;

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

pub fn ready() -> bool {
    true
}

/// Truncates a string to at most `max_chars` Unicode scalar values.
pub(crate) fn take_chars(s: &str, max_chars: usize) -> String {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => s[..idx].to_string(),
        None => s.to_string(),
    }
}

/// Opens a regular file for reading without blocking on FIFOs or special devices.
pub(crate) fn open_regular_read(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        use std::thread;
        use std::time::Duration;

        #[cfg(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd"
        ))]
        const O_NONBLOCK: i32 = 0x0004;
        #[cfg(target_os = "linux")]
        const O_NONBLOCK: i32 = 0x0800;
        #[cfg(not(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd",
            target_os = "linux"
        )))]
        const O_NONBLOCK: i32 = 0;

        const LEASE_RETRY_MS: [u64; 5] = [20, 50, 100, 200, 400];

        let mut attempt = 0usize;
        let file = loop {
            match OpenOptions::new()
                .read(true)
                .custom_flags(O_NONBLOCK)
                .open(path)
            {
                Ok(f) => break f,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if attempt >= LEASE_RETRY_MS.len() {
                        return Err(e);
                    }
                    if let Ok(meta) = std::fs::metadata(path) {
                        if !meta.is_file() {
                            return Err(e);
                        }
                    }
                    thread::sleep(Duration::from_millis(LEASE_RETRY_MS[attempt]));
                    attempt += 1;
                }
                Err(e) => return Err(e),
            }
        };

        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a regular file",
            ));
        }
        Ok(file)
    }

    #[cfg(not(unix))]
    {
        let file = OpenOptions::new().read(true).open(path)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a regular file",
            ));
        }
        Ok(file)
    }
}
