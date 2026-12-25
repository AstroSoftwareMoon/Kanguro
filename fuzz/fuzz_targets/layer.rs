#![no_main]
//! A layer can never write outside its destination, whatever the archive says.
//! The input is a list of small records that become a syntactically valid tar, so the
//! fuzzer spends its time on paths and links instead of checksums.
use kanguro_image::layer::{ExtractOpts, Whiteouts, extract};
use std::fs;

const NAMES: &[&str] = &["a", "b", "a/b", "a/b/c", "..", "../x", "a/../../x", "/etc", "/a", ".wh.a", "a/.wh..wh..opq", ".wh...", ".", "", "a/.", "b/a", ".wh..", "a//b", "../canary", "a/canary"];

libfuzzer_sys::fuzz_target!(|b: &[u8]| {
    let top = std::path::PathBuf::from(format!("/tmp/kanguro-fuzz-{}", std::process::id()));
    let _ = fs::remove_dir_all(&top);
    fs::create_dir_all(top.join("dest")).unwrap();
    fs::write(top.join("canary"), "alive").unwrap();
    let mut t = tar::Builder::new(Vec::new());
    for r in b.chunks_exact(4).take(40) {
        let name = NAMES[r[0] as usize % NAMES.len()];
        let link = if r[2] % 8 == 7 { top.join("canary").display().to_string() } else { NAMES[r[2] as usize % NAMES.len()].to_string() };
        let mut h = tar::Header::new_gnu();
        // Written by hand: the library refuses the names we want to try.
        h.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
        h.set_mode(0o600 | r[3] as u32);
        h.set_uid(0);
        h.set_gid(0);
        h.set_size(0);
        let kind = match r[1] % 7 {
            0 | 1 => tar::EntryType::Regular,
            2 => tar::EntryType::Directory,
            3 => tar::EntryType::Symlink,
            4 => tar::EntryType::Link,
            5 => tar::EntryType::Char,
            _ => tar::EntryType::Fifo,
        };
        h.set_entry_type(kind);
        if matches!(r[1] % 7, 3 | 4) {
            let l = &link.as_bytes()[..link.len().min(100)];
            h.as_old_mut().linkname[..l.len()].copy_from_slice(l);
        }
        let data: &[u8] = if r[1] % 7 == 1 { b"pwned" } else { b"" };
        h.set_size(data.len() as u64);
        h.set_cksum();
        t.append(&h, data).unwrap();
    }
    let tar = t.into_inner().unwrap();
    for w in [Whiteouts::User, Whiteouts::Apply] {
        let _ = extract(&tar[..], &top.join("dest"), &ExtractOpts { whiteouts: w, chown: false, allow_devices: false, owner: None });
        assert_eq!(fs::read_to_string(top.join("canary")).unwrap(), "alive");
        let mut top_entries: Vec<_> = fs::read_dir(&top).unwrap().map(|e| e.unwrap().file_name()).collect();
        top_entries.sort();
        assert_eq!(top_entries, ["canary", "dest"], "something was created outside");
        let m = fs::metadata(top.join("canary")).unwrap();
        assert_eq!(std::os::unix::fs::MetadataExt::nlink(&m), 1, "a hard link to a file outside");
    }
    // And the raw bytes as an archive, compressed or not.
    let _ = extract(b, &top.join("dest"), &ExtractOpts { whiteouts: Whiteouts::Apply, chown: false, allow_devices: false, owner: None });
});
