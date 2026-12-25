//! Dockerfile parser: directives, continuations, heredocs, flags, JSON form and
//! variable expansion. Anything unknown is an error that names the line.

use kanguro_image::{Error, Result};
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq)]
pub struct Heredoc {
    pub name: String,
    pub body: String,
    /// `<<"EOF"`: no variable expansion.
    pub literal: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Instruction {
    pub line: usize,
    /// Upper case.
    pub name: String,
    pub flags: Vec<(String, String)>,
    /// Everything after the flags, continuations joined.
    pub rest: String,
    pub heredocs: Vec<Heredoc>,
}
impl Instruction {
    pub fn err(&self, m: impl std::fmt::Display) -> Error {
        Error::Invalid(format!("Dockerfile line {}: {}: {m}", self.line, self.name))
    }
    pub fn flag(&self, k: &str) -> Option<&str> {
        self.flags.iter().rev().find(|f| f.0 == k).map(|f| f.1.as_str())
    }
    pub fn allow_flags(&self, ok: &[&str]) -> Result<()> {
        match self.flags.iter().find(|f| !ok.contains(&f.0.as_str())) {
            Some(f) => Err(self.err(format!("unknown flag: --{}", f.0))),
            None => Ok(()),
        }
    }
    /// JSON array form, if that is what was written.
    pub fn json(&self) -> Option<Vec<String>> {
        let r = self.rest.trim();
        if r.starts_with('[') { serde_json::from_str(r).ok() } else { None }
    }
    pub fn text(&self) -> String {
        let f: String =
            self.flags.iter().map(|(k, v)| if v == "true" && k == "link" { format!("--{k} ") } else { format!("--{k}={v} ") }).collect();
        format!("{} {f}{}", self.name, self.rest)
    }
}

const KNOWN: &[&str] = &[
    "FROM",
    "RUN",
    "CMD",
    "LABEL",
    "MAINTAINER",
    "EXPOSE",
    "ENV",
    "ADD",
    "COPY",
    "ENTRYPOINT",
    "VOLUME",
    "USER",
    "WORKDIR",
    "ARG",
    "ONBUILD",
    "STOPSIGNAL",
    "HEALTHCHECK",
    "SHELL",
];

pub fn parse(text: &str) -> Result<Vec<Instruction>> {
    let mut esc = '\\';
    // Directives are only valid before anything else.
    for l in text.lines() {
        let Some(d) = l.trim().strip_prefix('#') else { break };
        let Some((k, v)) = d.split_once('=') else { break };
        match k.trim().to_ascii_lowercase().as_str() {
            "escape" => {
                esc = match v.trim() {
                    "\\" => '\\',
                    "`" => '`',
                    x => return Err(Error::Invalid(format!("Dockerfile: invalid escape directive {x:?}"))),
                }
            }
            "syntax" | "check" => {}
            _ => break,
        }
    }
    let lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let first = i;
        let t = lines[i].trim();
        i += 1;
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        let mut full = String::new();
        let mut cur = lines[first].trim_start().to_string();
        loop {
            let e = cur.trim_end();
            if let Some(x) = e.strip_suffix(esc) {
                full.push_str(x);
                // Comments and blank lines inside a continuation are dropped.
                while i < lines.len() && (lines[i].trim().starts_with('#') || lines[i].trim().is_empty()) {
                    i += 1;
                }
                if i >= lines.len() {
                    break;
                }
                cur = lines[i].to_string();
                i += 1;
            } else {
                full.push_str(e);
                break;
            }
        }
        let (name, rest) = full.split_once(char::is_whitespace).unwrap_or((&full, ""));
        let name = name.to_ascii_uppercase();
        if !KNOWN.contains(&name.as_str()) {
            return Err(Error::Invalid(format!("Dockerfile line {}: unknown instruction: {name}", first + 1)));
        }
        let mut ins = Instruction { line: first + 1, name, flags: vec![], rest: String::new(), heredocs: vec![] };
        let mut r = rest.trim_start();
        if matches!(ins.name.as_str(), "FROM" | "RUN" | "ADD" | "COPY" | "HEALTHCHECK") {
            while let Some(f) = r.strip_prefix("--") {
                let end = f.find(char::is_whitespace).unwrap_or(f.len());
                let (k, v) = f[..end].split_once('=').unwrap_or((&f[..end], "true"));
                ins.flags.push((k.to_string(), v.trim_matches('"').to_string()));
                r = f[end..].trim_start();
            }
        }
        ins.rest = r.trim_end().to_string();
        if matches!(ins.name.as_str(), "RUN" | "COPY" | "ADD") {
            for (tag, strip, literal) in heredoc_tags(&ins.rest) {
                let mut body = String::new();
                loop {
                    let Some(l) = lines.get(i) else { return Err(ins.err(format!("unterminated heredoc {tag}"))) };
                    i += 1;
                    let l2 = if strip { l.trim_start_matches('\t') } else { l };
                    if l2 == tag {
                        break;
                    }
                    body.push_str(l2);
                    body.push('\n');
                }
                ins.heredocs.push(Heredoc { name: tag, body, literal });
            }
        }
        if ins.rest.is_empty() && !(ins.name == "CMD") {
            return Err(ins.err("requires at least one argument"));
        }
        out.push(ins);
    }
    if out.is_empty() {
        return Err(Error::Invalid("the Dockerfile cannot be empty".into()));
    }
    Ok(out)
}

