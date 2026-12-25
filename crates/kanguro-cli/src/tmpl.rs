//! The useful subset of Go templates for `--format`: fields, `json`, `range`,
//! `if`/`else`, `index`, `join`, `len`, `upper`, `lower`, `println` and pipes.

use serde_json::Value;

#[derive(Debug, Clone)]
enum Node {
    Text(String),
    Expr(String),
    Range(String, Vec<Node>, Vec<Node>),
    If(String, Vec<Node>, Vec<Node>),
}

pub fn render(tpl: &str, v: &Value) -> Result<String, String> {
    let tpl = tpl.replace("\\t", "\t").replace("\\n", "\n");
    let toks = lex(&tpl)?;
    let mut i = 0;
    let (nodes, end) = parse(&toks, &mut i)?;
    if !end.is_empty() {
        return Err(format!("unexpected {{{{{end}}}}} in --format"));
    }
    let mut o = String::new();
    eval(&nodes, v, v, &mut o)?;
    Ok(o)
}

enum Tok {
    Text(String),
    Act(String),
}
fn lex(s: &str) -> Result<Vec<Tok>, String> {
    let (mut out, mut rest) = (Vec::new(), s.to_string());
    while let Some(a) = rest.find("{{") {
        let b = rest[a..].find("}}").ok_or("unclosed {{ in --format")? + a;
        let mut text = rest[..a].to_string();
        let mut act = rest[a + 2..b].to_string();
        let mut after = rest[b + 2..].to_string();
        if let Some(x) = act.strip_prefix("- ") {
            text = text.trim_end().into();
            act = x.into();
        }
        if let Some(x) = act.strip_suffix(" -") {
            after = after.trim_start().into();
            act = x.into();
        }
        if !text.is_empty() {
            out.push(Tok::Text(text));
        }
        out.push(Tok::Act(act.trim().to_string()));
        rest = after;
    }
    if !rest.is_empty() {
        out.push(Tok::Text(rest));
    }
    Ok(out)
}
fn parse(t: &[Tok], i: &mut usize) -> Result<(Vec<Node>, String), String> {
    let mut out = Vec::new();
    while *i < t.len() {
        *i += 1;
        match &t[*i - 1] {
            Tok::Text(s) => out.push(Node::Text(s.clone())),
            Tok::Act(a) if a == "end" || a == "else" => return Ok((out, a.clone())),
            Tok::Act(a) => {
                let (w, rest) = a.split_once(' ').unwrap_or((a, ""));
                if w == "range" || w == "if" {
                    let (body, end) = parse(t, i)?;
                    let other = if end == "else" { parse(t, i)?.0 } else { vec![] };
                    let e = rest.rsplit(":=").next().unwrap_or(rest).trim().to_string();
                    out.push(if w == "if" { Node::If(e, body, other) } else { Node::Range(e, body, other) });
                } else {
                    out.push(Node::Expr(a.clone()));
                }
            }
        }
    }
    Ok((out, String::new()))
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}
pub fn show(v: &Value) -> String {
    match v {
        Value::Null => "<no value>".into(),
        Value::String(s) => s.clone(),
        Value::Array(a) => format!("[{}]", a.iter().map(show).collect::<Vec<_>>().join(" ")),
        Value::Object(o) => format!("map[{}]", o.iter().map(|(k, v)| format!("{k}:{}", show(v))).collect::<Vec<_>>().join(" ")),
        v => v.to_string(),
    }
}
fn eval(n: &[Node], dot: &Value, root: &Value, o: &mut String) -> Result<(), String> {
    for x in n {
        match x {
            Node::Text(s) => o.push_str(s),
            Node::Expr(e) => o.push_str(&show(&expr(e, dot, root)?)),
            Node::If(e, a, b) => eval(if truthy(&expr(e, dot, root)?) { a } else { b }, dot, root, o)?,
            Node::Range(e, a, b) => {
                let v = expr(e, dot, root)?;
                let items: Vec<Value> = match v {
                    Value::Array(a) => a,
                    Value::Object(m) => m.into_iter().map(|(_, v)| v).collect(),
                    _ => vec![],
                };
                if items.is_empty() {
                    eval(b, dot, root, o)?;
                }
                for i in &items {
                    eval(a, i, root, o)?;
                }
            }
        }
    }
    Ok(())
}
fn words(s: &str) -> Vec<String> {
    let (mut out, mut cur, mut q) = (Vec::new(), String::new(), false);
    for c in s.chars() {
        match c {
            '"' => {
                q = !q;
                cur.push(c);
            }
            c if c.is_whitespace() && !q => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}
fn expr(e: &str, dot: &Value, root: &Value) -> Result<Value, String> {
    let mut val: Option<Value> = None;
    for stage in e.split('|') {
        let w = words(stage);
        let mut args: Vec<Value> = Vec::new();
        for a in &w {
            args.push(if let Some(s) = a.strip_prefix('"') {
                Value::String(s.trim_end_matches('"').into())
            } else if let Some(p) = a.strip_prefix("$.").or(if a == "$" { Some("") } else { None }) {
                path(root, p)
            } else if let Some(p) = a.strip_prefix('.') {
                path(dot, p)
            } else if let Ok(n) = a.parse::<i64>() {
                n.into()
            } else {
                Value::String(a.clone())
            });
        }
        let is_fn = w.first().is_some_and(|f| !f.starts_with(['.', '"', '$']) && f.parse::<i64>().is_err());
        if !is_fn {
            val = args.into_iter().next();
            continue;
        }
        let f = w[0].clone();
        let mut a: Vec<Value> = args.drain(1..).collect();
        a.extend(val.take());
        let s = |i: usize| a.get(i).map(show).unwrap_or_default();
        val = Some(match f.as_str() {
            "json" => serde_json::to_string(a.first().unwrap_or(&Value::Null)).unwrap_or_default().into(),
            "upper" => s(0).to_uppercase().into(),
            "lower" => s(0).to_lowercase().into(),
            "title" => {
                let x = s(0);
                let mut c = x.chars();
                c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default().into()
            }
            "len" => match a.first() {
                Some(Value::Array(x)) => x.len().into(),
                Some(Value::Object(x)) => x.len().into(),
                Some(Value::String(x)) => x.len().into(),
                _ => 0.into(),
            },
            "println" => format!("{}\n", a.iter().map(show).collect::<Vec<_>>().join(" ")).into(),
            "print" => a.iter().map(show).collect::<String>().into(),
            "join" => {
                a.first().and_then(|x| x.as_array()).map(|x| x.iter().map(show).collect::<Vec<_>>().join(&s(1))).unwrap_or_default().into()
            }
            "index" => a[1..].iter().fold(a.first().cloned().unwrap_or_default(), |v, k| match k {
                Value::Number(n) => v.get(n.as_u64().unwrap_or(0) as usize).cloned().unwrap_or_default(),
                k => v.get(show(k)).cloned().unwrap_or_default(),
            }),
            "not" => (!a.first().is_some_and(truthy)).into(),
            "eq" => (a.first() == a.get(1)).into(),
            "ne" => (a.first() != a.get(1)).into(),
            f => return Err(format!("function {f:?} is not supported in --format")),
        });
    }
    Ok(val.unwrap_or_default())
}
fn path(v: &Value, p: &str) -> Value {
    let mut cur = v;
    for k in p.split('.').filter(|k| !k.is_empty()) {
        cur = match cur.get(k) {
            Some(x) => x,
            None => return Value::Null,
        };
    }
    cur.clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn go_template_subset() {
        let v = json!({"State": {"Status": "running", "Pid": 5}, "Nets": {"a": {"IP": "1.2.3.4"}, "b": {"IP": ""}}, "L": ["x", "y"], "Labels": {"a.b": "c"}});
        let r = |t: &str| render(t, &v).unwrap();
        assert_eq!(r("{{.State.Status}}\\t{{.State.Pid}}"), "running\t5");
        assert_eq!(r("{{range .Nets}}{{.IP}} {{end}}"), "1.2.3.4  ");
        assert_eq!(r("{{if .State.Pid}}up{{else}}down{{end}}"), "up");
        assert_eq!(r("{{json .L}} {{join .L \",\"}} {{len .L}}"), "[\"x\",\"y\"] x,y 2");
        assert_eq!(r("{{index .Labels \"a.b\"}}"), "c");
        assert_eq!(r("{{.L | json}}"), "[\"x\",\"y\"]");
        assert!(render("{{.a", &v).is_err() && render("{{wat .a}}", &v).is_err());
    }
}
