//! Where things live. Overridable with `KANGURO_ROOT` and `KANGURO_RUN`.

use kanguro_image::Result;
use kanguro_image::error::Ctx;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct Paths {
    /// Persistent data.
    pub root: PathBuf,
    /// Runtime state; must be on a filesystem cleared at boot.
    pub run: PathBuf,
    pub rootless: bool,
}

impl Paths {
    pub fn from_env() -> Self {
        let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
        // Set by the rootless bootstrap: we look like root inside our own user
        // namespace, but the files belong to the user.
        let rootless = std::env::var_os("KANGURO_ROOTLESS_UID").is_some() || !nix::unistd::geteuid().is_root();
        let (root, run) = if rootless {
            let home = env("HOME").unwrap_or_else(|| "/".into());
            let uid = std::env::var("KANGURO_ROOTLESS_UID").unwrap_or_else(|_| nix::unistd::geteuid().to_string());
            let data = env("XDG_DATA_HOME").unwrap_or_else(|| home.join(".local/share"));
            let run = env("XDG_RUNTIME_DIR").unwrap_or_else(|| PathBuf::from(format!("/tmp/kanguro-run-{uid}")));
            (data.join("kanguro"), run.join("kanguro"))
        } else {
            ("/var/lib/kanguro".into(), "/run/kanguro".into())
        };
        Self { root: env("KANGURO_ROOT").unwrap_or(root), run: env("KANGURO_RUN").unwrap_or(run), rootless }
    }
    pub fn create(&self) -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        for (d, mode) in [
            (self.root.clone(), 0o711),
            (self.root.join("containers"), 0o711),
            (self.root.join("volumes"), 0o711),
            (self.run.clone(), 0o711),
            (self.run.join("shims"), 0o700),
            (self.run.join("exec"), 0o700),
            (self.run.join("oci"), 0o700),
            (self.run.join("bundles"), 0o700),
            (self.run.join("netns"), 0o711),
        ] {
            if !d.is_dir() {
                std::fs::create_dir_all(&d).ctx(format!("creating {}", d.display()))?;
                std::fs::set_permissions(&d, std::fs::Permissions::from_mode(mode))?;
            }
        }
        Ok(())
    }
    pub fn api_socket(&self) -> PathBuf {
        self.run.join("kanguro.sock")
    }
    pub fn container(&self, id: &str) -> PathBuf {
        self.root.join("containers").join(id)
    }
    pub fn shim_socket(&self, id: &str) -> PathBuf {
        // Half the id: long runtime paths must still fit in a socket address.
        self.run.join("shims").join(format!("{}.sock", &id[..32.min(id.len())]))
    }
    pub fn netns(&self, id: &str) -> PathBuf {
        self.run.join("netns").join(id)
    }
    pub fn bundle(&self, id: &str) -> PathBuf {
        self.run.join("bundles").join(id)
    }
    pub fn oci_root(&self) -> PathBuf {
        self.run.join("oci")
    }
    pub fn exec_file(&self, exec_id: &str) -> PathBuf {
        self.run.join("exec").join(format!("{exec_id}.json"))
    }
    pub fn as_env(&self) -> Vec<(&'static str, &Path)> {
        vec![("KANGURO_ROOT", &self.root), ("KANGURO_RUN", &self.run)]
    }
}
