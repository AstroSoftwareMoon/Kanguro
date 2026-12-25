//! `kanguro why`: what happened, why, and what to do about it.

use crate::{open, term};
use kanguro_runtime::inspect::status_text;
use kanguro_runtime::logs::{ReadOpts, read};
use kanguro_runtime::{Container, Engine, Result, State, Status};
use serde_json::json;
use std::os::unix::fs::MetadataExt;

pub struct Finding {
    pub why: String,
    pub fix: String,
}
fn f(why: impl Into<String>, fix: impl Into<String>) -> Finding {
    Finding { why: why.into(), fix: fix.into() }
}

/// Text in the log -> cause and remedy. First match wins, so specific ones go first.
const LOG_RULES: &[(&str, &str, &str)] = &[
    (
        "you need to agree to the eula",
        "The Minecraft server waits for the EULA to be accepted.",
        "Set eula=true in eula.txt, or the variable EULA=TRUE if the image supports it.",
    ),
    (
        "unsupportedclassversionerror",
        "The program was built for a newer Java than the one in this image.",
        "Use an image with a newer Java version.",
    ),
    (
        "could not reserve enough space for",
        "Java asked for more memory than the container may use.",
        "Lower -Xmx or raise the limit: kanguro update --memory 4g <container>.",
    ),
    ("java.lang.outofmemoryerror", "Java ran out of heap.", "Raise -Xmx and leave the container limit about 20% above it."),
    (
        "failed to bind to port",
        "Another program inside the same network already uses that port.",
        "Change the port in the server's configuration.",
    ),
    (
        "address already in use",
        "The program could not open its port because something else uses it.",
        "Look for a second copy of the program, or change its port. With --network host the whole machine shares ports: check `ss -lntup`.",
    ),
    (
        "exec format error",
        "The program is for another processor type (for example ARM on a PC).",
        "Pull the image for this machine: kanguro pull --platform linux/amd64 <image>.",
    ),
    (
        "no space left on device",
        "The disk is full.",
        "Free space: `kanguro system df` shows what containers use and `kanguro system prune` removes what is unused.",
    ),
    (
        "read-only file system",
        "The program tried to write where it is not allowed to.",
        "Mount a volume on that folder, or remove --read-only or :ro if they were not intended.",
    ),
    (
        "database files are incompatible with server",
        "The data belongs to another major version of PostgreSQL.",
        "Go back to the previous image version and migrate with pg_dumpall before upgrading.",
    ),
    (
        "database is uninitialized and superuser password is not specified",
        "PostgreSQL needs an administrator password the first time.",
        "Set the variable POSTGRES_PASSWORD.",
    ),
    (
        "database is uninitialized and password option is not specified",
        "MariaDB or MySQL needs an administrator password the first time.",
        "Set MARIADB_ROOT_PASSWORD (or MYSQL_ROOT_PASSWORD).",
    ),
    (
        "access denied for user",
        "The database rejected the user name or password.",
        "Check the credentials. The *_PASSWORD variables only work when the database is created; later, change the password inside it.",
    ),
    (
        "password authentication failed",
        "The database rejected the password.",
        "Check the credentials. POSTGRES_PASSWORD only applies when the database is created.",
    ),
    (
        "econnrefused",
        "It tried to connect to another service that was not listening.",
        "Start that service first, use its container name instead of localhost, and in Compose use depends_on with condition: service_healthy.",
    ),
    (
        "connection refused",
        "It tried to connect to another service that was not listening.",
        "Start that service first and use its container name instead of localhost.",
    ),
    (
        "could not resolve host",
        "It could not find a server by name.",
        "Check the name and that both containers share a network of yours: the default network has no name resolution.",
    ),
    (
        "getaddrinfo",
        "It could not find a server by name.",
        "Check the name and that both containers share a network of yours: the default network has no name resolution.",
    ),
    ("temporary failure in name resolution", "DNS does not work from the container.", "Try --dns 1.1.1.1 and run `kanguro doctor`."),
    (
        "cannot find module",
        "Node.js is missing a package or a file.",
        "Run npm install while building the image, and check that a volume does not hide node_modules.",
    ),
    ("modulenotfounderror", "Python is missing a package.", "Add it to requirements.txt and rebuild the image."),
    (
        "permission denied",
        "The program was not allowed to open a file or folder.",
        "Check the owner of the mounted folders against the container's user.",
    ),
    (
        "operation not permitted",
        "The program needs a permission containers do not have by default.",
        "Find which one it documents and add only that: --cap-add or --device.",
    ),
    (
        "segmentation fault",
        "The program crashed (memory error).",
        "Try another version of the image; if it repeats, test the machine's memory.",
    ),
    (
        "no such file or directory",
        "A file it needs does not exist in the container.",
        "Check the paths in the command and the mounted folders.",
    ),
];

