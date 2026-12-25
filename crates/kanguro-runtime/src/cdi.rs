//! Container Device Interface: how GPUs (NVIDIA, and others that ship a spec in
//! `/etc/cdi` or `/var/run/cdi`) are handed to containers without a vendor
//! runtime.

use kanguro_image::{Error, Result};
use serde_json::{Value, json};
use std::path::Path;

pub const DIRS: &[&str] = &["/etc/cdi", "/var/run/cdi"];

fn specs(dirs: &[&str]) -> Vec<Value> {
    let mut v = Vec::new();
    for d in dirs {
        for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
            let Ok(text) = std::fs::read_to_string(e.path()) else { continue };
            let r: Option<Value> = match e.path().extension().and_then(|x| x.to_str()) {
                Some("json") => serde_json::from_str(&text).ok(),
                Some("yaml" | "yml") => serde_yaml_ng::from_str(&text).ok(),
                _ => continue,
            };
            match r {
                Some(s) => v.push(s),
                None => tracing::warn!("ignoring invalid CDI spec {}", e.path().display()),
            }
        }
    }
    v
}

/// Merge the edits of `vendor/class=device` names into an OCI spec.
pub fn apply(spec: &mut Value, names: &[String]) -> Result<()> {
    apply_from(spec, names, &specs(DIRS))
}
fn apply_from(spec: &mut Value, names: &[String], all: &[Value]) -> Result<()> {
    for n in names {
        let (kind, dev) =
            n.split_once('=').ok_or_else(|| Error::Invalid(format!("invalid CDI device {n:?} (example: nvidia.com/gpu=all)")))?;
        let s = all.iter().find(|s| s["kind"] == kind).ok_or_else(|| {
            Error::NotFound(format!(
                "CDI device {n} not found: no specification for {kind} in {}. For NVIDIA install nvidia-container-toolkit and run `sudo nvidia-ctk cdi generate --output=/etc/cdi/nvidia.yaml`",
                DIRS.join(" or ")
            ))
        })?;
        let d = s["devices"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|d| d["name"] == dev || d["name"].as_u64().map(|x| x.to_string()).as_deref() == Some(dev))
            .ok_or_else(|| Error::NotFound(format!("CDI device {n} does not exist in the {kind} specification")))?;
        edit(spec, &s["containerEdits"])?;
        edit(spec, &d["containerEdits"])?;
    }
    Ok(())
}

fn push(spec: &mut Value, ptr: &[&str], v: Value) {
    let mut cur = spec;
    for p in ptr {
        cur = &mut cur[*p];
    }
    match cur.as_array_mut() {
        Some(a) => {
            if !a.contains(&v) {
                a.push(v)
            }
        }
        None => *cur = json!([v]),
    }
}

fn edit(spec: &mut Value, e: &Value) -> Result<()> {
    for v in e["env"].as_array().into_iter().flatten() {
        push(spec, &["process", "env"], v.clone());
    }
    for d in e["deviceNodes"].as_array().into_iter().flatten() {
        let path = d["path"].as_str().unwrap_or_default();
        let host = d["hostPath"].as_str().unwrap_or(path);
        let perm = d["permissions"].as_str().unwrap_or("rwm");
        for (dev, rule) in crate::spec::device_nodes(host, path, perm)? {
            push(spec, &["linux", "devices"], dev);
            push(spec, &["linux", "resources", "devices"], rule);
        }
    }
    for m in e["mounts"].as_array().into_iter().flatten() {
        let host = m["hostPath"].as_str().unwrap_or_default();
        if !Path::new(host).exists() {
            return Err(Error::NotFound(format!("CDI mount source {host} does not exist; regenerate the CDI specification")));
        }
        let opts = m["options"].clone();
        push(
            spec,
            &["mounts"],
            json!({"destination": m["containerPath"], "source": host, "type": "bind", "options": if opts.is_array() { opts } else { json!(["rbind", "ro", "nosuid", "nodev"]) }}),
        );
    }
    for h in e["hooks"].as_array().into_iter().flatten() {
        let name = h["hookName"].as_str().unwrap_or("createContainer").to_string();
        let mut hook = json!({"path": h["path"]});
        for k in ["args", "env", "timeout"] {
            if !h[k].is_null() {
                hook[k] = h[k].clone();
            }
        }
        push(spec, &["hooks", &name], hook);
    }
    Ok(())
}

/// Translate Docker's `--gpus` request.
pub fn from_request(r: &crate::types::DeviceRequest) -> Result<Vec<String>> {
    let is_gpu = r.capabilities.iter().flatten().any(|c| c == "gpu");
    match r.driver.as_str() {
        "cdi" => Ok(r.device_ids.clone()),
        "" | "nvidia" if is_gpu || r.driver == "nvidia" => Ok(if !r.device_ids.is_empty() {
            r.device_ids.iter().map(|d| if d.contains('=') { d.clone() } else { format!("nvidia.com/gpu={d}") }).collect()
        } else if r.count < 0 {
            vec!["nvidia.com/gpu=all".into()]
        } else {
            (0..r.count.max(1)).map(|i| format!("nvidia.com/gpu={i}")).collect()
        }),
        d => Err(Error::Invalid(format!("could not select device driver {d:?} with capabilities: {:?}", r.capabilities))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn merges_edits() {
        let s: Value = serde_yaml_ng::from_str(
            "cdiVersion: '0.6.0'\nkind: nvidia.com/gpu\ncontainerEdits:\n  env: [A=1]\ndevices:\n- name: all\n  containerEdits:\n    deviceNodes: [{path: /dev/null}]\n    mounts: [{hostPath: /etc, containerPath: /x}]\n    hooks: [{hookName: createContainer, path: /bin/true, args: [a]}]\n",
        )
        .unwrap();
        let mut spec = json!({"process": {"env": []}, "linux": {"resources": {}}});
        apply_from(&mut spec, &["nvidia.com/gpu=all".into()], std::slice::from_ref(&s)).unwrap();
        assert_eq!(spec["process"]["env"][0], "A=1");
        assert_eq!(spec["linux"]["devices"][0]["major"], 1);
        assert_eq!(spec["mounts"][0]["source"], "/etc");
        assert_eq!(spec["hooks"]["createContainer"][0]["args"][0], "a");
        assert!(apply_from(&mut spec, &["amd.com/gpu=0".into()], &[s]).unwrap_err().to_string().contains("no specification"));
    }
    #[test]
    fn gpus_flag() {
        let r = crate::types::DeviceRequest { count: -1, capabilities: vec![vec!["gpu".into()]], ..Default::default() };
        assert_eq!(from_request(&r).unwrap(), ["nvidia.com/gpu=all"]);
    }
}
