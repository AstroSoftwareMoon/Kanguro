//! Loading: files, `.env`, interpolation, `extends`, `include`, overrides and
//! profiles, ending in one normalized project.

use kanguro_image::{Error, Result};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

pub type Env = BTreeMap<String, String>;

pub struct LoadOptions {
    pub files: Vec<PathBuf>,
    pub project_dir: Option<PathBuf>,
    pub name: Option<String>,
    pub env_files: Vec<PathBuf>,
    pub profiles: Vec<String>,
    /// Services named on the command line are active whatever their profile.
    pub targets: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct Project {
    pub name: String,
    pub dir: PathBuf,
    pub files: Vec<PathBuf>,
    /// Active services, normalized.
    pub services: BTreeMap<String, Value>,
    /// Services left out by their profile.
    pub disabled: BTreeSet<String>,
    pub networks: BTreeMap<String, Value>,
    pub volumes: BTreeMap<String, Value>,
    pub configs: BTreeMap<String, Value>,
    pub secrets: BTreeMap<String, Value>,
    pub env: Env,
}

pub const DEFAULT_FILES: &[&str] = &["compose.yaml", "compose.yml", "docker-compose.yaml", "docker-compose.yml"];

/// Look for a Compose file here and in the parent folders.
pub fn find_files(start: &Path) -> Result<Vec<PathBuf>> {
    let mut d = Some(start);
    while let Some(x) = d {
        if let Some(f) = DEFAULT_FILES.iter().map(|n| x.join(n)).find(|p| p.is_file()) {
            let mut v = vec![f.clone()];
            let stem = f.file_stem().unwrap_or_default().to_string_lossy().into_owned();
            v.extend(["yaml", "yml"].iter().map(|e| x.join(format!("{stem}.override.{e}"))).find(|p| p.is_file()));
            return Ok(v);
        }
        d = x.parent();
    }
    Err(Error::NotFound(format!(
        "no configuration file provided: not found. Looked for {} in {} and its parents",
        DEFAULT_FILES.join(", "),
        start.display()
    )))
}

/// Parse a dotenv file.
pub fn parse_env(text: &str, base: &Env) -> Result<Env> {
    let mut out = Env::new();
    let mut it = text.lines().enumerate();
    while let Some((n, l)) = it.next() {
        let l = l.trim_start().trim_start_matches('\u{feff}');
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        let l = l.strip_prefix("export ").unwrap_or(l);
        let Some((k, v)) = l.split_once('=') else {
            // `NAME` alone: inherit.
            if let Some(v) = base.get(l.trim()) {
                out.insert(l.trim().into(), v.clone());
            }
            continue;
        };
        let k = k.trim();
        if k.is_empty() || k.contains(char::is_whitespace) {
            return Err(Error::Invalid(format!("line {}: unexpected character in variable name {k:?}", n + 1)));
        }
        let v = v.trim_start();
        let q = v.chars().next().filter(|c| matches!(c, '"' | '\''));
        let val = match q {
            Some(q) => {
                // Quoted values may span lines.
                let mut s = v[1..].to_string();
                loop {
                    if let Some(e) = closing(&s, q) {
                        s.truncate(e);
                        break;
                    }
                    match it.next() {
                        Some((_, x)) => {
                            s.push('\n');
                            s.push_str(x);
                        }
                        None => return Err(Error::Invalid(format!("line {}: unterminated quoted value for {k}", n + 1))),
                    }
                }
                if q == '\'' { s } else { s.replace("\\n", "\n").replace("\\\"", "\"").replace("\\\\", "\\") }
            }
            None => v.split(" #").next().unwrap_or("").trim_end().to_string(),
        };
        let val = if q == Some('\'') {
            val
        } else {
            let mut scope = base.clone();
            scope.extend(out.clone());
            interpolate(&val, &scope, &mut vec![])?
        };
        out.insert(k.into(), val);
    }
    Ok(out)
}
fn closing(s: &str, q: char) -> Option<usize> {
    let mut esc = false;
    for (i, c) in s.char_indices() {
        if esc {
            esc = false;
        } else if c == '\\' && q == '"' {
            esc = true;
        } else if c == q {
            return Some(i);
        }
    }
    None
}

/// Compose interpolation: `$X`, `${X}`, `:-`, `-`, `:?`, `?`, `:+`, `+`, `$$`.
pub fn interpolate(s: &str, env: &Env, missing: &mut Vec<String>) -> Result<String> {
    let c: Vec<char> = s.chars().collect();
    let (mut o, mut i) = (String::new(), 0);
    let name = |x: char| x.is_ascii_alphanumeric() || x == '_';
    while i < c.len() {
        if c[i] != '$' {
            o.push(c[i]);
            i += 1;
            continue;
        }
        match c.get(i + 1) {
            Some('$') => {
                o.push('$');
                i += 2;
            }
            Some('{') => {
                let (mut j, mut depth) = (i + 2, 1);
                while j < c.len() && depth > 0 {
                    match c[j] {
                        '{' => depth += 1,
                        '}' => depth -= 1,
                        _ => {}
                    }
                    j += 1;
                }
                let bad = || Error::Invalid(format!("invalid interpolation format in {s:?}. You may need to escape any $ with another $"));
                if depth > 0 {
                    return Err(bad());
                }
                let inner: String = c[i + 2..j - 1].iter().collect();
                let n = inner.find(|x| !name(x)).unwrap_or(inner.len());
                let (k, op) = inner.split_at(n);
                if k.is_empty() {
                    return Err(bad());
                }
                let v = env.get(k);
                let (colon, op) = op.strip_prefix(':').map_or((false, op), |x| (true, x));
                let set = v.is_some_and(|v| !colon || !v.is_empty());
                match op.chars().next() {
                    None if !colon => match v {
                        Some(v) => o.push_str(v),
                        None => missing.push(k.into()),
                    },
                    Some('-') => o.push_str(&if set { v.cloned().unwrap_or_default() } else { interpolate(&op[1..], env, missing)? }),
                    Some('+') => o.push_str(&if set { interpolate(&op[1..], env, missing)? } else { String::new() }),
                    Some('?') if set => o.push_str(v.map_or("", |v| v)),
                    Some('?') => {
                        return Err(Error::Invalid(format!(
                            "required variable {k} is missing a value: {}",
                            interpolate(&op[1..], env, missing)?
                        )));
                    }
                    _ => return Err(bad()),
                }
                i = j;
            }
            Some(x) if x.is_ascii_alphabetic() || *x == '_' => {
                let k: String = c[i + 1..].iter().take_while(|x| name(**x)).collect();
                match env.get(&k) {
                    Some(v) => o.push_str(v),
                    None => missing.push(k.clone()),
                }
                i += 1 + k.len();
            }
            _ => {
                o.push('$');
                i += 1;
            }
        }
    }
    Ok(o)
}

fn walk(v: &mut Value, env: &Env, missing: &mut Vec<String>, at: &str) -> Result<()> {
    match v {
        Value::String(s) if s.contains('$') => {
            let new = interpolate(s, env, missing).map_err(|e| e.ctx(at))?;
            // Interpolated scalars keep YAML typing ("${PORT}" may be a number).
            *v = match new.as_str() {
                "true" => json!(true),
                "false" => json!(false),
                n if n.parse::<i64>().is_ok_and(|x| x.to_string() == n) => json!(n.parse::<i64>().unwrap_or(0)),
                _ => json!(new),
            };
        }
        Value::Array(a) => {
            for (i, x) in a.iter_mut().enumerate() {
                walk(x, env, missing, &format!("{at}[{i}]"))?;
            }
        }
        Value::Object(m) => {
            for (k, x) in m.iter_mut() {
                walk(x, env, missing, &format!("{at}.{k}"))?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// YAML to JSON, applying `<<` merges and Compose's `!reset` / `!override`.
fn yaml(text: &str, file: &Path) -> Result<Value> {
    use serde_yaml_ng::Value as Y;
    let mut y: Y = serde_yaml_ng::from_str(text).map_err(|e| Error::Invalid(format!("{}: {e}", file.display())))?;
    y.apply_merge().map_err(|e| Error::Invalid(format!("{}: {e}", file.display())))?;
    fn conv(y: Y) -> Result<Value> {
        Ok(match y {
            Y::Null => Value::Null,
            Y::Bool(b) => b.into(),
            Y::Number(n) => match (n.as_i64(), n.as_u64(), n.as_f64()) {
                (Some(i), ..) => i.into(),
                (_, Some(u), _) => u.into(),
                (_, _, f) => json!(f),
            },
            Y::String(s) => s.into(),
            Y::Sequence(s) => Value::Array(s.into_iter().map(conv).collect::<Result<_>>()?),
            Y::Mapping(m) => {
                let mut o = Map::new();
                for (k, v) in m {
                    let k = match k {
                        Y::String(s) => s,
                        Y::Number(n) => n.to_string(),
                        Y::Bool(b) => b.to_string(),
                        k => return Err(Error::Invalid(format!("unsupported key {k:?}"))),
                    };
                    o.insert(k, conv(v)?);
                }
                Value::Object(o)
            }
            Y::Tagged(t) if t.tag == "reset" => json!({"__reset": true}),
            Y::Tagged(t) if t.tag == "override" => json!({"__override": conv(t.value)?}),
            Y::Tagged(t) => conv(t.value)?,
        })
    }
    conv(y).map_err(|e| e.ctx(file.display()))
}

/// Mappings written as `[K=V]` lists become objects, so they merge by key.
const KEYED: &[&str] = &["environment", "labels", "annotations", "sysctls", "extra_hosts", "args", "driver_opts", "additional_contexts"];
/// Lists where the overriding file adds to the original.
const APPENDED: &[&str] = &[
    "ports",
    "expose",
    "dns",
    "dns_search",
    "env_file",
    "cap_add",
    "cap_drop",
    "security_opt",
    "devices",
    "tmpfs",
    "group_add",
    "profiles",
    "configs",
    "secrets",
    "volumes",
    "external_links",
    "links",
    "volumes_from",
    "device_cgroup_rules",
];

fn keyed(v: &mut Value, sep: &[char]) {
    if let Value::Array(a) = v {
        let mut m = Map::new();
        for x in a.iter() {
            let s = scalar(x);
            match s.split_once(sep) {
                Some((k, v)) => m.insert(k.to_string(), v.into()),
                None => m.insert(s, Value::Null),
            };
        }
        *v = Value::Object(m);
    }
}
pub fn scalar(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        v => v.to_string(),
    }
}
/// `x` or `[x, y]` to a list of strings.
pub fn strings(v: &Value) -> Vec<String> {
    match v {
        Value::Null => vec![],
        Value::Array(a) => a.iter().map(scalar).collect(),
        v => vec![scalar(v)],
    }
}

/// Same shape for every way of writing a service, before merging.
fn canonical(s: &mut Value) {
    let Some(m) = s.as_object_mut() else { return };
    for (k, v) in m.iter_mut() {
        if KEYED.contains(&k.as_str()) {
            keyed(v, if k == "extra_hosts" { &['=', ':'] } else { &['='] });
        }
    }
    if let Some(b) = m.get_mut("build") {
        if b.is_string() {
            *b = json!({"context": b});
        }
        if let Some(o) = b.as_object_mut() {
            for k in ["args", "labels", "extra_hosts", "additional_contexts"] {
                if let Some(x) = o.get_mut(k) {
                    keyed(x, if k == "extra_hosts" { &['=', ':'] } else { &['='] });
                }
            }
        }
    }
    for k in ["networks", "depends_on"] {
        if let Some(Value::Array(a)) = m.get(k) {
            let o: Map<String, Value> = a
                .iter()
                .map(|x| (scalar(x), if k == "networks" { Value::Null } else { json!({"condition": "service_started", "required": true}) }))
                .collect();
            m.insert(k.into(), Value::Object(o));
        }
    }
    if let Some(l) = m.get_mut("logging").and_then(|l| l.as_object_mut()) {
        l.entry("driver").or_insert(json!("json-file"));
    }
}

/// Identity of a list entry: later files replace entries with the same one.
fn identity(key: &str, v: &Value) -> Option<String> {
    match key {
        "volumes" => match v {
            Value::String(s) => crate::service::split_volume(s).map(|(_, t, _)| t),
            v => v["target"].as_str().map(str::to_string),
        },
        "devices" => v.as_str().map(|s| s.split(':').nth(1).unwrap_or(s).to_string()),
        "configs" | "secrets" => Some(v["target"].as_str().or(v["source"].as_str()).map(str::to_string).unwrap_or_else(|| scalar(v))),
        _ => Some(v.to_string()),
    }
}

pub fn merge(base: &mut Value, over: Value, key: &str) {
    if over.get("__reset").is_some() {
        *base = Value::Null;
        return;
    }
    if let Some(v) = over.get("__override") {
        *base = v.clone();
        return;
    }
    match (base, over) {
        (Value::Object(b), Value::Object(o)) => {
            for (k, v) in o {
                match b.get_mut(&k) {
                    Some(x) => merge(x, v, &k),
                    None => {
                        let mut x = Value::Null;
                        merge(&mut x, v, &k);
                        b.insert(k, x);
                    }
                }
            }
            b.retain(|_, v| {
                !v.is_null() || KEYED.contains(&key) || matches!(key, "networks" | "volumes" | "services" | "configs" | "secrets")
            });
        }
        (Value::Array(b), Value::Array(o)) if APPENDED.contains(&key) => {
            for v in o {
                let id = identity(key, &v);
                match b.iter_mut().find(|x| identity(key, x) == id) {
                    Some(x) => *x = v,
                    None => b.push(v),
                }
            }
        }
        (b, o) => *b = strip_markers(o),
    }
}
fn strip_markers(v: Value) -> Value {
    match v {
        Value::Object(m) if m.contains_key("__reset") => Value::Null,
        Value::Object(mut m) if m.contains_key("__override") => m.remove("__override").unwrap_or_default(),
        Value::Object(m) => Value::Object(m.into_iter().map(|(k, v)| (k, strip_markers(v))).collect()),
        v => v,
    }
}

struct Loader {
    env: Env,
    missing: Vec<String>,
}
impl Loader {
    /// One file, interpolated and with relative paths made absolute.
    fn file(&mut self, f: &Path, dir: &Path, depth: usize) -> Result<Value> {
        if depth > 20 {
            return Err(Error::Invalid(format!("{}: include or extends cycle", f.display())));
        }
        let text = if f == Path::new("-") {
            std::io::read_to_string(std::io::stdin())?
        } else {
            fs::read_to_string(f).map_err(|e| Error::NotFound(format!("open {}: {e}", f.display())))?
        };
        let mut v = yaml(&text, f)?;
        if v.is_null() {
            return Err(Error::Invalid(format!("{}: empty compose file", f.display())));
        }
        if !v.is_object() {
            return Err(Error::Invalid(format!("{}: top-level object must be a mapping", f.display())));
        }
        walk(&mut v, &self.env, &mut self.missing, "")?;
        for s in v["services"].as_object_mut().into_iter().flatten().map(|(_, s)| s) {
            canonical(s);
            absolute(s, dir);
        }
        for k in ["configs", "secrets"] {
            for (_, c) in v[k].as_object_mut().into_iter().flatten() {
                if let Some(p) = c.get_mut("file") {
                    *p = json!(join(dir, &scalar(p)));
                }
            }
        }
        // `include` first, so this file can refer to and override what it brings.
        let mut base = json!({});
        if let Some(inc) = v.as_object_mut().and_then(|o| o.remove("include")) {
            for i in inc.as_array().cloned().unwrap_or_default() {
                let paths = if i.is_object() { strings(&i["path"]) } else { strings(&i) };
                let first = join(dir, paths.first().ok_or_else(|| Error::Invalid("include needs a path".into()))?);
                let idir = i["project_directory"]
                    .as_str()
                    .map(|d| PathBuf::from(join(dir, d)))
                    .unwrap_or_else(|| Path::new(&first).parent().unwrap_or(dir).to_path_buf());
                let outer = self.env.clone();
                let mut own = Env::new();
                let files = if i["env_file"].is_null() {
                    vec![idir.join(".env").display().to_string()]
                } else {
                    strings(&i["env_file"]).iter().map(|e| join(dir, e)).collect()
                };
                for e in files {
                    if let Ok(t) = fs::read_to_string(&e) {
                        own.extend(parse_env(&t, &outer)?);
                    }
                }
                // The including project's variables win.
                own.extend(outer.clone());
                self.env = own;
                let mut part = json!({});
                for p in &paths {
                    let x = self.file(Path::new(&join(dir, p)), &idir, depth + 1)?;
                    merge(&mut part, x, "");
                }
                self.env = outer;
                for k in ["services", "networks", "volumes", "configs", "secrets"] {
                    for n in part[k].as_object().into_iter().flatten().map(|x| x.0) {
                        if base[k].get(n).is_some_and(|b| b != &part[k][n]) {
                            return Err(Error::Conflict(format!(
                                "imported compose file {first} defines conflicting {} {n}",
                                k.trim_end_matches('s')
                            )));
                        }
                    }
                }
                merge(&mut base, part, "");
            }
        }
        let names: Vec<String> = v["services"].as_object().into_iter().flatten().map(|x| x.0.clone()).collect();
        for n in names {
            let s = self.extend(&v, &n, f, dir, depth, &mut vec![])?;
            v["services"][&n] = s;
        }
        merge(&mut base, v, "");
        Ok(base)
    }

    fn extend(&mut self, doc: &Value, name: &str, f: &Path, dir: &Path, depth: usize, seen: &mut Vec<String>) -> Result<Value> {
        let mut s = doc["services"]
            .get(name)
            .cloned()
            .ok_or_else(|| Error::Invalid(format!("cannot extend service {name:?} in {}: service not found", f.display())))?;
        let Some(e) = s.as_object_mut().and_then(|o| o.remove("extends")) else { return Ok(s) };
        let from = if e.is_string() { scalar(&e) } else { scalar(&e["service"]) };
        let id = format!("{}#{from}", e["file"]);
        if seen.contains(&id) || seen.len() > 20 {
            return Err(Error::Invalid(format!("circular reference with extends in service {name}")));
        }
        seen.push(id);
        let mut base = match e["file"].as_str() {
            Some(file) => {
                let p = PathBuf::from(join(dir, file));
                let d = p.parent().unwrap_or(dir).to_path_buf();
                let other = self.file(&p, &d, depth + 1)?;
                self.extend(&other, &from, &p, &d, depth + 1, seen)?
            }
            None => self.extend(doc, &from, f, dir, depth, seen)?,
        };
        merge(&mut base, s, "");
        Ok(base)
    }
}

fn join(dir: &Path, p: &str) -> String {
    let p2 = match p.strip_prefix("~/") {
        Some(r) => PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(r),
        None => dir.join(p),
    };
    kanguro_image::fsutil::clean_abs(p2).display().to_string()
}
fn absolute(s: &mut Value, dir: &Path) {
    for v in s["volumes"].as_array_mut().into_iter().flatten() {
        match v {
            Value::String(x) => {
                if let Some((src, dst, opt)) = crate::service::split_volume(x)
                    && (src.starts_with('.') || src.starts_with("~/"))
                {
                    *x = format!("{}:{dst}{}", join(dir, &src), if opt.is_empty() { String::new() } else { format!(":{opt}") });
                }
            }
            v => {
                if v["type"] == "bind"
                    && let Some(p) = v["source"].as_str().map(|p| join(dir, p))
                {
                    v["source"] = json!(p);
                }
            }
        }
    }
    if let Some(b) = s.get_mut("build").and_then(|b| b.as_object_mut()) {
        let c = b.get("context").map(scalar).unwrap_or_else(|| ".".into());
        if !c.contains("://") {
            b.insert("context".into(), json!(join(dir, &c)));
        }
    }
    if let Some(e) = s.as_object_mut().and_then(|o| o.get_mut("env_file")) {
        let l = match e.take() {
            Value::Array(a) => a,
            v => vec![v],
        };
        *e = l
            .into_iter()
            .map(|x| match x {
                Value::Object(mut o) => {
                    let p = o.get("path").map(scalar).unwrap_or_default();
                    o.insert("path".into(), json!(join(dir, &p)));
                    Value::Object(o)
                }
                x => json!({"path": join(dir, &scalar(&x)), "required": true}),
            })
            .collect();
    }
    for w in s["develop"]["watch"].as_array_mut().into_iter().flatten() {
        if let Some(p) = w["path"].as_str().map(|p| join(dir, p)) {
            w["path"] = json!(p);
        }
    }
    // Reading a missing key through IndexMut leaves nulls behind.
    if let Some(o) = s.as_object_mut() {
        if o.get("develop").is_some_and(|d| d.as_object().is_none_or(|d| d.values().all(Value::is_null))) {
            o.remove("develop");
        }
        if o.get("volumes").is_some_and(Value::is_null) {
            o.remove("volumes");
        }
    }
}

pub fn normalize_name(n: &str) -> String {
    n.to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect::<String>()
        .trim_start_matches(['_', '-'])
        .to_string()
}

pub fn load(o: &LoadOptions, warn: &mut Vec<String>) -> Result<Project> {
    let cwd = std::env::current_dir()?;
    let mut env: Env = std::env::vars().collect();
    let files = if !o.files.is_empty() {
        o.files.clone()
    } else if let Some(f) = env.get("COMPOSE_FILE") {
        f.split(env.get("COMPOSE_PATH_SEPARATOR").map_or(":", |s| s)).map(PathBuf::from).collect()
    } else {
        find_files(o.project_dir.as_deref().unwrap_or(&cwd))?
    };
    let files: Vec<PathBuf> =
        files.into_iter().map(|f| if f == Path::new("-") { f } else { kanguro_image::fsutil::clean_abs(cwd.join(f)) }).collect();
    let dir = match &o.project_dir {
        Some(d) => kanguro_image::fsutil::clean_abs(cwd.join(d)),
        None => files.first().filter(|f| *f != Path::new("-")).and_then(|f| f.parent()).map(Path::to_path_buf).unwrap_or(cwd),
    };
    // The real environment wins over .env.
    let mut dot = Env::new();
    let envs = if o.env_files.is_empty() { vec![dir.join(".env")] } else { o.env_files.clone() };
    for f in &envs {
        match fs::read_to_string(f) {
            Ok(t) => dot.extend(parse_env(&t, &env).map_err(|e| e.ctx(f.display()))?),
            Err(_) if o.env_files.is_empty() => {}
            Err(e) => return Err(Error::NotFound(format!("couldn't find env file {}: {e}", f.display()))),
        }
    }
    for (k, v) in dot {
        env.entry(k).or_insert(v);
    }
    let mut l = Loader { env, missing: vec![] };
    // The name is needed for interpolation, and the file may define it.
    let pick = |n: Option<String>| n.map(|n| normalize_name(&n)).filter(|n| !n.is_empty());
    let early = pick(o.name.clone().or_else(|| l.env.get("COMPOSE_PROJECT_NAME").cloned()));
    let from_dir = pick(dir.file_name().map(|n| n.to_string_lossy().into_owned())).unwrap_or_else(|| "default".into());
    l.env.insert("COMPOSE_PROJECT_NAME".into(), early.clone().unwrap_or_else(|| from_dir.clone()));
    let mut doc = json!({});
    for f in &files {
        let d = dir.clone();
        let part = l.file(f, &d, 0)?;
        merge(&mut doc, part, "");
    }
    let name = early.or_else(|| pick(doc["name"].as_str().map(str::to_string))).unwrap_or(from_dir);
    let mut miss = std::mem::take(&mut l.missing);
    miss.sort();
    miss.dedup();
    warn.extend(
        miss.iter()
            .filter(|m| *m != "COMPOSE_PROJECT_NAME")
            .map(|m| format!("The {m:?} variable is not set. Defaulting to a blank string.")),
    );

    let map = |k: &str| -> Result<BTreeMap<String, Value>> {
        match &doc[k] {
            Value::Null => Ok(BTreeMap::new()),
            Value::Object(o) => Ok(o.iter().map(|(a, b)| (a.clone(), b.clone())).collect()),
            _ => Err(Error::Invalid(format!("{k} must be a mapping"))),
        }
    };
    for k in doc.as_object().into_iter().flatten().map(|x| x.0) {
        if !matches!(k.as_str(), "version" | "name" | "services" | "networks" | "volumes" | "configs" | "secrets" | "include" | "models")
            && !k.starts_with("x-")
        {
            return Err(Error::Invalid(format!("additional properties {k:?} not allowed")));
        }
    }
    let all = map("services")?;
    if all.is_empty() {
        return Err(Error::Invalid("no service selected: the file defines no services".into()));
    }
    let mut profiles: BTreeSet<String> = o.profiles.iter().cloned().collect();
    profiles.extend(l.env.get("COMPOSE_PROFILES").into_iter().flat_map(|p| p.split(',').map(str::to_string)).filter(|p| !p.is_empty()));
    let mut active: BTreeMap<String, Value> = BTreeMap::new();
    let mut disabled = BTreeSet::new();
    for (n, s) in &all {
        let p = strings(&s["profiles"]);
        if p.is_empty() || profiles.contains("*") || p.iter().any(|x| profiles.contains(x)) || o.targets.contains(n) {
            active.insert(n.clone(), s.clone());
        } else {
            disabled.insert(n.clone());
        }
    }
    for (n, s) in &mut active {
        if !s.is_object() {
            return Err(Error::Invalid(format!("services.{n} must be a mapping")));
        }
        crate::service::validate(n, s, warn)?;
        env_files(n, s, &l.env)?;
    }
    let p = Project {
        name,
        dir,
        files,
        services: active,
        disabled,
        networks: map("networks")?,
        volumes: map("volumes")?,
        configs: map("configs")?,
        secrets: map("secrets")?,
        env: l.env,
    };
    p.check()?;
    Ok(p)
}

/// Fold `env_file` into `environment` and resolve inherited variables.
fn env_files(n: &str, s: &mut Value, env: &Env) -> Result<()> {
    let mut out = Env::new();
    for f in s["env_file"].as_array().cloned().unwrap_or_default() {
        let p = scalar(&f["path"]);
        match fs::read_to_string(&p) {
            Ok(t) => {
                if f["format"] == "raw" {
                    out.extend(
                        t.lines()
                            .filter(|l| !l.is_empty() && !l.starts_with('#'))
                            .filter_map(|l| l.split_once('='))
                            .map(|(a, b)| (a.to_string(), b.to_string())),
                    );
                } else {
                    out.extend(parse_env(&t, env).map_err(|e| e.ctx(format!("service {n}: {p}")))?);
                }
            }
            Err(_) if f["required"] == false => {}
            Err(e) => return Err(Error::NotFound(format!("service {n}: env file {p} not found: {e}"))),
        }
    }
    for (k, v) in s["environment"].as_object().cloned().unwrap_or_default() {
        match v {
            Value::Null => match env.get(&k) {
                Some(x) => drop(out.insert(k, x.clone())),
                None => drop(out.remove(&k)),
            },
            v => drop(out.insert(k, scalar(&v))),
        }
    }
    if let Some(o) = s.as_object_mut() {
        o.remove("env_file");
        o.remove("environment");
        if !out.is_empty() {
            o.insert("environment".into(), json!(out));
        }
    }
    Ok(())
}

impl Project {
    fn check(&self) -> Result<()> {
        for (n, s) in &self.services {
            for d in s["depends_on"].as_object().into_iter().flatten() {
                if !self.services.contains_key(d.0) && d.1["required"] != false {
                    return Err(Error::Invalid(if self.disabled.contains(d.0) {
                        format!("service {n} depends on {}, which is not enabled by the active profiles", d.0)
                    } else {
                        format!("service {n} depends on undefined service {}", d.0)
                    }));
                }
            }
            for k in s["networks"].as_object().into_iter().flatten().map(|x| x.0) {
                if k != "default" && !self.networks.contains_key(k) {
                    return Err(Error::Invalid(format!("service {n:?} refers to undefined network {k}")));
                }
            }
            for v in s["volumes"].as_array().into_iter().flatten() {
                let src = match v {
                    Value::String(x) => crate::service::split_volume(x).map(|v| v.0).filter(|s| !s.is_empty() && !s.starts_with('/')),
                    v if v["type"] == "volume" => v["source"].as_str().map(str::to_string),
                    _ => None,
                };
                if let Some(x) = src.filter(|x| !self.volumes.contains_key(x)) {
                    return Err(Error::Invalid(format!(
                        "service {n:?} refers to undefined volume {x}: declare it under the top-level volumes:"
                    )));
                }
            }
            for k in ["configs", "secrets"] {
                let have = if k == "configs" { &self.configs } else { &self.secrets };
                for v in s[k].as_array().into_iter().flatten() {
                    let x = if v.is_object() { scalar(&v["source"]) } else { scalar(v) };
                    if !have.contains_key(&x) {
                        return Err(Error::Invalid(format!("service {n:?} refers to undefined {} {x}", k.trim_end_matches('s'))));
                    }
                }
            }
        }
        self.order(&self.services.keys().cloned().collect::<Vec<_>>(), true).map(|_| ())
    }

    pub fn deps(&self, n: &str) -> Vec<(String, String)> {
        let s = &self.services[n];
        let mut v: Vec<(String, String)> = s["depends_on"]
            .as_object()
            .into_iter()
            .flatten()
            .filter(|d| self.services.contains_key(d.0))
            .map(|(k, d)| (k.clone(), d["condition"].as_str().unwrap_or("service_started").to_string()))
            .collect();
        for k in ["network_mode", "ipc", "pid"] {
            v.extend(s[k].as_str().and_then(|m| m.strip_prefix("service:")).map(|m| (m.to_string(), "service_started".to_string())));
        }
        v.extend(strings(&s["links"]).iter().map(|l| (l.split(':').next().unwrap_or(l).to_string(), "service_started".to_string())));
        v.extend(
            strings(&s["volumes_from"])
                .iter()
                .filter(|l| !l.starts_with("container:"))
                .map(|l| (l.split(':').next().unwrap_or(l).to_string(), "service_started".to_string())),
        );
        v.retain(|(d, _)| self.services.contains_key(d));
        v.dedup_by(|a, b| a.0 == b.0);
        v
    }

    /// Dependencies first. With `deep`, what the targets need is included.
    pub fn order(&self, targets: &[String], deep: bool) -> Result<Vec<String>> {
        fn visit(p: &Project, n: &str, deep: bool, only: &[String], out: &mut Vec<String>, stack: &mut Vec<String>) -> Result<()> {
            if out.iter().any(|x| x == n) {
                return Ok(());
            }
            if stack.iter().any(|x| x == n) {
                return Err(Error::Invalid(format!("dependency cycle detected: {} -> {n}", stack.join(" -> "))));
            }
            stack.push(n.into());
            for (d, _) in p.deps(n) {
                if deep || only.contains(&d) {
                    visit(p, &d, deep, only, out, stack)?;
                }
            }
            stack.pop();
            out.push(n.into());
            Ok(())
        }
        let mut out = Vec::new();
        for t in targets {
            if !self.services.contains_key(t) {
                return Err(Error::NotFound(format!("no such service: {t}")));
            }
            visit(self, t, deep, targets, &mut out, &mut vec![])?;
        }
        Ok(out)
    }

    /// `config`: the resolved model.
    pub fn to_value(&self) -> Value {
        let mut v = json!({"name": self.name, "services": self.services});
        for (k, m) in [("networks", &self.networks), ("volumes", &self.volumes), ("configs", &self.configs), ("secrets", &self.secrets)] {
            if !m.is_empty() {
                v[k] = json!(m);
            }
        }
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn env(l: &[(&str, &str)]) -> Env {
        l.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
    }
    fn project(files: &[(&str, &str)], opts: impl FnOnce(&mut LoadOptions)) -> Result<Project> {
        let t = tempfile::tempdir().unwrap();
        for (n, c) in files {
            let p = t.path().join(n);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, c).unwrap();
        }
        let main: Vec<PathBuf> = files.iter().filter(|f| f.0.starts_with("compose")).map(|f| t.path().join(f.0)).collect();
        let mut o =
            LoadOptions { files: main, project_dir: None, name: Some("p".into()), env_files: vec![], profiles: vec![], targets: vec![] };
        opts(&mut o);
        load(&o, &mut vec![])
    }
    #[test]
    fn interpolation_rules() {
        let e = env(&[("A", "1"), ("E", "")]);
        for (s, x) in [
            ("$A-${A}", "1-1"),
            ("${N:-d}", "d"),
            ("${E:-d}${E-d}", "d"),
            ("$$A", "$A"),
            ("${A:+y}${N:+n}", "y"),
            ("${N:-${A}}", "1"),
            ("a$", "a$"),
            ("$1", "$1"),
        ] {
            assert_eq!(interpolate(s, &e, &mut vec![]).unwrap(), x, "{s}");
        }
        assert!(interpolate("${N:?no}", &e, &mut vec![]).is_err() && interpolate("${", &e, &mut vec![]).is_err());
        let mut m = vec![];
        interpolate("$NOPE", &e, &mut m).unwrap();
        assert_eq!(m, ["NOPE"]);
    }
    #[test]
    fn dotenv() {
        let e = parse_env("# c\nA=1\nexport B = x y # z\nC=\"q \\\"w\\\"\\n$A\"\nD='$A'\nE=\"multi\nline\"\nF=\n", &Env::new()).unwrap();
        assert_eq!(
            (e["A"].as_str(), e["B"].as_str(), e["D"].as_str(), e["E"].as_str(), e["F"].as_str()),
            ("1", "x y", "$A", "multi\nline", "")
        );
        assert_eq!(e["C"], "q \"w\"\n1");
        assert!(parse_env("A=\"open", &Env::new()).is_err());
    }
    #[test]
    fn overrides_extends_include_and_profiles() {
        let p = project(
            &[
                ("compose.yaml", "include: [other/inc.yaml]\nx-base: &b\n  image: base\n  labels: [a=1]\nservices:\n  web:\n    <<: *b\n    extends: {file: common.yaml, service: app}\n    environment: [X=1, Y=2]\n    ports: ['80:80']\n    volumes: ['./d:/d', 'v:/v']\n    depends_on: [db]\n  debug: {image: d, profiles: [dev]}\nvolumes: {v: }\n"),
                ("compose.over.yaml", "services:\n  web:\n    environment: {Y: 3}\n    ports: ['81:81']\n    volumes: ['/abs:/d']\n    command: !reset null\n"),
                ("common.yaml", "services:\n  app: {command: run, cap_add: [NET_ADMIN], env_file: e.env}\n"),
                ("e.env", "FROMFILE=yes\nX=0\n"),
                ("other/inc.yaml", "services:\n  db: {image: 'db:${TAG:-1}', volumes: ['./data:/data']}\n"),
                ("other/.env", "TAG=7\n"),
            ],
            |_| {},
        )
        .unwrap();
        let w = &p.services["web"];
        assert_eq!(w["environment"], json!({"FROMFILE": "yes", "X": "1", "Y": "3"}));
        assert_eq!(w["ports"], json!(["80:80", "81:81"]));
        assert_eq!(w["volumes"][0], "/abs:/d");
        assert_eq!((w["image"].as_str(), w["cap_add"][0].as_str(), w["command"].is_null()), (Some("base"), Some("NET_ADMIN"), true));
        assert_eq!(p.services["db"]["image"], "db:7");
        assert!(p.services["db"]["volumes"][0].as_str().unwrap().ends_with("/other/data:/data"));
        assert!(p.disabled.contains("debug"));
        assert_eq!(p.order(&["web".into()], true).unwrap(), ["db", "web"]);
    }
    #[test]
    fn mistakes() {
        let e = |s: &str| project(&[("compose.yaml", s)], |_| {}).err().map(|e| e.to_string()).unwrap_or_default();
        assert!(e("services: {a: {image: x, depends_on: [b]}, b: {image: x, depends_on: [a]}}").contains("cycle"));
        assert!(e("services: {a: {image: x, depends_on: [z]}}").contains("undefined service z"));
        assert!(e("services: {a: {image: x, volumes: ['v:/v']}}").contains("undefined volume"));
        assert!(e("services: {a: {image: x, networks: [n]}}").contains("undefined network"));
        assert!(e("servicios: {}").contains("not allowed"));
        assert!(e("services: {a: {imagen: x}}").contains("imagen"));
        assert!(e("services: {a: {ports: ['1:1']}}").contains("image"));
    }
}