pub fn log_tail(e: &Engine, c: &Container, n: usize) -> Vec<String> {
    let mut v = Vec::new();
    let _ = read(
        &e.log_path(c),
        &ReadOpts { tail: Some(n), ..Default::default() },
        || false,
        |_, b| {
            v.push(String::from_utf8_lossy(b).trim_end().to_string());
            Ok(())
        },
    );
    v
}

/// Folders the container's user cannot use.
fn ownership(c: &Container) -> Option<Finding> {
    let uid: u32 = c.config.user.split(':').next()?.parse().ok().filter(|u| *u != 0)?;
    let m = c
        .mounts
        .iter()
        .filter(|m| m.typ == "bind" && m.rw)
        .find(|m| std::fs::metadata(&m.source).is_ok_and(|x| x.is_dir() && x.uid() != uid && x.mode() & 0o002 == 0))?;
    let own = std::fs::metadata(&m.source).ok()?.uid();
    Some(f(
        tr!("The container runs as user {}, but {} belongs to user {}, so it cannot write there.", uid, m.source, own),
        tr!("Give it to that user: sudo chown -R {} {}", uid, m.source),
    ))
}

pub fn findings(e: &Engine, c: &Container, s: &State, log: &[String]) -> Vec<Finding> {
    let mut v = Vec::new();
    let mem = c.host_config.resources.memory;
    if s.oom_killed {
        v.push(f(
            if mem > 0 {
                tr!("It used more memory than its limit ({}) and the kernel stopped it.", term::size_bin(mem as u64))
            } else {
                tr!("The machine ran out of memory and the kernel stopped it.")
            },
            tr!(
                "Raise the limit with `kanguro update --memory {} {}`, or make the program use less.",
                term::size_bin((mem.max(256 << 20) as u64) * 2).replace("iB", "").to_lowercase(),
                c.name
            ),
        ));
    }
    if !s.error.is_empty() {
        let m = &s.error;
        v.push(if m.contains("port is already allocated") {
            f(m.clone(), tr!("Stop the program that uses the port or publish on another one, for example `-p 8081:80`."))
        } else if m.contains("not mounted") {
            f(m.clone(), tr!("Mount the disk. Kanguro refuses to start so the service does not write into an empty folder."))
        } else if m.contains("executable file not found") || m.contains("permission denied") {
            f(m.clone(), tr!("Check the command, or open a shell with `kanguro run -it --entrypoint sh <image>`."))
        } else if m.contains("stopped unexpectedly") {
            f(
                tr!("The machine was switched off or the container's supervisor was killed."),
                tr!("Start it again. With --restart unless-stopped it would start by itself."),
            )
        } else {
            f(m.clone(), tr!("Fix that and start it again with `kanguro start {}`.", c.name))
        });
    }
    let text = log.join("\n").to_lowercase();
    if text.lines().any(|l| l.starts_with("exec /") && l.ends_with(": no such file or directory")) {
        // The file was found a moment before: what is missing is what runs it.
        v.push(f(
            tr!("The program is in the image, but the loader or interpreter it needs is not."),
            tr!("Typical when a program built on Debian or Ubuntu runs on Alpine, or on `FROM scratch`: build it on the same base, or link it statically. In a script, check its first line (#!)."),
        ));
        return v;
    }
    if let Some((_, w, x)) = LOG_RULES.iter().find(|r| text.contains(r.0)) {
        if w.contains("not allowed to open")
            && let Some(o) = ownership(c)
        {
            v.push(o);
        } else {
            v.push(f(crate::i18n::t(w), crate::i18n::t(x)));
        }
    }
    if let Some(h) = s.health.as_ref().filter(|h| h.status == "unhealthy") {
        let last = h.log.last();
        v.push(f(
            tr!("Its health check fails: {}", last.map(|l| format!("exit {}: {}", l.exit_code, l.output.trim())).unwrap_or_default()),
            tr!(
                "Run the same check by hand: kanguro exec {} {}",
                c.name,
                c.config.healthcheck.as_ref().map(|h| h.test.iter().skip(1).cloned().collect::<Vec<_>>().join(" ")).unwrap_or_default()
            ),
        ));
    }
    if v.is_empty() && !s.status.is_up() {
        v.push(match s.exit_code {
            0 => f(
                tr!("The program finished normally. A container lives as long as its main program."),
                tr!("If it should keep running, check that the command stays in the foreground (for example `nginx -g 'daemon off;'`)."),
            ),
            1..=2 => f(
                tr!("The program ended with an error of its own (code {}).", s.exit_code),
                tr!("The answer is usually in the last lines of its output, shown below."),
            ),
            126 => f(tr!("The command exists but is not executable."), tr!("Add `RUN chmod +x <file>` to the Dockerfile.")),
            127 => f(
                tr!("The command does not exist in the image."),
                tr!("Check the command, or open a shell with `kanguro run -it --entrypoint sh <image>`."),
            ),
            137 if c.user_stopped => f(
                tr!("You stopped it, and it did not react in time, so it was killed."),
                tr!("Give it longer with `kanguro stop -t 60`, or make the program handle SIGTERM."),
            ),
            137 => f(
                tr!("Something killed it (SIGKILL): a person, another program, or the system."),
                tr!("Look at `journalctl -k` around that time."),
            ),
            139 => f(
                tr!("The program crashed (memory error)."),
                tr!("Try another version of the image; if it repeats, test the machine's memory."),
            ),
            143 if c.user_stopped => f(tr!("You stopped it. Nothing is wrong."), tr!("Start it with `kanguro start {}`.", c.name)),
            143 => f(tr!("It was asked to stop (SIGTERM) and did."), tr!("Start it with `kanguro start {}`.", c.name)),
            n => f(tr!("The program ended with code {}.", n), tr!("The answer is usually in the last lines of its output, shown below.")),
        });
    }
    let _ = e;
    v
}

