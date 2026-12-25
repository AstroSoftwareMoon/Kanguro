//! Container logs: JSON lines with size-based rotation.
//!
//! Both `json-file` and `local` use this format. The writer opens the file in
//! append mode, so another program may truncate it at any time (Wings does it on
//! every server start) and the next line simply lands at the beginning.

use crate::types::LogConfig;
use kanguro_image::error::Ctx;
use kanguro_image::{Error, Result};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Longest line stored in one record, like Docker.
const MAX_LINE: usize = 16 << 10;

pub struct Writer {
    path: PathBuf,
    file: File,
    max_size: u64,
    max_file: u32,
    compress: bool,
    part: [Vec<u8>; 2],
    buf: Vec<u8>,
}

pub fn supported(l: &LogConfig) -> Result<()> {
    match l.typ.as_str() {
        "" | "json-file" | "local" | "none" => {}
        t => return Err(Error::Invalid(format!("logger: no log driver named '{t}' is registered (available: json-file, local, none)"))),
    }
    if let Some(s) = l.config.get("max-size").filter(|s| s.as_str() != "-1") {
        crate::spec::parse_size(s).ctx("max-size")?;
    }
    if let Some(n) = l.config.get("max-file") {
        n.parse::<u32>().ok().filter(|n| *n > 0).ok_or_else(|| Error::Invalid(format!("max-file must be a positive number, got {n:?}")))?;
    }
    Ok(())
}

impl Writer {
    pub fn open(path: &Path, cfg: &LogConfig) -> Result<Self> {
        let local = cfg.typ == "local";
        let get = |k: &str| cfg.config.get(k).map(String::as_str);
        let max_size = match get("max-size") {
            Some("-1") => 0,
            Some(s) => crate::spec::parse_size(s)?.max(0) as u64,
            // `local` has always been bounded. An unbounded json-file is the
            // classic way of filling a server's disk, so ours has a limit too.
            None => (if local { 20 } else { 50 }) << 20,
        };
        let max_file = get("max-file").and_then(|n| n.parse().ok()).unwrap_or(if local { 5 } else { 3 });
        let file = OpenOptions::new().create(true).append(true).open(path).ctx(path.display())?;
        Ok(Self {
            path: path.into(),
            file,
            max_size,
            max_file,
            compress: get("compress").map_or(local, |v| v == "true"),
            part: Default::default(),
            buf: Vec::with_capacity(4096),
        })
    }

    /// Add raw output. Complete lines are written, the rest waits.
    pub fn push(&mut self, stderr: bool, data: &[u8]) -> Result<()> {
        let i = stderr as usize;
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
        self.buf.clear();
        for piece in data.split_inclusive(|b| *b == b'\n') {
            self.part[i].extend_from_slice(piece);
            while self.part[i].len() > MAX_LINE {
                // Do not cut a UTF-8 character in half.
                let mut n = MAX_LINE;
                while n > MAX_LINE - 4 && self.part[i][n] & 0xc0 == 0x80 {
                    n -= 1;
                }
                let rest = self.part[i].split_off(n);
                let line = std::mem::replace(&mut self.part[i], rest);
                encode(&mut self.buf, stderr, &line, &now);
            }
            if self.part[i].ends_with(b"\n") {
                let line = std::mem::take(&mut self.part[i]);
                encode(&mut self.buf, stderr, &line, &now);
            }
        }
        self.write_out()
    }
    /// Write what is left without a final newline.
    pub fn flush(&mut self) -> Result<()> {
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
        self.buf.clear();
        for i in 0..2 {
            let line = std::mem::take(&mut self.part[i]);
            if !line.is_empty() {
                encode(&mut self.buf, i == 1, &line, &now);
            }
        }
        self.write_out()
    }
    fn write_out(&mut self) -> Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        if self.max_size > 0 && self.file.metadata().map(|m| m.len()).unwrap_or(0) + self.buf.len() as u64 > self.max_size {
            self.rotate()?;
        }
        self.file.write_all(&self.buf).ctx("writing container log")
    }
    fn rotate(&mut self) -> Result<()> {
        if self.file.metadata()?.len() == 0 {
            return Ok(());
        }
        if self.max_file <= 1 {
            return self.file.set_len(0).map_err(Into::into);
        }
        for n in (1..self.max_file).rev() {
            for ext in ["", ".gz"] {
                let from = suffix(&self.path, n, ext);
                if !from.exists() {
                    continue;
                }
                if n + 1 >= self.max_file { fs::remove_file(&from)? } else { fs::rename(&from, suffix(&self.path, n + 1, ext))? }
            }
        }
        let first = suffix(&self.path, 1, "");
        fs::rename(&self.path, &first)?;
        self.file = OpenOptions::new().create(true).append(true).open(&self.path)?;
        if self.compress {
            let gz = suffix(&self.path, 1, ".gz");
            let r = (|| -> Result<()> {
                let mut e = flate2::write::GzEncoder::new(File::create(&gz)?, flate2::Compression::fast());
                std::io::copy(&mut File::open(&first)?, &mut e)?;
                e.finish()?;
                Ok(())
            })();
            let _ = fs::remove_file(if r.is_ok() { &first } else { &gz });
        }
        Ok(())
    }
}
fn suffix(p: &Path, n: u32, ext: &str) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(format!(".{n}{ext}"));
    s.into()
}

