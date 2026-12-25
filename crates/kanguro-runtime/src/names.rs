//! Friendly default names, marsupial edition.
use rand::seq::IndexedRandom;
const A: &[&str] = &[
    "agile", "amber", "brave", "bright", "calm", "clever", "cosy", "curious", "daring", "eager", "epic", "fearless", "fluffy", "gentle",
    "happy", "hopping", "jolly", "jumping", "keen", "lively", "lucky", "merry", "mighty", "nimble", "patient", "playful", "proud", "quick",
    "quiet", "sandy", "sleepy", "smart", "snug", "speedy", "sunny", "swift", "tidy", "warm", "wild", "witty",
];
const B: &[&str] = &[
    "bandicoot",
    "bettong",
    "bilby",
    "bounder",
    "dunnart",
    "echidna",
    "emu",
    "euro",
    "hopper",
    "joey",
    "kangaroo",
    "koala",
    "kookaburra",
    "kowari",
    "kultarr",
    "marsupial",
    "monjon",
    "mulgara",
    "nabarlek",
    "ningaui",
    "numbat",
    "pademelon",
    "platypus",
    "possum",
    "potoroo",
    "quokka",
    "quoll",
    "roo",
    "swagman",
    "thylacine",
    "wallaby",
    "wallaroo",
    "wombat",
    "wylie",
];
pub fn random() -> String {
    let mut r = rand::rng();
    format!("{}_{}", A.choose(&mut r).unwrap_or(&"happy"), B.choose(&mut r).unwrap_or(&"kangaroo"))
}
pub fn valid(n: &str) -> bool {
    n.len() >= 2
        && n.len() < 256
        && n.as_bytes()[0].is_ascii_alphanumeric()
        && n.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}
