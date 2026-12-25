//! Translations. English text is the key; a language is one JSON file in
//! `locales/`. `KANGURO_LANG`, then `LC_ALL`, `LC_MESSAGES` and `LANG` choose it.

use std::collections::HashMap;
use std::sync::OnceLock;

static TABLE: OnceLock<HashMap<String, String>> = OnceLock::new();

pub fn language() -> String {
    ["KANGURO_LANG", "LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .find(|v| !v.is_empty())
        .map(|v| v.split(['_', '.', '@']).next().unwrap_or("en").to_lowercase())
        .unwrap_or_else(|| "en".into())
}

fn table() -> &'static HashMap<String, String> {
    TABLE.get_or_init(|| {
        let l = language();
        // Extra languages can be dropped in without rebuilding.
        let ext = l.bytes().all(|b| b.is_ascii_lowercase()).then(|| std::fs::read_to_string(format!("/usr/share/kanguro/locales/{l}.json")).ok()).flatten();
        let text = match (&ext, l.as_str()) {
            (Some(t), _) => t.as_str(),
            (_, "es") => include_str!("../locales/es.json"),
            _ => "{}",
        };
        serde_json::from_str(text).unwrap_or_default()
    })
}

pub fn t(s: &str) -> String {
    table().get(s).cloned().unwrap_or_else(|| s.to_string())
}
/// Translate, then replace each `{}` in order.
pub fn tf(s: &str, args: &[&dyn std::fmt::Display]) -> String {
    let mut out = String::new();
    let t = t(s);
    let mut parts = t.split("{}");
    out.push_str(parts.next().unwrap_or(""));
    for (i, p) in parts.enumerate() {
        if let Some(a) = args.get(i) {
            out.push_str(&a.to_string());
        }
        out.push_str(p);
    }
    out
}
#[macro_export]
macro_rules! tr {
    ($s:literal) => { $crate::i18n::t($s) };
    ($s:literal, $($a:expr),+ $(,)?) => { $crate::i18n::tf($s, &[$(&$a),+]) };
}

#[cfg(test)]
mod tests {
    #[test]
    fn catalog_is_valid_and_keeps_placeholders() {
        let m: std::collections::BTreeMap<String, String> = serde_json::from_str(include_str!("../locales/es.json")).unwrap();
        for (k, v) in &m {
            assert_eq!(k.matches("{}").count(), v.matches("{}").count(), "placeholders differ: {k}");
        }
    }
}
