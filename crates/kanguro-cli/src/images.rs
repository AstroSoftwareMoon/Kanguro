//! Image commands.

use crate::containers::{each, formatted, parse_filters};
use crate::{block_on, open, term};
use kanguro_image::creds::Credentials;
use kanguro_image::registry::Platform;
use kanguro_image::{Reference, creds};
use kanguro_runtime::inspect::{human_duration, parse_time};
use kanguro_runtime::{Engine, Error, Result};
use serde_json::{Value, json};
use std::io::{BufRead, IsTerminal, Read, Write};
use std::sync::Arc;

#[derive(clap::Subcommand)]
pub enum Cmd {
    /// Download an image
    Pull {
        /// Platform (linux/arm64)
        #[arg(long)]
        platform: Option<String>,
        /// Only print the reference
        #[arg(short, long)]
        quiet: bool,
        #[arg(required = true)]
        images: Vec<String>,
    },
    /// Upload an image to a registry
    Push {
        #[arg(short, long)]
        quiet: bool,
        image: String,
    },
    /// List images
    Images {
        /// Only IDs
        #[arg(short, long)]
        quiet: bool,
        /// Show digests
        #[arg(long)]
        digests: bool,
        /// Filter (reference=, dangling=, label=)
        #[arg(short, long)]
        filter: Vec<String>,
        #[arg(long)]
        format: Option<String>,
        #[arg(long)]
        no_trunc: bool,
        /// Show images without a name too
        #[arg(short, long)]
        all: bool,
        reference: Option<String>,
    },
    /// Remove images
    Rmi {
        #[arg(short, long)]
        force: bool,
        #[arg(required = true)]
        images: Vec<String>,
    },
    /// Give an image another name
    Tag { source: String, target: String },
    /// Save images to a tar archive
    Save {
        #[arg(short, long)]
        output: Option<String>,
        #[arg(required = true)]
        images: Vec<String>,
    },
    /// Load images from a tar archive
    Load {
        #[arg(short, long)]
        input: Option<String>,
        #[arg(short, long)]
        quiet: bool,
    },
    /// Create an image from a filesystem tar
    Import {
        #[arg(short, long)]
        message: Option<String>,
        /// File or - for standard input
        file: String,
        image: Option<String>,
    },
    /// Show how an image was built
    History {
        #[arg(long)]
        no_trunc: bool,
        #[arg(short, long)]
        quiet: bool,
        image: String,
    },
    /// Log in to a registry
    Login {
        #[arg(short, long)]
        username: Option<String>,
        /// Read the password from standard input
        #[arg(long)]
        password_stdin: bool,
        /// Registry host (Docker Hub by default)
        #[arg(default_value = "docker.io")]
        server: String,
    },
    /// Forget the login of a registry
    Logout {
        #[arg(default_value = "docker.io")]
        server: String,
    },
    /// Manage images
    Image {
        #[command(subcommand)]
        cmd: ImageCmd,
    },
}
#[derive(clap::Subcommand)]
pub enum ImageCmd {
    /// List images
    #[command(visible_alias = "list")]
    Ls {
        #[arg(short, long)]
        quiet: bool,
        #[arg(short, long)]
        filter: Vec<String>,
        #[arg(long)]
        format: Option<String>,
    },
    /// Show details
    Inspect {
        #[arg(short, long)]
        format: Option<String>,
        #[arg(required = true)]
        images: Vec<String>,
    },
    /// Remove images
    Rm {
        #[arg(short, long)]
        force: bool,
        #[arg(required = true)]
        images: Vec<String>,
    },
    /// Remove unused images
    Prune {
        /// Every image no container uses, not only unnamed ones
        #[arg(short, long)]
        all: bool,
        #[arg(short, long)]
        force: bool,
    },
}

/// Pull according to `--pull` policy.
pub fn ensure(e: &Engine, image: &str, policy: &str, platform: Option<&str>) -> Result<()> {
    let have = e.store.resolve(image).is_ok();
    match policy {
        "never" if !have => return Err(Error::NotFound(format!("No such image: {image} (and --pull=never was given)"))),
        "never" => return Ok(()),
        "always" => {}
        "missing" if have => return Ok(()),
        "missing" => {}
        p => return Err(Error::Invalid(format!("invalid pull option: {p:?}: must be one of \"always\", \"missing\" or \"never\""))),
    }
    if !have {
        term::note(tr!("Image {} not found locally, downloading it", image));
    }
    pull(e, image, platform).map(|_| ())
}
pub fn pull(e: &Engine, image: &str, platform: Option<&str>) -> Result<kanguro_image::pull::Pulled> {
    let r = Reference::parse(image)?;
    let p = platform.map(Platform::parse).transpose()?;
    let out = block_on(kanguro_image::pull::pull(&e.store, &r, p, None, Arc::new(term::TermProgress::new())))?;
    kanguro_runtime::events::emit(&e.paths, "image", "pull", &r.familiar(), [("name".to_string(), r.familiar_name())].into());
    Ok(out)
}

