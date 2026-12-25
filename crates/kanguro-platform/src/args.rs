//! Translate host paths in a `kanguro` command line.
//!
//! Only what belongs to Kanguro is translated. The command that runs inside the
//! container is left exactly as written.

use std::ffi::OsString;

/// Options of `run`, `create` and `exec` that take no value. Everything else that
/// starts with a dash and has no `=` consumes the next argument.
const FLAGS: &[&str] = &[
    "--detach",
    "--interactive",
    "--tty",
    "--rm",
    "--init",
    "--privileged",
    "--read-only",
    "--publish-all",
    "--quiet",
    "--json",
    "--no-healthcheck",
    "--oom-kill-disable",
    "--help",
    "--disable-content-trust",
];
const SHORT_FLAGS: &str = "ditqP";
/// Options whose value is a path of the host, whatever the command.
const PATHS: &[&str] = &[
    "-f",
    "--file",
    "--env-file",
    "--label-file",
    "--cidfile",
    "--iidfile",
    "-o",
    "--output",
    "-i",
    "--input",
    "--project-directory",
    "--build-context",
];

/// Translate `argv` (without the program name). `map` turns a host path into a guest
/// path and returns `None` for anything that is not one.
pub fn translate(argv: &[OsString], map: &dyn Fn(&str) -> Option<String>) -> Vec<OsString> {
    let Some(a) = argv.iter().map(|s| s.to_str().map(str::to_owned)).collect::<Option<Vec<_>>>() else {
        return argv.to_vec();
    };
    let sub = a.iter().position(|x| !x.starts_with('-')).unwrap_or(a.len());
    let mut cmd = a.get(sub).map(String::as_str).unwrap_or_default();
    let mut start = sub + 1;
    if cmd == "container" {
        cmd = a.get(start).map(String::as_str).unwrap_or_default();
        start += 1;
    }
    let mut out: Vec<String> = a[..start.min(a.len())].to_vec();
    let mut i = start;
    let runs = matches!(cmd, "run" | "create" | "exec");
    while i < a.len() {
        let x = &a[i];
        if runs && !x.starts_with('-') {
            // The image (or container); the rest belongs to the program inside.
            out.extend_from_slice(&a[i..]);
            break;
        }
        if x == "--" {
            out.extend_from_slice(&a[i..]);
            break;
        }
        if let Some((k, v)) = x.split_once('=').filter(|(k, _)| k.starts_with("--")) {
            out.push(format!("{k}={}", option(k, v, map)));
        } else if x.starts_with("--") {
            out.push(x.clone());
            let value = if runs {
                !FLAGS.contains(&x.as_str())
            } else {
                PATHS.contains(&x.as_str()) || matches!(x.as_str(), "--volume" | "--mount" | "--secret")
            };
            if value && i + 1 < a.len() {
                i += 1;
                out.push(option(x, &a[i], map));
            }
        } else if x.starts_with('-') && x.len() > 1 {
            // `-itv C:\\x:/x`, `-vC:\\x:/x`: flags, then maybe one option with its value.
            match x[1..].char_indices().find(|(_, c)| if runs { !SHORT_FLAGS.contains(*c) } else { "foiv".contains(*c) }) {
                Some((n, c)) if n + 1 + c.len_utf8() < x.len() => {
                    let cut = n + 1 + c.len_utf8();
                    out.push(format!("{}{}", &x[..cut], option(&format!("-{c}"), &x[cut..], map)));
                }
                Some((_, c)) if i + 1 < a.len() => {
                    out.push(x.clone());
                    i += 1;
                    out.push(option(&format!("-{c}"), &a[i], map));
                }
                _ => out.push(x.clone()),
            }
        } else if cmd == "cp" {
            out.push(copy(x, map));
        } else {
            out.push(map(x).unwrap_or_else(|| x.clone()));
        }
        i += 1;
    }
    out.into_iter().map(OsString::from).collect()
}

fn option(k: &str, v: &str, map: &dyn Fn(&str) -> Option<String>) -> String {
    match k {
        "-v" | "--volume" => volume(v, map),
        "--mount" | "--secret" => pairs(v, map),
        k if PATHS.contains(&k) => map(v).unwrap_or_else(|| v.into()),
        _ => v.into(),
    }
}

/// `C:\data:/data:ro`, where the first colon may belong to a drive letter.
fn volume(v: &str, map: &dyn Fn(&str) -> Option<String>) -> String {
    let drive = v.len() > 2 && v.as_bytes()[0].is_ascii_alphabetic() && v.as_bytes()[1] == b':' && matches!(v.as_bytes()[2], b'\\' | b'/');
    let Some(cut) = v[if drive { 2 } else { 0 }..].find(':').map(|n| n + if drive { 2 } else { 0 }) else { return v.into() };
    match map(&v[..cut]) {
        Some(p) => format!("{p}{}", &v[cut..]),
        None => v.into(),
    }
}

/// `type=bind,source=C:\data,target=/data`
fn pairs(v: &str, map: &dyn Fn(&str) -> Option<String>) -> String {
    let one = |p: &str| match p.split_once('=') {
        Some((k @ ("source" | "src"), s)) => format!("{k}={}", map(s).unwrap_or_else(|| s.into())),
        _ => p.to_string(),
    };
    v.split(',').map(one).collect::<Vec<_>>().join(",")
}

