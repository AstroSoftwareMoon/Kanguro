use crate::{Digest, Error, Result};
use std::fmt;

/// A fully qualified image reference, normalized the way Docker does it
/// (`alpine` means `docker.io/library/alpine:latest`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Reference {
    pub registry: String,
    pub repository: String,
    pub tag: Option<String>,
    pub digest: Option<Digest>,
}

impl Reference {
    pub fn parse(input: &str) -> Result<Self> {
        let bad = |why: &str| Error::Invalid(format!("invalid reference format: {input:?}: {why}"));
        if input.is_empty() {
            return Err(bad("empty name"));
        }
        let (name_tag, digest) = match input.split_once('@') {
            Some((n, d)) => (n, Some(Digest::parse(d)?)),
            None => (input, None),
        };
        let (name, tag) = match name_tag.rsplit_once(':') {
            Some((n, t)) if !t.contains('/') => (n, Some(t.to_string())),
            _ => (name_tag, None),
        };
        if let Some(t) = &tag {
            let ok = !t.is_empty()
                && t.len() <= 128
                && !t.starts_with(['.', '-'])
                && t.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
            if !ok {
                return Err(bad("bad tag"));
            }
        }
        let (registry, repo) = match name.split_once('/') {
            Some((r, rest)) if r.contains(['.', ':']) || r == "localhost" => (r.to_string(), rest.to_string()),
            _ => ("docker.io".to_string(), name.to_string()),
        };
        let registry = if registry == "index.docker.io" { "docker.io".into() } else { registry };
        let repository = if registry == "docker.io" && !repo.contains('/') { format!("library/{repo}") } else { repo };
        if repository.bytes().any(|b| b.is_ascii_uppercase()) {
            return Err(bad("repository name must be lowercase"));
        }
        let comp_ok = |c: &str| {
            !c.is_empty()
                && c.as_bytes()[0].is_ascii_alphanumeric()
                && c.as_bytes()[c.len() - 1].is_ascii_alphanumeric()
                && c.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'.' | b'-'))
                && !c.contains("..")
        };
        if !repository.split('/').all(comp_ok) || repository.len() > 255 {
            return Err(bad("bad repository name"));
        }
        if !registry.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']')) {
            return Err(bad("bad registry host"));
        }
        let tag = if tag.is_none() && digest.is_none() { Some("latest".into()) } else { tag };
        Ok(Self { registry, repository, tag, digest })
    }

    /// `docker.io/library/alpine`
    pub fn name(&self) -> String {
        format!("{}/{}", self.registry, self.repository)
    }
    /// Shortest name a user would type: `alpine`, `user/app`, `ghcr.io/a/b`. Reading it
    /// back always gives the same image.
    pub fn familiar_name(&self) -> String {
        if self.registry != "docker.io" {
            return self.name();
        }
        match (self.repository.strip_prefix("library/"), self.repository.split_once('/')) {
            (Some(one), _) if !one.contains('/') => one.to_string(),
            // `library/library/x` must not become `library/x`, nor `localhost/x` a registry.
            (Some(_), _) => self.name(),
            (_, Some((first, _))) if first == "localhost" || first.contains(['.', ':']) => self.name(),
            _ => self.repository.clone(),
        }
    }
    /// Familiar name plus tag or digest.
    pub fn familiar(&self) -> String {
        match (&self.tag, &self.digest) {
            (_, Some(d)) => format!("{}@{}", self.familiar_name(), d),
            (Some(t), _) => format!("{}:{}", self.familiar_name(), t),
            _ => self.familiar_name(),
        }
    }
    /// What goes in the `/manifests/<x>` URL.
    pub fn target(&self) -> String {
        match (&self.digest, &self.tag) {
            (Some(d), _) => d.to_string(),
            (_, Some(t)) => t.clone(),
            _ => "latest".into(),
        }
    }
    pub fn api_host(&self) -> &str {
        if self.registry == "docker.io" { "registry-1.docker.io" } else { &self.registry }
    }
    pub fn with_tag(&self, tag: &str) -> Self {
        Self { tag: Some(tag.into()), digest: None, ..self.clone() }
    }
}

impl fmt::Display for Reference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.name())?;
        if let Some(t) = &self.tag {
            write!(f, ":{t}")?;
        }
        if let Some(d) = &self.digest {
            write!(f, "@{d}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn n(s: &str) -> String {
        Reference::parse(s).unwrap().to_string()
    }
    #[test]
    fn normalizes_like_docker() {
        assert_eq!(n("alpine"), "docker.io/library/alpine:latest");
        assert_eq!(n("itzg/minecraft-server:java21"), "docker.io/itzg/minecraft-server:java21");
        assert_eq!(n("ghcr.io/pterodactyl/yolks:java_21"), "ghcr.io/pterodactyl/yolks:java_21");
        assert_eq!(n("localhost:5000/a/b"), "localhost:5000/a/b:latest");
        assert_eq!(n("localhost/a"), "localhost/a:latest");
        let d = format!("nginx@sha256:{}", "a".repeat(64));
        assert_eq!(n(&d), format!("docker.io/library/{d}"));
        assert_eq!(Reference::parse("nginx").unwrap().familiar(), "nginx:latest");
    }
    #[test]
    fn short_names_mean_the_same_image() {
        for s in [
            "library/library/x",
            "library/a/b",
            "docker.io/localhost/x",
            "docker.io/a.b/c",
            "docker.io/library/a.b",
            "u/app:1",
            "ghcr.io/a/b",
            "library/x",
        ] {
            let r = Reference::parse(s).unwrap();
            let again = Reference::parse(&r.familiar()).unwrap();
            assert_eq!((again.name(), again.target()), (r.name(), r.target()), "{s} was shortened to {}", r.familiar());
        }
    }
    #[test]
    fn rejects_garbage() {
        for s in ["", "Alpine", "a/../b", "alpine:", "alpine:-x", "a b", "alpine@sha256:zz", "/x", "x/", "$(id)"] {
            assert!(Reference::parse(s).is_err(), "{s:?} should be rejected");
        }
    }
}
