//! `kanguro switch`.

use crate::{open, term};
use kanguro_migrate::switch::{Journal, Msg, Phase};
use kanguro_migrate::{Docker, Options, Outcome, Plan, Ui, cleanup, cleanup_check, examine, rollback, rollback_check};
use kanguro_runtime::{Error, Result};
use serde_json::json;
use std::io::{IsTerminal, Write};
use std::sync::Mutex;

#[derive(clap::Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct SwitchArgs {
    /// Show what would happen and change nothing
    #[arg(long)]
    dry_run: bool,
    /// Only these containers or projects (comma separated)
    #[arg(long, value_delimiter = ',')]
    only: Vec<String>,
    /// All except these
    #[arg(long, value_delimiter = ',')]
    exclude: Vec<String>,
    /// Do not ask
    #[arg(short, long)]
    yes: bool,
    /// Compare every copied volume by hash
    #[arg(long)]
    verify: bool,
    /// Seconds each service has to answer again
    #[arg(long, default_value_t = 120)]
    patience: u64,
    #[command(subcommand)]
    cmd: Option<Sub>,
}
#[derive(clap::Subcommand)]
enum Sub {
    /// Return services to Docker (all, or the ones named)
    Rollback {
        services: Vec<String>,
        #[arg(short, long)]
        yes: bool,
        /// Also bring back data created in Kanguro
        #[arg(long)]
        with_data: bool,
    },
    /// Delete the originals from Docker, after 7 days without failures
    Cleanup,
    /// Show what was moved
    Status,
}

struct Term {
    live: Mutex<bool>,
}
impl Term {
    fn clear(&self) {
        if let Ok(mut l) = self.live.lock()
            && std::mem::take(&mut *l)
        {
            eprint!("\r\x1b[2K");
        }
    }
}
fn say(m: &Msg) -> String {
    crate::i18n::tf(m.key, &m.args.iter().map(|a| a as &dyn std::fmt::Display).collect::<Vec<_>>())
}

impl Ui for Term {
    fn info(&self, m: Msg) {
        self.clear();
        eprintln!("{} {}", term::brand("•"), say(&m));
    }
    fn warn(&self, m: Msg) {
        self.clear();
        term::warn(say(&m));
    }
    fn done(&self, m: Msg) {
        self.clear();
        eprintln!("{} {}", term::green("✔"), say(&m));
    }
    fn bytes(&self, task: &str, done: u64, total: u64) {
        if std::io::stderr().is_terminal() && total > 0 {
            let f = (done as f64 / total as f64).min(1.0);
            let n = (f * 30.0) as usize;
            if let Ok(mut l) = self.live.lock() {
                *l = true;
            }
            eprint!(
                "\r\x1b[2K  {} {}{} {}/{}",
                term::dim(task),
                term::brand(&"━".repeat(n)),
                term::dim(&"━".repeat(30 - n)),
                term::size(done),
                term::size(total)
            );
            let _ = std::io::stderr().flush();
        }
    }
}

