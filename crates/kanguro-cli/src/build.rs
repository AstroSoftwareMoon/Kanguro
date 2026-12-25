//! `kanguro build`.

use crate::{open, term};
use kanguro_build::{Log, Options, Silent};
use kanguro_image::registry::Platform;
use kanguro_image::{Progress, Reference};
use kanguro_runtime::{Error, Result};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(clap::Args)]
pub struct BuildArgs {
    /// Name and optional tag
    #[arg(short, long)]
    pub tag: Vec<String>,
    /// Path of the Dockerfile, or - to read it from standard input
    #[arg(short, long)]
    pub file: Option<String>,
    /// Build-time variable
    #[arg(long)]
    pub build_arg: Vec<String>,
    /// Extra named context (name=folder)
    #[arg(long)]
    pub build_context: Vec<String>,
    /// Metadata
    #[arg(long)]
    pub label: Vec<String>,
    /// Stop at this stage
    #[arg(long)]
    pub target: Option<String>,
    /// Do not use the cache
    #[arg(long)]
    pub no_cache: bool,
    /// Always check for newer base images
    #[arg(long)]
    pub pull: bool,
    /// Secret for RUN --mount=type=secret (id=x,src=file or id=x,env=VAR)
    #[arg(long)]
    pub secret: Vec<String>,
    /// Network of the RUN steps (default, none, host)
    #[arg(long)]
    pub network: Option<String>,
    /// Add a host to /etc/hosts (name:ip)
    #[arg(long)]
    pub add_host: Vec<String>,
    /// Platform (linux/arm64)
    #[arg(long)]
    pub platform: Option<String>,
    /// Only print the image ID
    #[arg(short, long)]
    pub quiet: bool,
    /// Write the image ID to a file
    #[arg(long)]
    pub iidfile: Option<PathBuf>,
    /// auto, plain or tty (accepted for compatibility)
    #[arg(long, hide = true)]
    pub progress: Option<String>,
    /// Accepted for compatibility: the image is always stored locally
    #[arg(long, hide = true)]
    pub load: bool,
    /// Folder with the files to build
    pub path: String,
}

pub struct TermLog(Arc<term::TermProgress>);
impl TermLog {
    pub fn new() -> Self {
        Self(Arc::new(term::TermProgress::new()))
    }
}
impl Log for TermLog {
    fn line(&self, t: &str) {
        let mut e = std::io::stderr().lock();
        let _ = match t.strip_prefix("Step ") {
            Some(r) => match r.split_once(" : ") {
                Some((n, x)) => write!(e, "{} {}", term::brand(&format!("[{n}]")), term::bold(x)),
                None => write!(e, "{t}"),
            },
            None if t.starts_with(" ---> ") => write!(e, "{}", term::dim(t)),
            None => write!(e, "{t}"),
        };
    }
    fn progress(&self) -> Arc<dyn Progress> {
        self.0.clone()
    }
}

pub fn kv(l: &[String]) -> BTreeMap<String, String> {
    l.iter()
        .filter_map(|s| {
            s.split_once('=').map(|(a, b)| (a.to_string(), b.to_string())).or_else(|| std::env::var(s).ok().map(|v| (s.clone(), v)))
        })
        .collect()
}

/// Ctrl-C stops the step in progress and leaves nothing behind.
pub fn cancel_on_signal() -> Arc<AtomicBool> {
    let c = Arc::new(AtomicBool::new(false));
    let c2 = c.clone();
    let mut set = nix::sys::signal::SigSet::empty();
    set.add(nix::sys::signal::SIGINT);
    set.add(nix::sys::signal::SIGTERM);
    if set.thread_block().is_ok() {
        std::thread::spawn(move || {
            while set.wait().is_ok() {
                if c2.swap(true, Ordering::AcqRel) {
                    std::process::exit(130);
                }
            }
        });
    }
    c
}

