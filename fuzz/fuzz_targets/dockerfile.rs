#![no_main]
//! Dockerfiles: parsing, words, `key=value` pairs and variable expansion never panic.
use kanguro_build::dockerfile::{Vars, expand, pairs, parse, words};

libfuzzer_sys::fuzz_target!(|s: &str| {
    let vars: Vars = [("A".to_string(), "x y".to_string()), ("B".to_string(), String::new())].into();
    let _ = expand(s, &vars);
    let _ = words(s);
    if let Ok(v) = parse(s) {
        for i in &v {
            let _ = (i.json(), i.text(), pairs(i, &vars), i.allow_flags(&["from", "chown"]));
        }
    }
});