fn ago(t: Option<&String>) -> String {
    t.and_then(|t| parse_time(t))
        .filter(|t| t.timestamp() > 0)
        .map(|t| format!("{} ago", human_duration((chrono::Utc::now() - t).num_seconds())))
        .unwrap_or_else(|| "N/A".into())
}

pub fn run(c: Cmd) -> Result<i32> {
    use std::sync::atomic::Ordering::Relaxed;
    match c {
        Cmd::Pull { platform, quiet, images } => {
            term::QUIET.store(quiet, Relaxed);
            let e = open()?;
            each(&images, |i| {
                pull(&e, i, platform.as_deref())?;
                println!("{}", Reference::parse(i)?);
                Ok(())
            })
        }
        Cmd::Push { quiet, image } => {
            term::QUIET.store(quiet, Relaxed);
            let e = open()?;
            let r = Reference::parse(&image)?;
            block_on(kanguro_image::pull::push(&e.store, &r, None, Arc::new(term::TermProgress::new())))?;
            Ok(0)
        }
        Cmd::Images { quiet, digests, filter, format, no_trunc, all, reference } => {
            list(quiet, digests, &filter, format, no_trunc, all, reference)
        }
        Cmd::Rmi { force, images } | Cmd::Image { cmd: ImageCmd::Rm { force, images } } => {
            let e = open()?;
            each(&images, |i| {
                let (u, d) = e.store.remove(i, force, |id| e.image_user(id))?;
                u.iter().for_each(|x| println!("Untagged: {x}"));
                d.iter().for_each(|x| println!("Deleted: {x}"));
                Ok(())
            })
        }
        Cmd::Tag { source, target } => open()?.store.tag(&source, &Reference::parse(&target)?).map(|_| 0),
        Cmd::Save { output, images } => {
            let e = open()?;
            match output {
                Some(f) => {
                    let tmp = format!("{f}.part");
                    let r = kanguro_image::archive::save(&e.store, &images, std::io::BufWriter::new(std::fs::File::create(&tmp)?));
                    if r.is_err() {
                        let _ = std::fs::remove_file(&tmp);
                    }
                    r?;
                    std::fs::rename(tmp, f)?;
                }
                None if std::io::stdout().is_terminal() => {
                    return Err(Error::Invalid("cowardly refusing to save to a terminal. Use the -o flag or redirect".into()));
                }
                None => kanguro_image::archive::save(&e.store, &images, std::io::BufWriter::new(std::io::stdout().lock()))?,
            }
            Ok(0)
        }
        Cmd::Load { input, quiet } => {
            term::QUIET.store(quiet, Relaxed);
            let e = open()?;
            let p = term::TermProgress::new();
            let r: Box<dyn Read> = match input {
                Some(f) => Box::new(std::fs::File::open(&f).map_err(|x| Error::NotFound(format!("open {f}: {x}")))?),
                None if std::io::stdin().is_terminal() => {
                    return Err(Error::Invalid("requested load from stdin, but stdin is empty; use -i file.tar".into()));
                }
                None => Box::new(std::io::stdin().lock()),
            };
            for (i, names) in kanguro_image::archive::load(&e.store, r, &p)? {
                if names.is_empty() {
                    println!("Loaded image ID: {}", i.id);
                }
                names.iter().for_each(|n| println!("Loaded image: {n}"));
            }
            Ok(0)
        }
        Cmd::Import { message, file, image } => {
            let e = open()?;
            let r = image.as_deref().map(Reference::parse).transpose()?;
            let src: Box<dyn Read> = if file == "-" {
                Box::new(std::io::stdin().lock())
            } else {
                Box::new(std::fs::File::open(&file).map_err(|x| Error::NotFound(format!("open {file}: {x}")))?)
            };
            println!("{}", kanguro_image::archive::import(&e.store, src, r.as_ref(), message.as_deref(), None)?.id);
            Ok(0)
        }
        Cmd::History { no_trunc, quiet, image } => {
            let e = open()?;
            let i = e.store.resolve(&image)?;
            let cfg = e.store.config(&i.id)?;
            let mut layers = i.layers.iter();
            let mut rows = Vec::new();
            for h in &cfg.history {
                let size = if h.empty_layer {
                    0
                } else {
                    layers.next().and_then(|l| e.store.layer_meta(&l.diff_id).ok()).map(|m| m.size).unwrap_or(0)
                };
                let mut by = h.created_by.clone().unwrap_or_default().split_whitespace().collect::<Vec<_>>().join(" ");
                if !no_trunc && by.chars().count() > 60 {
                    by = by.chars().take(59).collect::<String>() + "…";
                }
                rows.push(vec![
                    "<missing>".to_string(),
                    ago(h.created.as_ref()),
                    by,
                    term::size(size),
                    h.comment.clone().unwrap_or_default(),
                ]);
            }
            rows.reverse();
            if let Some(f) = rows.first_mut() {
                f[0] = if no_trunc { i.id.to_string() } else { i.id.short().into() };
            }
            if quiet {
                rows.iter().for_each(|r| println!("{}", r[0]));
            } else {
                term::table(&["IMAGE", "CREATED", "CREATED BY", "SIZE", "COMMENT"], &rows);
            }
            Ok(0)
        }
        Cmd::Login { username, password_stdin, server } => {
            let server =
                server.trim_start_matches("https://").split('/').next().unwrap_or("docker.io").replace("index.docker.io", "docker.io");
            let ask = |q: &str| -> Result<String> {
                eprint!("{q}");
                std::io::stderr().flush()?;
                let mut l = String::new();
                std::io::stdin().lock().read_line(&mut l)?;
                Ok(l.trim_end_matches(['\n', '\r']).to_string())
            };
            let user = match username {
                Some(u) => u,
                None if password_stdin => return Err(Error::Invalid("--password-stdin needs --username".into())),
                None => ask("Username: ")?,
            };
            let pass = if password_stdin {
                let mut s = String::new();
                std::io::stdin().read_to_string(&mut s)?;
                s.trim_end_matches(['\n', '\r']).to_string()
            } else {
                read_password()?
            };
            let c = Credentials { username: user.clone(), password: pass.clone(), ..Default::default() };
            block_on(async { kanguro_image::registry::Client::new(Some(c))?.check_login(&server).await })?;
            let place = creds::save(&server, &user, &pass)?;
            term::ok(tr!("Login succeeded. Credentials stored in {}", place));
            Ok(0)
        }
        Cmd::Logout { server } => {
            if creds::erase(&server)? {
                term::ok(tr!("Removed the login for {}", server))
            } else {
                term::note(tr!("Not logged in to {}", server))
            }
            Ok(0)
        }
        Cmd::Image { cmd: ImageCmd::Ls { quiet, filter, format } } => list(quiet, false, &filter, format, false, false, None),
        Cmd::Image { cmd: ImageCmd::Inspect { format, images } } => {
            let e = open()?;
            let v = images.iter().map(|i| kanguro_runtime::inspect::image(&e, i)).collect::<Result<Vec<_>>>()?;
            match format {
                Some(f) if f != "json" => formatted(&f, v.into_iter()),
                _ => {
                    println!("{}", serde_json::to_string_pretty(&v)?);
                    Ok(0)
                }
            }
        }
        Cmd::Image { cmd: ImageCmd::Prune { all, force } } => {
            if !force
                && !term::confirm(&if all {
                    tr!("Remove every image that no container uses?")
                } else {
                    tr!("Remove images without a name that no container uses?")
                })
            {
                return Ok(1);
            }
            let (d, n) = prune(&open()?, all)?;
            d.iter().for_each(|x| println!("deleted: {x}"));
            println!("Total reclaimed space: {}", term::size(n));
            Ok(0)
        }
    }
}

