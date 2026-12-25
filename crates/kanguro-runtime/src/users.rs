//! Resolve `user[:group]` against the container's own passwd and group files.

use kanguro_image::fsutil::resolve_in_root;
use kanguro_image::{Error, Result};
use std::path::Path;

#[derive(Debug, Default, Clone, PartialEq)]
pub struct User {
    pub uid: u32,
    pub gid: u32,
    pub groups: Vec<u32>,
    pub home: String,
}

fn read(root: &Path, file: &str) -> String {
    resolve_in_root(root, Path::new(file))
        .ok()
        .and_then(|p| std::fs::read(p).ok())
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default()
}

pub fn resolve(root: &Path, spec: &str, group_add: &[String]) -> Result<User> {
    let passwd = read(root, "/etc/passwd");
    let group = read(root, "/etc/group");
    let (u, g) = match spec.split_once(':') {
        Some((u, g)) => (u, Some(g).filter(|g| !g.is_empty())),
        None => (spec, None),
    };
    let u = if u.is_empty() { "0" } else { u };
    let entry = passwd
        .lines()
        .map(|l| l.split(':').collect::<Vec<_>>())
        .filter(|f| f.len() >= 6)
        .find(|f| f[0] == u || (u.parse::<u32>().is_ok() && f[2] == u));
    let (uid, mut gid, name, home) = match (&entry, u.parse::<u32>()) {
        (Some(f), _) => (
            f[2].parse().map_err(|_| Error::Other("damaged /etc/passwd in the image".into()))?,
            f[3].parse().unwrap_or(0),
            f[0],
            if f[5].is_empty() { "/" } else { f[5] },
        ),
        (None, Ok(n)) => (n, 0, "", "/"),
        (None, Err(_)) => return Err(Error::Invalid(format!("unable to find user {u}: no matching entries in passwd file"))),
    };
    let groups_file: Vec<Vec<&str>> = group.lines().map(|l| l.split(':').collect::<Vec<_>>()).filter(|f| f.len() >= 3).collect();
    let find_group = |g: &str| -> Result<u32> {
        if let Ok(n) = g.parse() {
            return Ok(n);
        }
        groups_file
            .iter()
            .find(|f| f[0] == g)
            .and_then(|f| f[2].parse().ok())
            .ok_or_else(|| Error::Invalid(format!("unable to find group {g}: no matching entries in group file")))
    };
    let mut groups = Vec::new();
    match g {
        Some(g) => gid = find_group(g)?,
        None if !name.is_empty() => groups.extend(
            groups_file
                .iter()
                .filter(|f| f.get(3).is_some_and(|m| m.split(',').any(|x| x == name)))
                .filter_map(|f| f[2].parse::<u32>().ok()),
        ),
        None => {}
    }
    for g in group_add {
        groups.push(find_group(g)?);
    }
    groups.retain(|x| *x != gid);
    groups.sort_unstable();
    groups.dedup();
    Ok(User { uid, gid, groups, home: home.into() })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn docker_user_rules() {
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir(t.path().join("etc")).unwrap();
        std::fs::write(t.path().join("etc/passwd"), "root:x:0:0:root:/root:/bin/sh\napp:x:1000:1001::/home/app:/bin/sh\n").unwrap();
        std::fs::write(t.path().join("etc/group"), "root:x:0:\nvideo:x:44:app\nrender:x:109:app,other\nstaff:x:50:\n").unwrap();
        let r = |s: &str, g: &[&str]| resolve(t.path(), s, &g.iter().map(|x| x.to_string()).collect::<Vec<_>>());
        assert_eq!(r("", &[]).unwrap(), User { uid: 0, gid: 0, groups: vec![], home: "/root".into() });
        assert_eq!(r("app", &[]).unwrap(), User { uid: 1000, gid: 1001, groups: vec![44, 109], home: "/home/app".into() });
        assert_eq!(r("988:988", &[]).unwrap(), User { uid: 988, gid: 988, groups: vec![], home: "/".into() });
        assert_eq!(r("app:staff", &["109", "video"]).unwrap().groups, vec![44, 109]);
        assert_eq!(r("4000", &[]).unwrap().gid, 0);
        assert!(r("ghost", &[]).is_err() && r("app:ghost", &[]).is_err());
    }
}