fn encode(out: &mut Vec<u8>, stderr: bool, line: &[u8], now: &str) {
    out.extend_from_slice(b"{\"log\":");
    let _ = serde_json::to_writer(&mut *out, &String::from_utf8_lossy(line));
    out.extend_from_slice(if stderr { b",\"stream\":\"stderr\",\"time\":\"" } else { b",\"stream\":\"stdout\",\"time\":\"" });
    out.extend_from_slice(now.as_bytes());
    out.extend_from_slice(b"\"}\n");
}

#[derive(serde::Deserialize)]
pub struct Record<'a> {
    #[serde(borrow)]
    pub log: std::borrow::Cow<'a, str>,
    #[serde(borrow, default)]
    pub stream: std::borrow::Cow<'a, str>,
    #[serde(borrow, default)]
    pub time: std::borrow::Cow<'a, str>,
}

#[derive(Clone, Debug)]
pub struct ReadOpts {
    pub stdout: bool,
    pub stderr: bool,
    pub follow: bool,
    pub timestamps: bool,
    /// None: everything.
    pub tail: Option<usize>,
    pub since: Option<chrono::DateTime<chrono::Utc>>,
    pub until: Option<chrono::DateTime<chrono::Utc>>,
}
impl Default for ReadOpts {
    fn default() -> Self {
        Self { stdout: true, stderr: true, follow: false, timestamps: false, tail: None, since: None, until: None }
    }
}

/// Oldest first.
fn files(path: &Path) -> Vec<PathBuf> {
    let mut v = Vec::new();
    for n in 1..1000 {
        let (a, b) = (suffix(path, n, ""), suffix(path, n, ".gz"));
        if a.exists() {
            v.push(a);
        } else if b.exists() {
            v.push(b);
        } else {
            break;
        }
    }
    v.reverse();
    v.push(path.into());
    v
}
fn open_any(p: &Path) -> Result<Box<dyn Read>> {
    let f = File::open(p).ctx(p.display())?;
    Ok(if p.extension().is_some_and(|e| e == "gz") { Box::new(flate2::read::GzDecoder::new(f)) } else { Box::new(f) })
}

/// Offset where the last `n` lines begin and how many there are.
fn tail_offset(f: &mut File, n: usize) -> std::io::Result<(u64, usize)> {
    let len = f.metadata()?.len();
    let (mut pos, mut found) = (len, 0);
    let mut buf = vec![0u8; 64 << 10];
    while pos > 0 {
        let take = pos.min(buf.len() as u64);
        pos -= take;
        f.seek(SeekFrom::Start(pos))?;
        f.read_exact(&mut buf[..take as usize])?;
        for i in (0..take as usize).rev() {
            if buf[i] == b'\n' && pos + i as u64 + 1 != len {
                found += 1;
                if found == n {
                    return Ok((pos + i as u64 + 1, n));
                }
            }
        }
    }
    Ok((0, if len > 0 { found + 1 } else { 0 }))
}