fn show(p: &Plan) {
    println!("{} Docker {} ({}, {})\n", term::brand("Kanguro switch"), p.docker_version, p.storage, p.docker_root);
    if !p.groups.is_empty() {
        println!("{}", term::bold(&tr!("Will move")));
        let mut rows = Vec::new();
        for g in &p.groups {
            for (n, i) in g.items.iter().enumerate() {
                let vol: u64 = i.volumes.iter().filter_map(|v| p.volumes.get(v)).map(|v| v.bytes).sum();
                rows.push(vec![
                    if n == 0 { term::bold(&g.name) } else { String::new() },
                    i.name.clone(),
                    i.image.clone(),
                    if i.running { term::green(&tr!("running")) } else { term::dim(&tr!("stopped")) },
                    if i.volumes.is_empty() { "-".into() } else { format!("{} ({})", i.volumes.len(), term::size(vol)) },
                    if n == 0 {
                        if g.items.iter().any(|i| i.running) { format!("~{} s", p.downtime(g)) } else { "-".into() }
                    } else {
                        String::new()
                    },
                ]);
            }
        }
        term::table(&[&tr!("SERVICE"), &tr!("CONTAINER"), &tr!("IMAGE"), &tr!("STATE"), &tr!("VOLUMES"), &tr!("INTERRUPTION")], &rows);
        println!();
    }
    if let Some(w) = &p.wings {
        println!(
            "{} {} · {} {} · {}\n",
            term::bold("Pterodactyl"),
            w.unit,
            w.servers.len(),
            tr!("servers"),
            tr!("their data is not moved; servers are stopped in order and started again")
        );
    }
    if !p.already.is_empty() {
        println!("{} {}\n", term::green("✔"), tr!("Already in Kanguro: {}", p.already.join(", ")));
    }
    if !p.skipped.is_empty() {
        println!("{}", term::bold(&tr!("Will stay in Docker")));
        for i in &p.skipped {
            println!(
                "  {} {} {}",
                term::yellow("•"),
                i.name,
                term::dim(&format!("— {}", crate::i18n::t(i.blocked.as_deref().unwrap_or(""))))
            );
        }
        println!();
    }
    let notes: Vec<String> =
        p.groups.iter().flat_map(|g| &g.items).flat_map(|i| i.notes.iter().map(move |n| format!("{}: {n}", i.name))).collect();
    for (pr, f) in &p.missing_compose {
        term::warn(tr!(
            "The Compose files of {} are missing ({}): an equivalent file will be written",
            pr,
            if f.is_empty() { "?".into() } else { f.join(", ") }
        ));
    }
    notes.iter().for_each(term::warn);
    if p.unused_images > 0 {
        term::note(tr!("{} images are not used by any container and will not be copied", p.unused_images));
    }
    println!(
        "{:<18} {}  {}",
        tr!("Space needed"),
        term::bold(&term::size(p.needed())),
        term::dim(&format!("({} {})", term::size(p.free_bytes), tr!("free")))
    );
    println!(
        "{:<18} {}",
        tr!("Copy method"),
        if p.reflinks { tr!("instant clones (reflinks)") } else { tr!("copy while Docker runs, then only what changed") }
    );
    println!("{}", term::dim(&tr!("Folders mounted from the host are used where they are. Docker's data is only read.")));
}