pub fn run(name: &str) -> Result<i32> {
    let e = open()?;
    let c = e.find(name)?;
    let s = e.state(&c.id);
    let log = log_tail(&e, &c, 60);
    let fs = findings(&e, &c, &s, &log);
    if term::json() {
        println!(
            "{}",
            serde_json::to_string_pretty(
                &json!({"container": c.name, "status": status_text(&s), "exit_code": s.exit_code, "findings": fs.iter().map(|x| json!({"why": x.why, "fix": x.fix})).collect::<Vec<_>>(), "log": log})
            )?
        );
        return Ok(0);
    }
    println!("{} {}", term::bold(&c.name), if s.status.is_up() { term::green(&status_text(&s)) } else { term::red(&status_text(&s)) });
    if s.status == Status::Created && s.error.is_empty() {
        println!("\n{}", tr!("It has not been started yet. Start it with `kanguro start {}`.", c.name));
        return Ok(0);
    }
    if s.restart_count > 0 {
        println!("{}", tr!("It has restarted {} times.", s.restart_count));
    }
    if fs.is_empty() {
        println!("\n{} {}", term::green("✔"), tr!("It is running and nothing looks wrong."));
        return Ok(0);
    }
    for x in &fs {
        println!("\n{} {}\n  {} {}", term::red("✘"), x.why, term::brand("→"), x.fix);
    }
    if !log.is_empty() {
        println!("\n{}", term::dim(&tr!("Last lines of its output:")));
        for l in log.iter().rev().take(8).rev() {
            println!("  {} {l}", term::dim("│"));
        }
    }
    Ok(0)
}
