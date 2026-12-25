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
            // The short name, read again, is the same image.
            let again = Reference::parse(&r.familiar()).unwrap();
            assert_eq!((again.name(), again.target()), (r.name(), r.target()));
        }
        if let Ok(d) = Digest::parse(s) {
            // Digests become file names.
            assert!(!d.to_string().contains(['/', '.']));
        }
        let _ = Platform::parse(s);
    }
});
