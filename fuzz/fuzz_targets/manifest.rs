#![no_main]
//! What a registry sends: manifests, indexes, configurations, names and digests.
use kanguro_image::registry::{Index, Manifest, Platform};
use kanguro_image::{Digest, ImageConfig, Reference};

libfuzzer_sys::fuzz_target!(|b: &[u8]| {
    let _ = serde_json::from_slice::<Manifest>(b);
    if let Ok(i) = serde_json::from_slice::<Index>(b) {
        let _ = i.select(&Platform::host());
    }
    if let Ok(c) = serde_json::from_slice::<ImageConfig>(b) {
        let _ = serde_json::to_vec(&c).unwrap();
    }
    if let Ok(s) = std::str::from_utf8(b) {
        if let Ok(r) = Reference::parse(s) {
            // A name survives being printed and read again.
            assert_eq!(Reference::parse(&r.familiar()).unwrap().familiar(), r.familiar());
        }
        if let Ok(d) = s.parse::<Digest>() {
            // Digests become file names.
            assert!(!d.to_string().contains(['/', '.']));
        }
        let _ = Platform::parse(s);
    }
});
