//! Service logs that rotate at a size cap (1.27), and `pumasi service
//! logs`.
//!
//! systemd services log to the journal, which caps itself. The others
//! write a file in the home's `logs/`: launchd points the service's output
//! at it, and the Windows service and the Windows user agent write it
//! themselves. Left alone those grow for as long as the machine runs (months
//! on an old iMac's small disk), so the service rotates its own file:
//! once it passes [`max_bytes`] it becomes `NAME.log.1` (the older ones
//! move up, to `NAME.log.KEEP`, and the oldest goes), and a new file
//! starts.
//!
//! On macOS launchd opened the file for the service before it ran, so the
//! service moves its standard output and error onto a file of its own
//! ([`redirect_stdio`]) and swaps that file at each rotation.

// Most of this is for the Windows and macOS services.
#![cfg_attr(not(windows), allow(dead_code))]

use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufRead, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::Duration,
};

/// The default size cap of a log file.
pub const DEFAULT_MAX_BYTES: u64 = 10 << 20;
/// Rotated files kept besides the current one.
pub const KEEP: usize = 3;
/// Sets the cap in MiB (`PUMASI_LOG_MAX_MB=50`).
pub const MAX_ENV: &str = "PUMASI_LOG_MAX_MB";

/// The size cap: [`MAX_ENV`] or [`DEFAULT_MAX_BYTES`].
pub fn max_bytes() -> u64 {
    std::env::var(MAX_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|m| *m > 0)
        .map(|m| m << 20)
        .unwrap_or(DEFAULT_MAX_BYTES)
}

/// `path` with `.N` added: the Nth rotated file.
pub fn rotated(path: &Path, n: usize) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(format!(".{n}"));
    PathBuf::from(s)
}

/// Moves `path` to `path.1` (and each older file up one, dropping the one
/// past `keep`).
pub fn rotate(path: &Path, keep: usize) -> io::Result<()> {
    if keep == 0 {
        return fs::remove_file(path).or_else(not_found_ok);
    }
    fs::remove_file(rotated(path, keep)).or_else(not_found_ok)?;
    for n in (1..keep).rev() {
        fs::rename(rotated(path, n), rotated(path, n + 1)).or_else(not_found_ok)?;
    }
    fs::rename(path, rotated(path, 1)).or_else(not_found_ok)
}

fn not_found_ok(e: io::Error) -> io::Result<()> {
    if e.kind() == io::ErrorKind::NotFound {
        Ok(())
    } else {
        Err(e)
    }
}

fn open_append(path: &Path) -> io::Result<File> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    OpenOptions::new().create(true).append(true).open(path)
}

/// A log file that rotates itself when a write would take it past its
/// cap. For a logger's writer (behind a mutex).
pub struct RotatingFile {
    path: PathBuf,
    file: File,
    size: u64,
    max: u64,
    keep: usize,
    /// The last byte written ended a line: a rotation never splits one.
    line_start: bool,
}

impl RotatingFile {
    pub fn open(path: &Path) -> io::Result<Self> {
        Self::with_limits(path, max_bytes(), KEEP)
    }

    pub fn with_limits(path: &Path, max: u64, keep: usize) -> io::Result<Self> {
        let file = open_append(path)?;
        let size = file.metadata().map(|m| m.len()).unwrap_or(0);
        Ok(Self {
            path: path.to_path_buf(),
            file,
            size,
            max: max.max(4096),
            keep,
            line_start: true,
        })
    }

    fn roll(&mut self) -> io::Result<()> {
        // Windows cannot rename an open file: close it first.
        self.file = tempfile_placeholder()?;
        rotate(&self.path, self.keep)?;
        self.file = open_append(&self.path)?;
        self.size = 0;
        Ok(())
    }
}

/// A file to hold while the log is renamed (Windows cannot rename an open
/// file).
fn tempfile_placeholder() -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .open(if cfg!(windows) { "NUL" } else { "/dev/null" })
}