/// Remove unused images. Returns what was deleted and the bytes freed.
pub fn prune(e: &Engine, all: bool) -> Result<(Vec<String>, u64)> {
    let mut out = Vec::new();
    let mut n = 0;
    for i in e.store.images()? {
        let tags = e.store.tags_of(&i.id);
        if (tags.is_empty() || all) && e.image_user(&i.id).is_none() {
            let before = kanguro_image::fsutil::free_space(&e.store.root);
            let (u, d) = e.store.remove(i.id.hex(), true, |id| e.image_user(id))?;
            n += kanguro_image::fsutil::free_space(&e.store.root).saturating_sub(before);
            out.extend(u.into_iter().chain(d));
        }
    }
    let g = e.store.gc()?;
    n += g.bytes;
    Ok((out, n))
}

fn read_password() -> Result<String> {
    use nix::sys::termios::{LocalFlags, SetArg, tcgetattr, tcsetattr};
    if !std::io::stdin().is_terminal() {
        return Err(Error::Invalid("cannot ask for a password without a terminal; use --password-stdin".into()));
    }
    eprint!("Password: ");
    std::io::stderr().flush()?;
    let old = tcgetattr(std::io::stdin())?;
    let mut t = old.clone();
    t.local_flags.remove(LocalFlags::ECHO);
    tcsetattr(std::io::stdin(), SetArg::TCSANOW, &t)?;
    let mut l = String::new();
    let r = std::io::stdin().lock().read_line(&mut l);
    tcsetattr(std::io::stdin(), SetArg::TCSANOW, &old)?;
    eprintln!();
    r?;
    Ok(l.trim_end_matches(['\n', '\r']).to_string())
}

