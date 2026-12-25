//! Build context: `.dockerignore`, wildcards, hashing and copying.

use kanguro_image::error::Ctx;
use kanguro_image::fsutil::{clean_abs, mkdir_all_in_root, resolve_in_root};
use kanguro_image::{Error, Result};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// Match a path against a pattern with `*`, `?`, `[a-z]` and `**`.
pub fn glob(p: &str, s: &str) -> bool {
    fn seg(p: &[char], s: &[char]) -> bool {
        match p.first() {
            None => s.is_empty(),
            Some('*') => (0..=s.len()).any(|i| seg(&p[1..], &s[i..])),
            Some('?') => !s.is_empty() && seg(&p[1..], &s[1..]),
            Some('[') => {
                let Some(end) = p.iter().position(|c| *c == ']').filter(|e| *e > 1) else {
                    return s.first() == Some(&'[') && seg(&p[1..], &s[1..]);
                };
                let Some(&c) = s.first() else { return false };
                let (neg, set) = if p[1] == '^' || p[1] == '!' { (true, &p[2..end]) } else { (false, &p[1..end]) };
                let mut hit = false;
                let mut i = 0;
                while i < set.len() {
                    if i + 2 < set.len() && set[i + 1] == '-' {
                        hit |= (set[i]..=set[i + 2]).contains(&c);
                        i += 3;
                    } else {
                        hit |= set[i] == c;
                        i += 1;
                    }
                }
                hit != neg && seg(&p[end + 1..], &s[1..])
            }
            Some('\\') if p.len() > 1 => s.first() == Some(&p[1]) && seg(&p[2..], &s[1..]),
            Some(c) => s.first() == Some(c) && seg(&p[1..], &s[1..]),
        }
    }
    fn path(p: &[&str], s: &[&str]) -> bool {
        match p.first() {
            None => s.is_empty(),
            Some(&"**") => (0..=s.len()).any(|i| path(&p[1..], &s[i..])),
            Some(x) => !s.is_empty() && seg(&x.chars().collect::<Vec<_>>(), &s[0].chars().collect::<Vec<_>>()) && path(&p[1..], &s[1..]),
        }
    }
    let f = |x: &str| x.split('/').filter(|c| !c.is_empty() && *c != ".").map(str::to_string).collect::<Vec<_>>();
    let (p, s) = (f(p), f(s));
    path(&p.iter().map(String::as_str).collect::<Vec<_>>(), &s.iter().map(String::as_str).collect::<Vec<_>>())
}

#[derive(Default, Clone)]
pub struct Ignore(Vec<(bool, String)>);
impl Ignore {
    pub fn load(ctx: &Path, dockerfile: &Path) -> Self {
        let own = PathBuf::from(format!("{}.dockerignore", dockerfile.display()));
        let t = fs::read_to_string(own)
            .or_else(|_| fs::read_to_string(ctx.join(".containerignore")))
            .or_else(|_| fs::read_to_string(ctx.join(".dockerignore")))
            .unwrap_or_default();
        Self::parse(&t)
    }
    pub fn parse(t: &str) -> Self {
        Self(
            t.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .map(|l| l.strip_prefix('!').map_or((false, l), |x| (true, x.trim())))
                .map(|(n, p)| (n, p.trim_matches('/').to_string()))
                .filter(|(_, p)| !p.is_empty())
                .collect(),
        )
    }
    /// The last matching rule wins; a rule for a folder covers what is inside.
    pub fn hides(&self, rel: &str) -> bool {
        let mut out = false;
        for (keep, p) in &self.0 {
            let mut x = rel;
            loop {
                if glob(p, x) {
                    out = !keep;
                    break;
                }
                match x.rsplit_once('/') {
                    Some((a, _)) => x = a,
                    None => break,
                }
            }
        }
        out
    }
    pub fn append(&mut self, o: Ignore) {
        self.0.extend(o.0);
    }
    fn has_exceptions(&self) -> bool {
        self.0.iter().any(|r| r.0)
    }
}