/// `(name, strip tabs, quoted)` of every `<<NAME` in a line.
fn heredoc_tags(s: &str) -> Vec<(String, bool, bool)> {
    let mut v = Vec::new();
    let b = s.as_bytes();
    let (mut i, mut q) = (0, 0u8);
    while i < b.len() {
        let c = b[i];
        if q != 0 {
            if c == q {
                q = 0;
            }
        } else if c == b'"' || c == b'\'' {
            q = c;
        } else if s[i..].starts_with("<<<") {
            i += 3;
            continue;
        } else if s[i..].starts_with("<<") && (i == 0 || !b[i - 1].is_ascii_alphanumeric() || b[i - 1].is_ascii_digit()) {
            let mut r = &s[i + 2..];
            let strip = r.starts_with('-');
            if strip {
                r = &r[1..];
            }
            let (lit, tag) = match r.chars().next() {
                Some(c @ ('"' | '\'')) => (true, r[1..].split(c).next().unwrap_or("").to_string()),
                _ => (false, r.chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect()),
            };
            if !tag.is_empty() && !tag.starts_with(|c: char| c.is_ascii_digit()) {
                i += 2 + strip as usize + tag.len() + if lit { 2 } else { 0 };
                v.push((tag, strip, lit));
                continue;
            }
        }
        i += s[i..].chars().next().map_or(1, char::len_utf8);
    }
    v
}

pub type Vars = BTreeMap<String, String>;

/// Expand `$X`, `${X}`, `${X:-d}`, `${X:+a}`, `${X:?m}` and the forms without
/// colon. Single quotes and backslashes protect, as in a shell.
pub fn expand(s: &str, vars: &Vars) -> Result<String> {
    let c: Vec<char> = s.chars().collect();
    let (mut o, mut i, mut single) = (String::new(), 0, false);
    while i < c.len() {
        match c[i] {
            '\'' => {
                single = !single;
                o.push('\'');
            }
            '\\' if !single && i + 1 < c.len() => {
                if c[i + 1] == '$' {
                    o.push('$');
                } else {
                    o.push('\\');
                    o.push(c[i + 1]);
                }
                i += 1;
            }
            '$' if !single => {
                let is_name = |x: char| x.is_ascii_alphanumeric() || x == '_';
                if c.get(i + 1) == Some(&'{') {
                    let mut depth = 1;
                    let mut j = i + 2;
                    while j < c.len() && depth > 0 {
                        match c[j] {
                            '{' => depth += 1,
                            '}' => depth -= 1,
                            _ => {}
                        }
                        j += 1;
                    }
                    if depth > 0 {
                        return Err(Error::Invalid(format!("unclosed ${{ in {s:?}")));
                    }
                    let inner: String = c[i + 2..j - 1].iter().collect();
                    let n = inner.find(|x| !is_name(x)).unwrap_or(inner.len());
                    let (name, op) = inner.split_at(n);
                    let val = vars.get(name);
                    let (colon, op2) = op.strip_prefix(':').map_or((false, op), |x| (true, x));
                    let set = val.is_some_and(|v| !colon || !v.is_empty());
                    let word = |x: &str| expand(x, vars);
                    match op2.chars().next() {
                        None if !colon => o.push_str(val.map_or("", |v| v)),
                        Some('-') => o.push_str(&if set { val.cloned().unwrap_or_default() } else { word(&op2[1..])? }),
                        Some('+') => o.push_str(&if set { word(&op2[1..])? } else { String::new() }),
                        Some('?') if set => o.push_str(val.map_or("", |v| v)),
                        Some('?') => return Err(Error::Invalid(format!("{name}: {}", if op2.len() > 1 { &op2[1..] } else { "not set" }))),
                        _ => return Err(Error::Invalid(format!("unsupported modifier in ${{{inner}}}"))),
                    }
                    i = j;
                    continue;
                }
                let n: String = c[i + 1..].iter().take_while(|x| is_name(**x)).collect();
                if n.is_empty() {
                    o.push('$');
                } else {
                    o.push_str(vars.get(&n).map_or("", |v| v));
                    i += n.chars().count();
                }
            }
            x => o.push(x),
        }
        i += 1;
    }
    Ok(o)
}