pub fn run(a: BuildArgs) -> Result<i32> {
    let mut secrets = BTreeMap::new();
    for s in &a.secret {
        let kv: BTreeMap<&str, &str> = s.split(',').filter_map(|p| p.split_once('=')).collect();
        let id = kv.get("id").ok_or_else(|| Error::Invalid(format!("--secret {s:?} needs an id")))?;
        let v = match (kv.get("src").or(kv.get("source")), kv.get("env")) {
            (Some(f), _) => std::fs::read(f).map_err(|e| Error::NotFound(format!("secret {id}: {f}: {e}")))?,
            (_, Some(e)) => std::env::var(e).map_err(|_| Error::NotFound(format!("secret {id}: variable {e} is not set")))?.into_bytes(),
            _ => std::env::var(id)
                .map(String::into_bytes)
                .or_else(|_| std::fs::read(id))
                .map_err(|_| Error::NotFound(format!("secret {id}: give src=<file> or env=<variable>")))?,
        };
        secrets.insert(id.to_string(), v);
    }
    let stdin = |what: &str| -> Result<String> {
        let mut s = String::new();
        std::io::stdin().read_to_string(&mut s).map_err(|e| Error::Invalid(format!("reading {what} from standard input: {e}")))?;
        Ok(s)
    };
    let e = open()?;
    // `build -` takes a Dockerfile without any context.
    let empty = e.store.tmp("empty");
    let (context, inline) = if a.path == "-" {
        std::fs::create_dir_all(&empty)?;
        (empty.clone(), Some(stdin("the Dockerfile")?))
    } else if a.path.contains("://") || a.path.starts_with("git@") {
        return Err(Error::Unsupported("remote contexts are not supported: download the project and pass its folder".into()));
    } else {
        (PathBuf::from(&a.path), if a.file.as_deref() == Some("-") { Some(stdin("the Dockerfile")?) } else { None })
    };
    let o = Options {
        // As in Docker, --file is relative to the current folder.
        dockerfile: a.file.as_deref().filter(|f| *f != "-").map(std::path::absolute).transpose()?.unwrap_or_default(),
        context,
        inline,
        tags: a.tag.iter().map(|t| Reference::parse(t)).collect::<Result<_>>()?,
        args: kv(&a.build_arg),
        labels: a
            .label
            .iter()
            .map(|s| s.split_once('=').map(|(x, y)| (x.to_string(), y.to_string())).unwrap_or((s.clone(), String::new())))
            .collect(),
        target: a.target,
        no_cache: a.no_cache,
        pull: a.pull,
        network: a.network,
        extra_hosts: a.add_host,
        platform: a.platform.as_deref().map(Platform::parse).transpose()?,
        secrets,
        contexts: a.build_context.iter().filter_map(|c| c.split_once('=')).map(|(n, d)| (n.to_string(), d.into())).collect(),
        cancel: cancel_on_signal(),
    };
    let t0 = std::time::Instant::now();
    let r = kanguro_build::build(&e, o, if a.quiet { Arc::new(Silent) } else { Arc::new(TermLog::new()) });
    let _ = std::fs::remove_dir_all(&empty);
    let i = r?;
    if let Some(f) = a.iidfile {
        std::fs::write(f, i.id.to_string())?;
    }
    if a.quiet {
        println!("{}", i.id);
    } else {
        let tags = e.store.tags_of(&i.id);
        term::ok(tr!(
            "Built {} in {} s ({})",
            if tags.is_empty() { i.id.short().to_string() } else { tags.join(", ") },
            format!("{:.1}", t0.elapsed().as_secs_f32()),
            term::size(i.size)
        ));
    }
    Ok(0)
}

#[derive(clap::Subcommand)]
pub enum BuilderCmd {
    /// Remove the build cache, including cache mounts
    Prune {
        /// Accepted for compatibility: the whole cache is always removed
        #[arg(short, long)]
        all: bool,
        #[arg(short, long)]
        force: bool,
    },
}

pub fn builder(c: BuilderCmd) -> Result<i32> {
    let BuilderCmd::Prune { force, .. } = c;
    if !force && !term::confirm(&tr!("Remove the whole build cache?")) {
        return Ok(1);
    }
    println!("Total reclaimed space: {}", term::size(kanguro_build::prune_cache(&crate::open()?)?));
    Ok(0)
}