/// A source selected for a COPY: where it is and how it is called.
#[derive(Debug, Clone)]
pub struct Item {
    pub path: PathBuf,
    /// Path relative to the source root, for ignore rules.
    pub rel: String,
    pub is_dir: bool,
}

/// Resolve `COPY` sources inside `root`. Links cannot lead outside of it.
pub fn select(root: &Path, pattern: &str, ignore: &Ignore) -> Result<Vec<Item>> {
    let clean = clean_abs(pattern);
    let rel = clean.strip_prefix("/").unwrap_or(&clean).to_string_lossy().into_owned();
    let mk = |rel: String| -> Option<Item> {
        let path = resolve_in_root(root, Path::new(&rel)).ok()?;
        Some(Item { is_dir: path.is_dir(), path, rel })
    };
    if !rel.contains(['*', '?', '[']) {
        let i = mk(rel.clone()).filter(|_| rel.is_empty() || !ignore.hides(&rel) || ignore.has_exceptions());
        return i.map(|i| vec![i]).ok_or_else(|| {
            let why = if ignore.hides(&rel) { " (it is excluded by .dockerignore)" } else { "" };
            Error::NotFound(format!("\"/{rel}\": not found{why}"))
        });
    }
    // Expand component by component.
    let mut cur = vec![String::new()];
    for comp in rel.split('/') {
        let mut next = Vec::new();
        for base in &cur {
            if !comp.contains(['*', '?', '[']) {
                next.push(if base.is_empty() { comp.to_string() } else { format!("{base}/{comp}") });
                continue;
            }
            let Ok(d) = resolve_in_root(root, Path::new(base)) else { continue };
            let mut names: Vec<String> = fs::read_dir(d)
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| glob(comp, n))
                .collect();
            names.sort();
            next.extend(names.into_iter().map(|n| if base.is_empty() { n } else { format!("{base}/{n}") }));
        }
        cur = next;
    }
    let v: Vec<Item> = cur.into_iter().filter(|r| !ignore.hides(r)).filter_map(mk).collect();
    if v.is_empty() { Err(Error::NotFound(format!("no files match {pattern:?} in the build context"))) } else { Ok(v) }
}

/// Visit every file of an item in a stable order: `f(path, relative name)`.
fn walk(i: &Item, ignore: &Ignore, f: &mut dyn FnMut(&Path, &str, &fs::Metadata) -> Result<()>) -> Result<()> {
    fn go(p: &Path, inner: &str, rel: &str, ig: &Ignore, f: &mut dyn FnMut(&Path, &str, &fs::Metadata) -> Result<()>) -> Result<()> {
        let hidden = !rel.is_empty() && ig.hides(rel);
        let m = fs::symlink_metadata(p).ctx(p.display())?;
        if hidden && !(m.is_dir() && ig.has_exceptions()) {
            return Ok(());
        }
        if !hidden {
            f(p, inner, &m)?;
        }
        if m.is_dir() {
            let mut n: Vec<_> = fs::read_dir(p).ctx(p.display())?.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
            n.sort();
            for x in n {
                let j = |a: &str| if a.is_empty() { x.clone() } else { format!("{a}/{x}") };
                go(&p.join(&x), &j(inner), &j(rel), ig, f)?;
            }
        }
        Ok(())
    }
    go(&i.path, "", &i.rel, ignore, f)
}

/// Content hash for the cache: names, modes, links and data, not times.
pub fn hash(items: &[Item], ignore: &Ignore, h: &mut Sha256) -> Result<()> {
    let mut buf = vec![0u8; 256 << 10];
    for i in items {
        h.update(i.path.file_name().unwrap_or_default().as_encoded_bytes());
        walk(i, ignore, &mut |p, name, m| {
            h.update(name.as_bytes());
            h.update([0]);
            h.update((m.permissions().mode() & 0o177777).to_le_bytes());
            if m.file_type().is_symlink() {
                h.update(fs::read_link(p)?.as_os_str().as_encoded_bytes());
            } else if m.is_file() {
                h.update(m.len().to_le_bytes());
                let mut f = File::open(p).ctx(p.display())?;
                loop {
                    let n = f.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    h.update(&buf[..n]);
                }
            }
            Ok(())
        })?;
    }
    Ok(())
}