fn list(
    quiet: bool,
    digests: bool,
    filter: &[String],
    format: Option<String>,
    no_trunc: bool,
    all: bool,
    reference: Option<String>,
) -> Result<i32> {
    let e = open()?;
    let mut f = parse_filters(filter)?;
    f.extend(reference.map(|r| ("reference".to_string(), r)));
    let mut rows: Vec<(String, Value)> = Vec::new();
    for i in e.store.images()? {
        let cfg = e.store.config(&i.id).unwrap_or_default();
        let tags = e.store.tags_of(&i.id);
        let used = e.image_user(&i.id).is_some();
        let dangling = tags.is_empty();
        let ok = f.iter().all(|(k, v)| match k.as_str() {
            "dangling" => dangling == (v == "true"),
            "label" => {
                v.split_once('=').map_or(cfg.config.labels.contains_key(v), |(a, b)| cfg.config.labels.get(a).is_some_and(|x| x == b))
            }
            "reference" => tags.iter().any(|t| glob(v, t) || glob(v, t.rsplit_once(':').map_or(t, |x| x.0))),
            _ => true,
        });
        let hide = dangling && !all && i.parent.is_some() && !used && f.is_empty() && !i.repo_digests.is_empty();
        if !ok || hide {
            continue;
        }
        let names: Vec<(String, String)> = if dangling {
            vec![(
                i.repo_digests
                    .iter()
                    .next()
                    .and_then(|d| Reference::parse(d).ok())
                    .map(|r| r.familiar_name())
                    .unwrap_or_else(|| "<none>".into()),
                "<none>".into(),
            )]
        } else {
            tags.iter()
                .map(|t| t.rsplit_once(':').map(|(a, b)| (a.to_string(), b.to_string())).unwrap_or((t.clone(), "<none>".into())))
                .collect()
        };
        for (repo, tag) in names {
            let dg = i
                .repo_digests
                .iter()
                .find(|d| Reference::parse(d).is_ok_and(|r| r.familiar_name() == repo))
                .and_then(|d| d.split_once('@'))
                .map(|x| x.1.to_string())
                .unwrap_or_else(|| "<none>".into());
            rows.push((
                cfg.created.clone().unwrap_or_default(),
                json!({"Repository": repo, "Tag": tag, "ID": if no_trunc { i.id.to_string() } else { i.id.short().to_string() }, "Digest": dg, "CreatedSince": ago(cfg.created.as_ref()), "CreatedAt": cfg.created, "Size": term::size(i.size), "Containers": if used { "1" } else { "0" }}),
            ));
        }
    }
    rows.sort_by(|a, b| b.0.cmp(&a.0));
    if quiet {
        let mut seen = std::collections::HashSet::new();
        rows.iter().filter(|r| seen.insert(r.1["ID"].clone())).for_each(|r| println!("{}", r.1["ID"].as_str().unwrap_or("")));
        return Ok(0);
    }
    if let Some(f) = format {
        return formatted(&f, rows.into_iter().map(|r| r.1));
    }
    if term::json() {
        println!("{}", serde_json::to_string_pretty(&rows.into_iter().map(|r| r.1).collect::<Vec<_>>())?);
        return Ok(0);
    }
    let mut cols = vec!["Repository", "Tag", "ID", "CreatedSince", "Size"];
    let mut head = vec!["REPOSITORY", "TAG", "IMAGE ID", "CREATED", "SIZE"];
    if digests {
        cols.insert(2, "Digest");
        head.insert(2, "DIGEST");
    }
    term::table(
        &head,
        &rows.iter().map(|(_, r)| cols.iter().map(|c| r[*c].as_str().unwrap_or("").to_string()).collect()).collect::<Vec<_>>(),
    );
    Ok(0)
}

/// `*` matches anything except `/`.
pub fn glob(p: &str, s: &str) -> bool {
    match p.split_once('*') {
        None => p == s,
        Some((a, rest)) => s.strip_prefix(a).is_some_and(|s| {
            let end = s.find('/').unwrap_or(s.len());
            (0..=end).filter(|i| s.is_char_boundary(*i)).any(|i| glob(rest, &s[i..]))
        }),
    }
}
#[cfg(test)]
mod tests {
    #[test]
    fn globbing() {
        assert!(super::glob("ngin*", "nginx") && super::glob("*/app:*", "me/app:1") && !super::glob("n*", "n/x") && super::glob("x", "x"));
    }
}