pub fn run(a: SwitchArgs) -> Result<i32> {
    if !nix::unistd::geteuid().is_root() || std::env::var_os("KANGURO_ROOTLESS_UID").is_some() {
        return Err(Error::Forbidden("`kanguro switch` needs root to read Docker's data: use sudo".into()));
    }
    let e = open()?;
    let ui = Term { live: Mutex::new(false) };
    match a.cmd {
        Some(Sub::Rollback { services, yes, with_data }) => {
            let changed = rollback_check(&e, &services)?;
            let mut data = with_data;
            if !changed.is_empty() {
                term::warn(tr!("These volumes have changes made since the switch:"));
                for (v, n) in &changed {
                    eprintln!("    {v}: {n} {}", tr!("files"));
                }
                if !data {
                    data = !yes && term::confirm(&tr!("Bring that data back to Docker? Docker's current version is saved first"));
                    if !data {
                        term::warn(tr!(
                            "Docker will continue with the data it had before the switch. The new data stays in Kanguro's volumes; use --with-data to bring it back"
                        ));
                    }
                }
            }
            if !yes
                && !term::confirm(&if services.is_empty() {
                    tr!("Return everything to Docker?")
                } else {
                    tr!("Return {} to Docker?", services.join(", "))
                })
            {
                return Ok(1);
            }
            finish(rollback(&e, &services, data, &ui)?, true)
        }
        Some(Sub::Cleanup) => {
            let l = cleanup_check(&e)?;
            println!("{}", term::bold(&tr!("This deletes from Docker, for good:")));
            for (k, _, n) in &l {
                println!("  {} {n}", k.trim_end_matches('s'));
            }
            term::warn(tr!("After this, `kanguro switch rollback` is no longer possible for these services."));
            if !term::confirm(&tr!("Delete the originals?")) || !term::confirm(&tr!("Are you sure? This cannot be undone")) {
                return Ok(1);
            }
            cleanup(&e, &l, &ui)?;
            Ok(0)
        }
        Some(Sub::Status) => {
            let j = Journal::load(&e).ok_or_else(|| Error::NotFound("nothing was switched from Docker on this machine".into()))?;
            if term::json() {
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &j.entries
                            .iter()
                            .map(|x| json!({"name": x.group.name, "state": x.phase, "error": x.error, "finished": x.finished}))
                            .collect::<Vec<_>>()
                    )?
                );
                return Ok(0);
            }
            let label = |p: Phase| match p {
                Phase::Done => term::green(&tr!("in Kanguro")),
                Phase::Moving => term::yellow(&tr!("interrupted")),
                Phase::Pending => tr!("pending"),
                Phase::Returned => term::yellow(&tr!("in Docker (failed)")),
                Phase::RolledBack => tr!("in Docker (rolled back)"),
            };
            let mut rows: Vec<Vec<String>> = j
                .entries
                .iter()
                .map(|x| {
                    vec![
                        x.group.name.clone(),
                        label(x.phase),
                        x.finished.clone().unwrap_or_default().chars().take(19).collect(),
                        x.error.clone().unwrap_or_default(),
                    ]
                })
                .collect();
            if let Some(w) = &j.wings {
                rows.push(vec![
                    "pterodactyl".into(),
                    label(w.phase),
                    w.finished.clone().unwrap_or_default().chars().take(19).collect(),
                    w.error.clone().unwrap_or_default(),
                ]);
            }
            term::table(&[&tr!("SERVICE"), &tr!("STATE"), &tr!("SINCE"), ""], &rows);
            Ok(0)
        }
        None => {
            let d = Docker::local();
            let p = examine(&d, &e, &a.only, &a.exclude)?;
            if term::json() {
                println!("{}", serde_json::to_string_pretty(&p)?);
            } else {
                show(&p);
            }
            if p.groups.is_empty() && p.wings.is_none() {
                term::note(tr!("Nothing to move."));
                return Ok(0);
            }
            if a.dry_run {
                term::note(tr!("Dry run: nothing was changed."));
                return Ok(0);
            }
            if !a.yes && !term::confirm(&tr!("Move these services to Kanguro now?")) {
                term::note(tr!("Nothing was changed."));
                return Ok(1);
            }
            finish(kanguro_migrate::run(&e, &d, &p, &Options { verify: a.verify, patience: a.patience }, &ui)?, false)
        }
    }
}

fn finish(o: Outcome, back: bool) -> Result<i32> {
    if term::json() {
        println!(
            "{}",
            json!({"moved": o.moved.iter().map(|(n, ms)| json!({"name": n, "milliseconds": ms})).collect::<Vec<_>>(), "failed": o.failed.iter().map(|(n, e)| json!({"name": n, "error": e})).collect::<Vec<_>>()})
        );
        return Ok(!o.failed.is_empty() as i32);
    }
    println!();
    for (n, e) in &o.failed {
        println!("{} {n} {}", term::red("✘"), term::dim(&format!("— {e}")));
    }
    if back {
        term::ok(tr!("{} services are in Docker again", o.moved.len()));
    } else {
        if o.failed.is_empty() {
            term::ok(tr!("Services moved: {}", o.moved.len()));
        } else {
            term::ok(tr!("{} services moved, {} stayed in Docker", o.moved.len(), o.failed.len()));
        }
        if !o.moved.is_empty() {
            term::note(tr!(
                "Your Docker data is intact. To go back: kanguro switch rollback. Full report: {}",
                open()?.paths.root.join("switch/report.json").display()
            ));
        }
    }
    Ok(!o.failed.is_empty() as i32)
}