pub struct CopyOpts {
    pub owner: Option<(u32, u32)>,
    /// Keep the source's owner (copies between stages).
    pub keep_owner: bool,
    pub chmod: Option<u32>,
    /// Unpack local archives (ADD).
    pub unpack: bool,
}

/// Copy items into `root` at `dest` with COPY's rules. `rootfs` is a mounted
/// container filesystem: every path is resolved inside it.
pub fn copy(items: &[Item], ignore: &Ignore, rootfs: &Path, dest: &str, o: &CopyOpts) -> Result<()> {
    let into_dir = dest.ends_with('/')
        || dest.ends_with("/.")
        || items.len() > 1
        || resolve_in_root(rootfs, Path::new(dest)).is_ok_and(|p| p.is_dir());
    if items.len() > 1 && !dest.ends_with('/') && !resolve_in_root(rootfs, Path::new(dest)).is_ok_and(|p| p.is_dir()) {
        return Err(Error::Invalid(format!(
            "when using COPY with more than one source file, the destination must be a directory and end with a / ({dest:?})"
        )));
    }
    for i in items {
        if i.is_dir {
            let base = mkdir_owned(rootfs, Path::new(dest), o)?;
            walk(i, ignore, &mut |p, name, m| if name.is_empty() { Ok(()) } else { put(p, &base.join(name), m, o) })?;
            continue;
        }
        let archive = o.unpack && is_archive(&i.path);
        if archive {
            let d = mkdir_owned(rootfs, Path::new(dest), o)?;
            let x = kanguro_image::layer::ExtractOpts {
                whiteouts: kanguro_image::layer::Whiteouts::Keep,
                chown: true,
                allow_devices: false,
                owner: o.owner,
            };
            kanguro_image::layer::extract(File::open(&i.path)?, &d, &x)?;
            continue;
        }
        let target = if into_dir { clean_abs(dest).join(i.path.file_name().unwrap_or_default()) } else { clean_abs(dest) };
        let parent = mkdir_owned(rootfs, target.parent().unwrap_or(Path::new("/")), o)?;
        // Links chosen as a source are followed; links inside folders are kept.
        let m = fs::metadata(&i.path).ctx(i.path.display())?;
        put(&i.path, &parent.join(target.file_name().unwrap_or_default()), &m, o)?;
    }
    Ok(())
}
fn is_archive(p: &Path) -> bool {
    let mut h = [0u8; 512];
    let n = File::open(p).and_then(|mut f| f.read(&mut h)).unwrap_or(0);
    let tar = |b: &[u8]| b.len() >= 262 && &b[257..262] == b"ustar";
    if tar(&h[..n]) {
        return true;
    }
    if h.starts_with(&[0x1f, 0x8b]) || h.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        let mut x = Vec::new();
        return File::open(p)
            .ok()
            .and_then(|f| kanguro_image::layer::decompress(f).ok())
            .is_some_and(|r| r.take(512).read_to_end(&mut x).is_ok())
            && tar(&x);
    }
    false
}

/// Create missing folders with the requested owner. Existing ones keep theirs.
pub fn mkdir_owned(rootfs: &Path, p: &Path, o: &CopyOpts) -> Result<PathBuf> {
    let clean = clean_abs(p);
    let mut missing = Vec::new();
    let mut cur = clean.as_path();
    while resolve_in_root(rootfs, cur).is_err() {
        missing.push(cur.to_path_buf());
        match cur.parent() {
            Some(x) => cur = x,
            None => break,
        }
    }
    let out = mkdir_all_in_root(rootfs, &clean, 0o755)?;
    if let Some((u, g)) = o.owner {
        for m in missing {
            std::os::unix::fs::chown(resolve_in_root(rootfs, &m)?, Some(u), Some(g))?;
        }
    }
    Ok(out)
}