/// `cp` mixes host paths and `container:/path`. Container names have at least two
/// characters, so `C:` is always a drive.
fn copy(x: &str, map: &dyn Fn(&str) -> Option<String>) -> String {
    map(x).unwrap_or_else(|| x.into())
}

/// Windows path as seen in WSL: `C:\Users\me` is `/mnt/c/Users/me`. Relative paths
/// only need their separators changed. Anything else is not a path.
pub fn windows_to_wsl(p: &str) -> Option<String> {
    let b = p.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b.len() == 2 || matches!(b[2], b'\\' | b'/')) {
        let rest = p[2..].replace('\\', "/");
        let rest = rest.trim_end_matches('/');
        return Some(format!("/mnt/{}{rest}", b[0].to_ascii_lowercase() as char));
    }
    // \\wsl.localhost\kanguro\home\x and \\wsl$\kanguro\home\x are already inside.
    for pre in [r"\\wsl.localhost\", r"\\wsl$\"] {
        if let Some(r) = p.strip_prefix(pre) {
            let (distro, path) = r.split_once('\\').unwrap_or((r, ""));
            return (distro.eq_ignore_ascii_case(crate::wsl::DISTRO)).then(|| format!("/{}", path.replace('\\', "/")));
        }
    }
    (p.starts_with(".\\") || p.starts_with("..\\") || p == "." || p == "..").then(|| p.replace('\\', "/"))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn t(s: &[&str]) -> Vec<String> {
        translate(&s.iter().map(OsString::from).collect::<Vec<_>>(), &windows_to_wsl)
            .into_iter()
            .map(|s| s.into_string().unwrap())
            .collect()
    }
    #[test]
    fn paths() {
        for (a, b) in [
            (r"C:\Users\me\app", Some("/mnt/c/Users/me/app")),
            ("d:/media/", Some("/mnt/d/media")),
            (r"C:\", Some("/mnt/c")),
            (r".\src", Some("./src")),
            (r"\\wsl.localhost\kanguro\home\x", Some("/home/x")),
            (r"\\wsl$\Ubuntu\home\x", None),
            ("nginx:alpine", None),
            ("db:/data", None),
            ("volume", None),
        ] {
            assert_eq!(windows_to_wsl(a).as_deref(), b, "{a}");
        }
    }
    #[test]
    fn run_leaves_the_program_alone() {
        assert_eq!(
            t(&[
                "run",
                "-it",
                "--rm",
                "-v",
                r"C:\data:/data:ro",
                "-e",
                r"P=C:\x",
                "--name",
                "web",
                "alpine",
                "echo",
                r"C:\not\touched",
                "-v",
                r"C:\a:/b"
            ]),
            [
                "run",
                "-it",
                "--rm",
                "-v",
                "/mnt/c/data:/data:ro",
                "-e",
                r"P=C:\x",
                "--name",
                "web",
                "alpine",
                "echo",
                r"C:\not\touched",
                "-v",
                r"C:\a:/b"
            ]
        );
        assert_eq!(
            t(&["run", r"-vD:\m:/m", "--volume=named:/x", r"--mount=type=bind,src=C:\a,dst=/a", "i"]),
            ["run", "-v/mnt/d/m:/m", "--volume=named:/x", "--mount=type=bind,src=/mnt/c/a,dst=/a", "i"]
        );
        assert_eq!(
            t(&["run", "--env-file", r"C:\e.env", "-p", "80:80", "i", "."]),
            ["run", "--env-file", "/mnt/c/e.env", "-p", "80:80", "i", "."]
        );
        assert_eq!(t(&["container", "run", "-v", r"C:\a:/a", "i"]), ["container", "run", "-v", "/mnt/c/a:/a", "i"]);
    }
    #[test]
    fn clusters() {
        assert_eq!(t(&["run", "-p80:80", "i", r"C:\x"]), ["run", "-p80:80", "i", r"C:\x"]);
        assert_eq!(t(&["run", "-itv", r"C:\x:/x", "i"]), ["run", "-itv", "/mnt/c/x:/x", "i"]);
        assert_eq!(t(&["run", "-it", "i", r"C:\x"]), ["run", "-it", "i", r"C:\x"]);
    }
    #[test]
    fn other_commands() {
        assert_eq!(
            t(&["build", "-t", "demo", "-f", r"C:\p\Dockerfile", r"C:\p"]),
            ["build", "-t", "demo", "-f", "/mnt/c/p/Dockerfile", "/mnt/c/p"]
        );
        assert_eq!(t(&["build", "-t", "demo", "."]), ["build", "-t", "demo", "."]);
        assert_eq!(t(&["cp", r"C:\a.txt", "web:/a.txt"]), ["cp", "/mnt/c/a.txt", "web:/a.txt"]);
        assert_eq!(t(&["compose", "-f", r"D:\s\compose.yaml", "up", "-d"]), ["compose", "-f", "/mnt/d/s/compose.yaml", "up", "-d"]);
        assert_eq!(t(&["hop", r"C:\proj", "--yes"]), ["hop", "/mnt/c/proj", "--yes"]);
        assert_eq!(t(&["logs", "-f", "web"]), ["logs", "-f", "web"]);
        assert_eq!(t(&["--json", "ps"]), ["--json", "ps"]);
        assert_eq!(t(&[]), Vec::<String>::new());
    }
}
