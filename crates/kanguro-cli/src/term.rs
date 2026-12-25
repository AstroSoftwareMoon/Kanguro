//! Terminal output: colours, tables, sizes and layered progress.

use kanguro_image::Progress;
use std::collections::HashMap;
use std::io::{IsTerminal, Write};
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

pub static QUIET: AtomicBool = AtomicBool::new(false);
pub static JSON: AtomicBool = AtomicBool::new(false);
pub fn quiet() -> bool {
    QUIET.load(Ordering::Relaxed)
}
pub fn json() -> bool {
    JSON.load(Ordering::Relaxed)
}

pub fn colored() -> bool {
    static C: OnceLock<bool> = OnceLock::new();
    *C.get_or_init(|| {
        if std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty()) || std::env::var("TERM").is_ok_and(|t| t == "dumb") {
            return false;
        }
        std::env::var_os("CLICOLOR_FORCE").is_some() || std::io::stdout().is_terminal()
    })
}
fn paint(code: &str, s: &str) -> String {
    if colored() { format!("\x1b[{code}m{s}\x1b[0m") } else { s.to_string() }
}
/// Kanguro's terracotta.
pub fn brand(s: &str) -> String {
    paint("38;5;173;1", s)
}
pub fn green(s: &str) -> String {
    paint("32", s)
}
pub fn red(s: &str) -> String {
    paint("31", s)
}
pub fn yellow(s: &str) -> String {
    paint("33", s)
}
pub fn dim(s: &str) -> String {
    paint("2", s)
}
pub fn bold(s: &str) -> String {
    paint("1", s)
}
pub fn ok(s: impl std::fmt::Display) {
    if !quiet() {
        println!("{} {s}", green("✔"));
    }
}
pub fn warn(s: impl std::fmt::Display) {
    eprintln!("{} {s}", yellow("!"));
}
pub fn note(s: impl std::fmt::Display) {
    if !quiet() {
        eprintln!("{}", dim(&s.to_string()));
    }
}

pub fn size(n: u64) -> String {
    let u = ["B", "kB", "MB", "GB", "TB"];
    let (mut v, mut i) = (n as f64, 0);
    while v >= 1000.0 && i < 4 {
        v /= 1000.0;
        i += 1;
    }
    if i == 0 { format!("{n}B") } else { format!("{}{}", trim3(v), u[i]) }
}
pub fn size_bin(n: u64) -> String {
    let u = ["B", "KiB", "MiB", "GiB", "TiB"];
    let (mut v, mut i) = (n as f64, 0);
    while v >= 1024.0 && i < 4 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{n}B") } else { format!("{}{}", trim3(v), u[i]) }
}
/// Up to four significant digits, no trailing zeros.
fn trim3(v: f64) -> String {
    let s = if v >= 100.0 { format!("{v:.1}") } else { format!("{v:.2}") };
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

pub fn width(s: &str) -> usize {
    // Skip ANSI sequences when aligning.
    let mut n = 0;
    let mut esc = false;
    for c in s.chars() {
        match c {
            '\x1b' => esc = true,
            'm' if esc => esc = false,
            _ if esc => {}
            _ => n += 1,
        }
    }
    n
}
pub fn table(head: &[&str], rows: &[Vec<String>]) {
    let mut w: Vec<usize> = head.iter().map(|h| h.chars().count()).collect();
    for r in rows {
        for (i, c) in r.iter().enumerate() {
            w[i] = w[i].max(width(c));
        }
    }
    let line = |cells: Vec<String>| {
        let mut s = String::new();
        for (i, c) in cells.iter().enumerate() {
            s.push_str(c);
            if i + 1 < cells.len() {
                s.push_str(&" ".repeat(w[i] - width(c) + 3));
            }
        }
        println!("{}", s.trim_end());
    };
    line(head.iter().map(|h| bold(h)).collect());
    for r in rows {
        line(r.clone());
    }
}

/// Ask a yes/no question. No terminal means no.
pub fn confirm(q: &str) -> bool {
    if !std::io::stdin().is_terminal() {
        return false;
    }
    print!("{} {q} [y/N] ", brand("?"));
    let _ = std::io::stdout().flush();
    let mut l = String::new();
    let _ = std::io::stdin().read_line(&mut l);
    matches!(l.trim().to_lowercase().as_str(), "y" | "yes" | "s" | "si" | "sí")
}

#[derive(Default)]
struct Lines {
    order: Vec<String>,
    text: HashMap<String, (String, u64, u64)>,
    drawn: usize,
    last: Option<Instant>,
}
/// Live per-layer progress on a terminal, plain status lines elsewhere.
pub struct TermProgress {
    tty: bool,
    st: Mutex<Lines>,
}
impl TermProgress {
    pub fn new() -> Self {
        Self { tty: std::io::stderr().is_terminal() && !quiet(), st: Default::default() }
    }
    fn draw(&self, s: &mut Lines, force: bool) {
        if !force && s.last.is_some_and(|t| t.elapsed().as_millis() < 70) {
            return;
        }
        s.last = Some(Instant::now());
        let mut o = String::new();
        if s.drawn > 0 {
            o.push_str(&format!("\x1b[{}A", s.drawn));
        }
        for id in &s.order {
            let (st, cur, tot) = &s.text[id];
            let bar = if *tot > 0 && *cur > 0 {
                let f = (*cur as f64 / *tot as f64).min(1.0);
                let n = (f * 24.0) as usize;
                format!(" {}{} {:>3}% {}/{}", brand(&"━".repeat(n)), dim(&"━".repeat(24 - n)), (f * 100.0) as u32, size(*cur), size(*tot))
            } else {
                String::new()
            };
            let mark = if st.contains("complete") || st.contains("exists") || st.contains("Pushed") || st == "Loaded" {
                green("✔")
            } else {
                brand("•")
            };
            o.push_str(&format!("\x1b[2K{mark} {} {st}{bar}\n", dim(id)));
        }
        s.drawn = s.order.len();
        let _ = std::io::stderr().write_all(o.as_bytes());
    }
}
impl Progress for TermProgress {
    fn update(&self, id: &str, status: &str, current: u64, total: u64) {
        if quiet() {
            return;
        }
        let mut s = self.st.lock().unwrap_or_else(|e| e.into_inner());
        if id.is_empty() || status.starts_with("Pulling from") {
            if self.tty && !s.order.is_empty() {
                self.draw(&mut s, true);
                *s = Lines::default();
            }
            eprintln!("{}", if id.is_empty() { status.to_string() } else { format!("{id}: {status}") });
            return;
        }
        let changed = s.text.get(id).is_none_or(|t| t.0 != status);
        if !s.text.contains_key(id) {
            s.order.push(id.to_string());
        }
        s.text.insert(id.to_string(), (status.to_string(), current, total));
        if self.tty {
            self.draw(&mut s, changed);
        } else if changed && !matches!(status, "Downloading" | "Extracting" | "Verifying Checksum" | "Pulling fs layer") {
            eprintln!("{id}: {status}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sizes_and_width() {
        assert_eq!(size(0), "0B");
        assert_eq!(size(8_310_000), "8.31MB");
        assert_eq!(size_bin(512 << 20), "512MiB");
        assert_eq!(width("\x1b[32mok\x1b[0m"), 2);
    }
}