fn put(src: &Path, dst: &Path, m: &fs::Metadata, o: &CopyOpts) -> Result<()> {
    let (u, g) = o.owner.unwrap_or(if o.keep_owner { (m.uid(), m.gid()) } else { (0, 0) });
    let old = fs::symlink_metadata(dst).ok();
    if m.is_dir() {
        match &old {
            Some(x) if x.is_dir() => {}
            Some(_) => return Err(Error::Invalid(format!("cannot copy a folder over the file {}", dst.display()))),
            None => fs::create_dir(dst).ctx(dst.display())?,
        }
    } else {
        match &old {
            Some(x) if x.is_dir() => return Err(Error::Invalid(format!("cannot copy a file over the folder {}", dst.display()))),
            Some(_) => fs::remove_file(dst)?,
            None => {}
        }
        if m.file_type().is_symlink() {
            std::os::unix::fs::symlink(fs::read_link(src)?, dst).ctx(dst.display())?;
            std::os::unix::fs::lchown(dst, Some(u), Some(g))?;
            return Ok(());
        }
        if !m.is_file() {
            return Ok(()); // sockets, pipes and devices do not belong in an image
        }
        let d = File::create_new(dst).ctx(dst.display())?;
        kanguro_image::layer::clone_or_copy(&File::open(src).ctx(src.display())?, &d).ctx(dst.display())?;
    }
    std::os::unix::fs::lchown(dst, Some(u), Some(g))?;
    fs::set_permissions(dst, fs::Permissions::from_mode(o.chmod.unwrap_or(m.permissions().mode() & 0o7777)))?;
    if m.is_file() {
        let t = fs::FileTimes::new().set_modified(m.modified()?);
        File::options().write(true).open(dst).or_else(|_| File::open(dst))?.set_times(t)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn globs() {
        for (p, s, x) in [
            ("*.js", "a.js", true),
            ("*.js", "d/a.js", false),
            ("**/*.js", "d/e/a.js", true),
            ("**/*.js", "a.js", true),
            ("a/**", "a/b/c", true),
            ("h?me", "home", true),
            ("[a-c]x", "bx", true),
            ("[^a]x", "ax", false),
            ("a", "ab", false),
            ("a[", "a[", true),
        ] {
            assert_eq!(glob(p, s), x, "{p} {s}");
        }
    }
    #[test]
    fn dockerignore() {
        let i = Ignore::parse("# c\nnode_modules\n*.log\n!keep.log\n/dist/\n**/tmp\n");
        for (p, x) in [
            ("node_modules/a/b", true),
            ("src/node_modules", false),
            ("x.log", true),
            ("keep.log", false),
            ("dist/a", true),
            ("a/b/tmp/c", true),
            ("src/a", false),
        ] {
            assert_eq!(i.hides(p), x, "{p}");
        }
    }
    #[test]
    fn selection_cannot_leave_the_context() {
        let t = tempfile::tempdir().unwrap();
        let c = t.path().join("ctx");
        fs::create_dir(&c).unwrap();
        fs::write(t.path().join("secret"), "s").unwrap();
        fs::write(c.join("a.txt"), "a").unwrap();
        std::os::unix::fs::symlink("../secret", c.join("link")).unwrap();
        assert!(select(&c, "../secret", &Ignore::default()).is_err());
        assert!(select(&c, "link", &Ignore::default()).is_err());
        assert_eq!(select(&c, "*.txt", &Ignore::default()).unwrap().len(), 1);
        assert!(select(&c, "*.md", &Ignore::default()).is_err());
        assert!(select(&c, "a.txt", &Ignore::parse("a.txt")).unwrap_err().to_string().contains(".dockerignore"));
    }
}