/// Read logs, calling `emit(is_stderr, bytes)` for each line. With `follow`, keeps
/// going until `running` turns false. `emit` returning an error stops quietly
/// (the client went away).
pub fn read(path: &Path, o: &ReadOpts, running: impl Fn() -> bool, mut emit: impl FnMut(bool, &[u8]) -> std::io::Result<()>) -> Result<()> {
    let mut line_out = |raw: &[u8]| -> std::io::Result<bool> {
        let Ok(r) = serde_json::from_slice::<Record>(raw) else { return Ok(true) };
        let err = r.stream == "stderr";
        if (err && !o.stderr) || (!err && !o.stdout) {
            return Ok(true);
        }
        if (o.since.is_some() || o.until.is_some())
            && let Ok(t) = chrono::DateTime::parse_from_rfc3339(&r.time)
        {
            if o.since.is_some_and(|s| t < s) {
                return Ok(true);
            }
            if o.until.is_some_and(|u| t > u) {
                return Ok(false);
            }
        }
        if o.timestamps {
            emit(err, format!("{} {}", r.time, r.log).as_bytes())?;
        } else {
            emit(err, r.log.as_bytes())?;
        }
        Ok(true)
    };
    let list = files(path);
    let (current, old) = list.split_last().expect("always has the current file");
    let mut f = match File::open(current) {
        Ok(f) => f,
        Err(_) => return Ok(()),
    };
    let mut skip_old = 0usize;
    let mut old_lines: Option<Vec<usize>> = None;
    let start = match o.tail {
        None => 0,
        Some(0) => f.metadata()?.len(),
        Some(n) => {
            let (off, got) = tail_offset(&mut f, n)?;
            if got < n && !old.is_empty() {
                let mut counts = Vec::new();
                for p in old {
                    counts.push(BufReader::new(open_any(p)?).split(b'\n').count());
                }
                skip_old = counts.iter().sum::<usize>().saturating_sub(n - got);
                old_lines = Some(counts);
            }
            off
        }
    };
    if o.tail.is_none() || old_lines.is_some() {
        for p in old {
            for l in BufReader::new(open_any(p)?).split(b'\n') {
                if skip_old > 0 {
                    skip_old -= 1;
                    continue;
                }
                match line_out(&l?) {
                    Ok(true) => {}
                    Ok(false) | Err(_) => return Ok(()),
                }
            }
        }
    }
    f.seek(SeekFrom::Start(start))?;
    let mut ino = f.metadata()?.ino();
    let mut pos = start;
    let mut rd = BufReader::with_capacity(64 << 10, f);
    let mut line = Vec::new();
    loop {
        // Order matters: check liveness before reading, so the last lines written
        // before the exit are never missed.
        let alive = o.follow && running();
        loop {
            let n = rd.read_until(b'\n', &mut line)?;
            pos += n as u64;
            if n == 0 || !line.ends_with(b"\n") {
                break;
            }
            match line_out(&line) {
                Ok(true) => {}
                Ok(false) | Err(_) => return Ok(()),
            }
            line.clear();
        }
        if !o.follow {
            return Ok(());
        }
        match fs::metadata(path) {
            Ok(m) if m.ino() != ino => {
                // Rotated: the old file was read to its end above.
                let f = File::open(path)?;
                ino = f.metadata()?.ino();
                (rd, pos) = (BufReader::with_capacity(64 << 10, f), 0);
                line.clear();
                continue;
            }
            Ok(m) if m.len() < pos => {
                rd.seek(SeekFrom::Start(0))?;
                pos = 0;
                line.clear();
                continue;
            }
            Err(_) => return Ok(()),
            _ => {}
        }
        if !alive {
            return Ok(());
        }
        if o.until.is_some_and(|u| chrono::Utc::now() > u) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(60));
    }
}

pub fn remove(path: &Path) {
    for f in files(path) {
        let _ = fs::remove_file(f);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn cfg(v: &[(&str, &str)]) -> LogConfig {
        LogConfig { typ: "local".into(), config: v.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect() }
    }
    fn all(p: &Path, o: ReadOpts) -> String {
        let mut s = String::new();
        read(
            p,
            &o,
            || false,
            |_, b| {
                s.push_str(&String::from_utf8_lossy(b));
                Ok(())
            },
        )
        .unwrap();
        s
    }
    #[test]
    fn lines_partials_and_truncation() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("l");
        let mut w = Writer::open(&p, &cfg(&[])).unwrap();
        w.push(false, b"one\ntw").unwrap();
        w.push(true, b"err\n").unwrap();
        w.push(false, b"o\n> ").unwrap();
        assert_eq!(all(&p, Default::default()), "one\nerr\ntwo\n");
        assert_eq!(all(&p, ReadOpts { stderr: false, tail: Some(2), ..Default::default() }), "two\n");
        // Wings truncates LogPath behind our back.
        fs::OpenOptions::new().write(true).open(&p).unwrap().set_len(0).unwrap();
        w.push(false, b"after\n").unwrap();
        w.flush().unwrap();
        assert_eq!(all(&p, Default::default()), "> after\n");
        assert_eq!(fs::read(&p).unwrap()[0], b'{', "no hole of zeros");
    }
    #[test]
    fn rotation_keeps_the_newest_and_tail_crosses_files() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("l");
        let mut w = Writer::open(&p, &cfg(&[("max-size", "2k"), ("max-file", "3"), ("compress", "true")])).unwrap();
        for i in 0..100 {
            w.push(false, format!("line {i}\n").as_bytes()).unwrap();
        }
        assert!(suffix(&p, 1, ".gz").exists() && suffix(&p, 2, ".gz").exists() && !suffix(&p, 3, ".gz").exists());
        let s = all(&p, Default::default());
        assert!(s.ends_with("line 98\nline 99\n") && !s.contains("line 1\n"));
        let s = all(&p, ReadOpts { tail: Some(40), ..Default::default() });
        assert_eq!((s.lines().count(), s.lines().next().unwrap()), (40, "line 60"));
    }
    #[test]
    fn long_lines_are_split_and_binary_is_tolerated() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("l");
        let mut w = Writer::open(&p, &cfg(&[])).unwrap();
        let long = "ñ".repeat(20_000) + "\n";
        w.push(false, long.as_bytes()).unwrap();
        w.push(false, b"\xff\xfe\x00\n").unwrap();
        let s = all(&p, Default::default());
        assert!(s.starts_with(&long));
        assert!(fs::read_to_string(&p).unwrap().lines().count() >= 4);
    }
}