impl Write for RotatingFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.size > 0 && self.line_start && self.size + buf.len() as u64 > self.max {
            // A log that cannot rotate goes on growing rather than losing
            // lines.
            if let Err(e) = self.roll() {
                if let Ok(f) = open_append(&self.path) {
                    self.file = f;
                }
                let _ = writeln!(self.file, "could not rotate the log: {e}");
            }
        }
        let n = self.file.write(buf)?;
        self.size += n as u64;
        if n > 0 {
            self.line_start = buf[n - 1] == b'\n';
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

/// Sends this process's standard output and error to `path`, rotated at
/// [`max_bytes`]: a thread checks the size every few seconds and moves
/// both onto a new file when it is past the cap. For services whose
/// manager opened the log for them (launchd).
#[cfg(unix)]
pub fn redirect_stdio(path: &Path) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    fn point(file: &File) -> io::Result<()> {
        for fd in [1, 2] {
            // SAFETY: dup2 onto the standard descriptors, which stay open.
            if unsafe { libc::dup2(file.as_raw_fd(), fd) } < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }
    let file = open_append(path)?;
    point(&file)?;
    let path = path.to_path_buf();
    let max = max_bytes();
    std::thread::Builder::new()
        .name("log-rotation".into())
        .spawn(move || {
            let mut _current = file;
            loop {
                std::thread::sleep(Duration::from_secs(5));
                let size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                if size <= max {
                    continue;
                }
                if rotate(&path, KEEP).is_err() {
                    continue;
                }
                if let Ok(f) = open_append(&path)
                    && point(&f).is_ok()
                {
                    _current = f;
                }
            }
        })?;
    Ok(())
}

/// The last `lines` lines of the log at `path`, from its rotated files
/// too when it has fewer.
pub fn tail(path: &Path, lines: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut files = vec![path.to_path_buf()];
    files.extend((1..=KEEP).map(|n| rotated(path, n)));
    for f in files {
        if out.len() >= lines {
            break;
        }
        let Ok(text) = fs::read(&f) else { continue };
        let text = String::from_utf8_lossy(&text);
        let mut these: Vec<String> = text.lines().map(String::from).collect();
        let want = lines - out.len();
        if these.len() > want {
            these.drain(..these.len() - want);
        }
        these.append(&mut out);
        out = these;
    }
    out
}

/// Prints what is added to the log at `path` until interrupted, from its
/// end; a rotated log is followed into the new file.
pub fn follow(path: &Path, out: &mut impl Write) -> io::Result<()> {
    let mut pos = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let mut buf = Vec::new();
    loop {
        let len = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        if len < pos {
            // Rotated: what was written to the old file after our last
            // read went to `.1`; read the rest of it first.
            if let Ok(mut f) = File::open(rotated(path, 1)) {
                f.seek(SeekFrom::Start(pos))?;
                buf.clear();
                f.read_to_end(&mut buf)?;
                out.write_all(&buf)?;
            }
            pos = 0;
        }
        if len > pos
            && let Ok(mut f) = File::open(path)
        {
            f.seek(SeekFrom::Start(pos))?;
            let mut r = io::BufReader::new(f);
            loop {
                buf.clear();
                let n = r.read_until(b'\n', &mut buf)?;
                if n == 0 || !buf.ends_with(b"\n") {
                    break;
                }
                out.write_all(&buf)?;
                pos += n as u64;
            }
            out.flush()?;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logs_rotate_at_their_cap() {
        let dir = std::env::temp_dir().join(format!("pumasi-logs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("agent.log");
        let mut f = RotatingFile::with_limits(&path, 4096, 2).unwrap();
        let line = [b'x'; 99];
        for i in 0..200 {
            writeln!(f, "{i:03} {}", String::from_utf8_lossy(&line)).unwrap();
        }
        drop(f);
        let size = |p: &Path| fs::metadata(p).map(|m| m.len()).unwrap_or(0);
        // Past the cap by at most the line being written: lines are never
        // split between files.
        assert!(size(&path) <= 4096 + 104, "{}", size(&path));
        assert!(size(&rotated(&path, 1)) > 3000);
        assert!(size(&rotated(&path, 2)) > 3000);
        assert!(!rotated(&path, 3).exists(), "only two are kept");
        // The tail spans the current file and the rotated ones, in order.
        let t = tail(&path, 50);
        assert_eq!(t.len(), 50);
        assert!(t.last().unwrap().starts_with("199 "));
        assert!(t[0].starts_with("150 "));
        // An existing log keeps its size when opened again.
        let f = RotatingFile::with_limits(&path, 4096, 2).unwrap();
        assert_eq!(f.size, size(&path));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_cap_comes_from_the_environment() {
        assert_eq!(
            rotated(Path::new("/x/ui.log"), 2),
            PathBuf::from("/x/ui.log.2")
        );
        // Not set in tests.
        if std::env::var_os(MAX_ENV).is_none() {
            assert_eq!(max_bytes(), DEFAULT_MAX_BYTES);
        }
    }
}
