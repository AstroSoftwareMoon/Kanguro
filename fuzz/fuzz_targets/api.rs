#![no_main]
//! Bodies and query strings of the API, and the small languages inside them.
use kanguro_net::model::{Cidr, PortMapping, split_port};
use kanguro_runtime::{CreateBody, spec};

libfuzzer_sys::fuzz_target!(|b: &[u8]| {
    if let Ok(c) = serde_json::from_slice::<CreateBody>(b) {
        let again: CreateBody = serde_json::from_slice(&serde_json::to_vec(&c).unwrap()).expect("what we write, we can read");
        let _ = again;
    }
    if let Ok(s) = std::str::from_utf8(b) {
        let _ = kanguro_api::http::decode(s);
        let _ = (spec::parse_size(s), spec::parse_duration(s), split_port(s), PortMapping::parse(s, None));
        if let Ok(c) = s.parse::<Cidr>() {
            assert_eq!(c.to_string().parse::<Cidr>().unwrap().to_string(), c.to_string());
        }
    }
});