/// Split into words honouring quotes, which are removed.
pub fn words(s: &str) -> Vec<String> {
    let (mut out, mut cur, mut has, mut q) = (Vec::new(), String::new(), false, '\0');
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            c if q != '\0' && c == q => q = '\0',
            '\\' if q != '\'' => match it.next() {
                Some(n) if q == '"' && !matches!(n, '"' | '\\' | '$') => {
                    cur.push('\\');
                    cur.push(n);
                }
                Some(n) => {
                    cur.push(n);
                    has = true;
                }
                None => cur.push('\\'),
            },
            '"' | '\'' if q == '\0' => {
                q = c;
                has = true;
            }
            c if c.is_whitespace() && q == '\0' => {
                if has || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                    has = false;
                }
            }
            c => cur.push(c),
        }
    }
    if has || !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// `K=V K2="V 2"` pairs, or the old `K value with spaces`.
pub fn pairs(ins: &Instruction, vars: &Vars) -> Result<Vec<(String, String)>> {
    let r = expand(&ins.rest, vars).map_err(|e| ins.err(e))?;
    let first = r.split_whitespace().next().unwrap_or("");
    if !first.contains('=') {
        let (k, v) = r.split_once(char::is_whitespace).ok_or_else(|| ins.err("must have two arguments"))?;
        return Ok(vec![(k.into(), words(v).join(" "))]);
    }
    words(&r)
        .into_iter()
        .map(|w| {
            w.split_once('=')
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .filter(|(k, _)| !k.is_empty())
                .ok_or_else(|| ins.err(format!("can't find = in {w:?}. Must be of the form: name=value")))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn v(l: &[(&str, &str)]) -> Vars {
        l.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
    }
    #[test]
    fn parses_continuations_flags_and_heredocs() {
        let p = parse("# syntax=docker/dockerfile:1\n# c\nFROM --platform=linux/amd64 alpine:3 AS base\nRUN a && \\\n  # inner comment\n\n  b\nCOPY --from=base --chown=1:2 /a /b\nRUN <<EOF\necho hi\nx=$y\nEOF\nCOPY <<\"A\" <<-B /dst/\none\nA\n\ttwo\n\tB\nRUN cat <<<word\n").unwrap();
        assert_eq!(p[0].flag("platform"), Some("linux/amd64"));
        assert_eq!(p[1].rest, "a &&   b");
        assert_eq!((p[2].flag("chown"), p[2].rest.as_str()), (Some("1:2"), "/a /b"));
        assert_eq!(p[3].heredocs[0].body, "echo hi\nx=$y\n");
        assert_eq!(
            p[4].heredocs.iter().map(|h| (h.name.as_str(), h.body.as_str(), h.literal)).collect::<Vec<_>>(),
            [("A", "one\n", true), ("B", "two\n", false)]
        );
        assert!(p[5].heredocs.is_empty());
        assert_eq!(p[5].line, 18);
    }
    #[test]
    fn rejects_mistakes_with_a_line() {
        assert!(parse("FROM a\nRUNN x").unwrap_err().to_string().contains("line 2"));
        assert!(parse("FROM a\nRUN <<EOF\nx").unwrap_err().to_string().contains("unterminated"));
        assert!(parse("").is_err() && parse("FROM").is_err());
        let i = &parse("COPY --wat=1 a b").unwrap()[0];
        assert!(i.allow_flags(&["from"]).is_err());
    }
    #[test]
    fn expansion() {
        let e = v(&[("A", "1"), ("E", "")]);
        for (s, x) in [
            ("$A/${A}b", "1/1b"),
            ("${B:-d$A}", "d1"),
            ("${E:-d}", "d"),
            ("${E-d}", ""),
            ("${A:+y}", "y"),
            ("${B:+y}", ""),
            ("\\$A", "$A"),
            ("'$A'", "'$A'"),
            ("$", "$"),
            ("$A$A", "11"),
            ("ñ$A", "ñ1"),
        ] {
            assert_eq!(expand(s, &e).unwrap(), x, "{s}");
        }
        assert!(expand("${B:?needed}", &e).unwrap_err().to_string().contains("needed"));
        assert!(expand("${A", &e).is_err());
    }
    #[test]
    fn env_forms() {
        let i = |s: &str| parse(s).unwrap().remove(0);
        assert_eq!(
            pairs(&i("ENV A=1 B=\"x y\" C=a\\ b"), &v(&[])).unwrap(),
            [("A".into(), "1".into()), ("B".into(), "x y".into()), ("C".into(), "a b".into())]
        );
        assert_eq!(pairs(&i("ENV KEY some value"), &v(&[])).unwrap(), [("KEY".to_string(), "some value".to_string())]);
        assert!(pairs(&i("ENV A=1 B"), &v(&[])).is_err());
    }
    #[test]
    fn garbage_never_panics() {
        let mut seed = 7u64;
        let alphabet: Vec<char> = "FROMRUNCOPY <\\\"'$${}:-=#\n\t[]ñ€".chars().collect();
        for _ in 0..3000 {
            let s: String = (0..40)
                .map(|_| {
                    seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                    alphabet[(seed >> 33) as usize % alphabet.len()]
                })
                .collect();
            let _ = parse(&s);
            let _ = expand(&s, &Vars::new());
            let _ = words(&s);
            for i in parse(&format!("FROM a\nENV {s}")).unwrap_or_default() {
                let _ = pairs(&i, &Vars::new());
            }
        }
    }
}
