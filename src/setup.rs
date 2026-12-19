//! `ubique setup <integration>`: merge the mirror setting into a container client's
//! configuration. Nothing is replaced: existing files are parsed, our entries are added,
//! everything else is kept, and a backup of the original is written beside it.

use std::path::{Path, PathBuf};
use toml_edit::{value, Array, ArrayOfTables, DocumentMut, Item, Table};

pub const MARKER: &str =
    "# Managed in part by ubique. Remove the ubique entries with: ubique setup";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Integration {
    Docker,
    Containerd,
    Podman,
    Crio,
    Llmman,
    Fwupd,
}

impl Integration {
    pub fn parse(s: &str) -> Option<Integration> {
        Some(match s.to_ascii_lowercase().as_str() {
            "docker" => Integration::Docker,
            "containerd" => Integration::Containerd,
            "podman" => Integration::Podman,
            "crio" | "cri-o" => Integration::Crio,
            "llmman" => Integration::Llmman,
            "fwupd" => Integration::Fwupd,
            _ => return None,
        })
    }

    pub fn name(&self) -> &'static str {
        match self {
            Integration::Docker => "docker",
            Integration::Containerd => "containerd",
            Integration::Podman => "podman",
            Integration::Crio => "crio",
            Integration::Llmman => "llmman",
            Integration::Fwupd => "fwupd",
        }
    }

    pub fn all() -> [Integration; 6] {
        [
            Integration::Docker,
            Integration::Containerd,
            Integration::Podman,
            Integration::Crio,
            Integration::Llmman,
            Integration::Fwupd,
        ]
    }
}

/// Where configuration files live. `root` re-roots absolute system paths (used by tests
/// and by the container harness).
#[derive(Debug, Clone)]
pub struct Env {
    pub root: PathBuf,
    pub home: PathBuf,
    pub os: String,
}

impl Env {
    pub fn host() -> Env {
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        Env {
            root: PathBuf::from("/"),
            home,
            os: std::env::consts::OS.to_string(),
        }
    }

    pub fn under(root: &Path, home: &Path, os: &str) -> Env {
        Env {
            root: root.to_path_buf(),
            home: home.to_path_buf(),
            os: os.to_string(),
        }
    }

    fn sys(&self, abs: &str) -> PathBuf {
        self.root.join(abs.trim_start_matches('/'))
    }
}

#[derive(Debug, Clone)]
pub struct Opts {
    /// Mirror address as clients reach it, "host:port".
    pub mirror: String,
    /// Registries to cover (containerd, podman, crio, llmman).
    pub registries: Vec<String>,
    /// Docker Desktop: the engine runs in a VM and reaches the mirror through the host name.
    pub desktop: bool,
    /// Per-user configuration instead of the system files (podman, llmman).
    pub user: bool,
}

impl Default for Opts {
    fn default() -> Self {
        Opts {
            mirror: "127.0.0.1:27501".into(),
            registries: vec![
                "docker.io".into(),
                "ghcr.io".into(),
                "quay.io".into(),
                "registry.k8s.io".into(),
            ],
            desktop: false,
            user: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct FileChange {
    pub path: PathBuf,
    pub before: Option<String>,
    /// None: delete the file.
    pub after: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Plan {
    pub changes: Vec<FileChange>,
    pub restart: Vec<String>,
    pub notes: Vec<String>,
}

impl Plan {
    pub fn is_noop(&self) -> bool {
        self.changes.iter().all(|c| c.before == c.after)
    }
}

fn read_opt(p: &Path) -> Result<Option<String>, String> {
    match std::fs::read_to_string(p) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", p.display())),
    }
}

fn change(path: PathBuf, before: Option<String>, after: Option<String>) -> FileChange {
    FileChange {
        path,
        before,
        after,
    }
}

/// Build the set of file changes for `integration` (or its removal when `undo`).
pub fn plan(i: Integration, env: &Env, o: &Opts, undo: bool) -> Result<Plan, String> {
    match i {
        Integration::Docker => docker(env, o, undo),
        Integration::Containerd => containerd(env, o, undo),
        Integration::Podman => containers_conf(env, o, undo, false),
        Integration::Crio => containers_conf(env, o, undo, true),
        Integration::Llmman => llmman(env, o, undo),
        Integration::Fwupd => fwupd(env, undo),
    }
}

/// Render a plan as the diff `--dry-run` prints.
pub fn render(plan: &Plan, env: &Env) -> String {
    let mut out = String::new();
    for c in &plan.changes {
        if c.before == c.after {
            out.push_str(&format!("# {}: already up to date\n", c.path.display()));
            continue;
        }
        let shown = c
            .path
            .strip_prefix(&env.root)
            .map(|p| format!("/{}", p.display()))
            .unwrap_or_else(|_| c.path.display().to_string());
        out.push_str(&crate::diff::unified(
            &shown,
            c.before.as_deref().unwrap_or(""),
            c.after.as_deref().unwrap_or(""),
        ));
        if c.after.is_none() {
            out.push_str("(file removed)\n");
        }
    }
    out
}

/// Write the changes. Existing files are copied to `<name>.ubique-backup` first (once).
pub fn apply(plan: &Plan) -> Result<Vec<PathBuf>, String> {
    let mut backups = vec![];
    for c in &plan.changes {
        if c.before == c.after {
            continue;
        }
        if c.before.is_some() {
            let mut b = c.path.clone().into_os_string();
            b.push(".ubique-backup");
            let b = PathBuf::from(b);
            if !b.exists() {
                std::fs::copy(&c.path, &b).map_err(|e| format!("backup {}: {e}", b.display()))?;
                backups.push(b);
            }
        }
        match &c.after {
            Some(text) => {
                if let Some(dir) = c.path.parent() {
                    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
                }
                crate::store::atomic_write(&c.path, text.as_bytes())
                    .map_err(|e| format!("{}: {e}", c.path.display()))?;
            }
            None => {
                std::fs::remove_file(&c.path).map_err(|e| format!("{}: {e}", c.path.display()))?;
            }
        }
    }
    Ok(backups)
}

// ---- Docker ---------------------------------------------------------------------------

pub fn docker_config_path(env: &Env, o: &Opts) -> PathBuf {
    if o.desktop || env.os == "macos" || env.os == "windows" {
        env.home.join(".docker").join("daemon.json")
    } else if o.user {
        env.home.join(".config/docker/daemon.json")
    } else {
        env.sys("/etc/docker/daemon.json")
    }
}

fn docker_mirror_url(o: &Opts) -> String {
    if o.desktop {
        let port = o.mirror.rsplit(':').next().unwrap_or("27501");
        format!("http://host.docker.internal:{port}")
    } else {
        format!("http://{}", o.mirror)
    }
}

fn docker(env: &Env, o: &Opts, undo: bool) -> Result<Plan, String> {
    use serde_json::{json, Value};
    let path = docker_config_path(env, o);
    let before = read_opt(&path)?;
    let mut v: Value = match before.as_deref().map(str::trim) {
        None | Some("") => json!({}),
        Some(t) => serde_json::from_str(t).map_err(|e| {
            format!(
                "{} is not valid JSON ({e}); not touching it",
                path.display()
            )
        })?,
    };
    let obj = v
        .as_object_mut()
        .ok_or_else(|| format!("{} is not a JSON object", path.display()))?;
    let url = docker_mirror_url(o);
    let insecure = url.trim_start_matches("http://").to_string();
    let needs_insecure = o.desktop;
    let mut edit = |key: &str, item: &str| -> Result<(), String> {
        let arr = obj.entry(key.to_string()).or_insert_with(|| json!([]));
        let arr = arr
            .as_array_mut()
            .ok_or_else(|| format!("\"{key}\" is not an array in {}", path.display()))?;
        let present = arr.iter().any(|x| x.as_str() == Some(item));
        if undo {
            arr.retain(|x| x.as_str() != Some(item));
        } else if !present {
            arr.insert(0, json!(item));
        }
        Ok(())
    };
    edit("registry-mirrors", &url)?;
    if needs_insecure {
        edit("insecure-registries", &insecure)?;
    }
    if undo {
        for k in ["registry-mirrors", "insecure-registries"] {
            if obj
                .get(k)
                .and_then(|a| a.as_array())
                .map(|a| a.is_empty())
                .unwrap_or(false)
            {
                obj.remove(k);
            }
        }
    }
    let after = if before.is_none() && undo {
        None
    } else {
        Some(serde_json::to_string_pretty(&v).unwrap() + "\n")
    };
    let mut p = Plan::default();
    p.changes.push(change(path, before, after));
    if o.desktop {
        p.notes.push(format!(
            "Docker Desktop's engine runs in a VM, so it reaches the mirror at host.docker.internal. \
             ubique must therefore listen on an address the VM can reach: set [mirror] listen = \"0.0.0.0:{}\" \
             in ubique.toml. That makes the mirror reachable from your network; ubique still only serves \
             private-network clients.",
            o.mirror.rsplit(':').next().unwrap_or("27501")
        ));
        p.restart
            .push("Docker Desktop (Settings > Docker Engine > Apply and restart)".into());
    } else {
        p.restart
            .push("dockerd: systemctl restart docker (or reload with live-restore)".into());
    }
    p.notes.push(
        "dockerd only consults registry mirrors for Docker Hub (docker.io); images from other registries \
         bypass the mirror. Use containerd, Podman, CRI-O or llmman for those."
            .into(),
    );
    Ok(p)
}

// ---- containerd -----------------------------------------------------------------------

fn server_for(registry: &str) -> String {
    if registry == "docker.io" {
        "https://registry-1.docker.io".into()
    } else {
        format!("https://{registry}")
    }
}

fn ensure_table<'a>(parent: &'a mut Table, key: &str) -> Result<&'a mut Table, String> {
    if !parent.contains_key(key) {
        let mut t = Table::new();
        t.set_implicit(true);
        parent.insert(key, Item::Table(t));
    }
    parent[key]
        .as_table_mut()
        .ok_or_else(|| format!("\"{key}\" is not a table"))
}

fn parse_doc(path: &Path, text: &Option<String>) -> Result<DocumentMut, String> {
    match text {
        None => Ok(DocumentMut::new()),
        Some(t) => t.parse::<DocumentMut>().map_err(|e| {
            format!(
                "{} is not valid TOML ({e}); not touching it",
                path.display()
            )
        }),
    }
}

fn containerd(env: &Env, o: &Opts, undo: bool) -> Result<Plan, String> {
    let cfg_path = env.sys("/etc/containerd/config.toml");
    let cfg_before = read_opt(&cfg_path)?;
    let mut cfg = parse_doc(&cfg_path, &cfg_before)?;
    let version = cfg.get("version").and_then(|v| v.as_integer()).unwrap_or(2);
    let plugin = if version >= 3 {
        "io.containerd.cri.v1.images"
    } else {
        "io.containerd.grpc.v1.cri"
    };
    // reuse an existing config_path, otherwise set the conventional one
    let existing = cfg
        .get("plugins")
        .and_then(|p| p.get(plugin))
        .and_then(|p| p.get("registry"))
        .and_then(|r| r.get("config_path"))
        .and_then(|c| c.as_str())
        .filter(|c| !c.is_empty())
        .map(String::from);
    let certs_dir = existing
        .clone()
        .unwrap_or_else(|| "/etc/containerd/certs.d".to_string());
    let mut plan = Plan::default();
    if existing.is_none() && !undo {
        if cfg_before.is_none() {
            cfg["version"] = value(2);
        }
        let plugins = ensure_table(cfg.as_table_mut(), "plugins")?;
        let p = ensure_table(plugins, plugin)?;
        let reg = ensure_table(p, "registry")?;
        reg["config_path"] = value(certs_dir.clone());
        plan.changes.push(change(
            cfg_path.clone(),
            cfg_before.clone(),
            Some(cfg.to_string()),
        ));
        plan.restart
            .push("containerd: systemctl restart containerd (config.toml changed)".into());
    } else if existing.is_none() && undo {
        // nothing of ours in config.toml
    } else if !undo {
        plan.notes.push(format!(
            "config_path is already set to {certs_dir}; keeping it"
        ));
    }
    let host_key = format!("http://{}", o.mirror);
    let mut dirs: Vec<String> = vec!["_default".into()];
    for r in &o.registries {
        // a registry-specific directory is only needed when the caller asked for it
        if o.registries != Opts::default().registries {
            dirs.push(r.clone());
        }
    }
    dirs.dedup();
    for d in dirs {
        let p = env.sys(&certs_dir).join(&d).join("hosts.toml");
        let before = read_opt(&p)?;
        let mut doc = parse_doc(&p, &before)?;
        let mut remove_file = false;
        if undo {
            if let Some(h) = doc.get_mut("host").and_then(|h| h.as_table_mut()) {
                h.remove(&host_key);
                if h.is_empty() {
                    doc.remove("host");
                }
            }
            let has_hosts = doc.get("host").is_some();
            if !has_hosts
                && before
                    .as_deref()
                    .map(|b| b.contains(MARKER))
                    .unwrap_or(false)
            {
                remove_file = true;
            }
        } else {
            if before.is_none() {
                let mut d2 = DocumentMut::new();
                d2.decor_mut().set_prefix(format!("{MARKER}\n"));
                doc = d2;
            }
            if d != "_default" && !doc.contains_key("server") {
                doc["server"] = value(server_for(&d));
            }
            let hosts = ensure_table(doc.as_table_mut(), "host")?;
            let h = ensure_table(hosts, &host_key)?;
            h.set_implicit(false);
            if !h.contains_key("capabilities") {
                let mut arr = Array::new();
                arr.push("pull");
                arr.push("resolve");
                h["capabilities"] = value(arr);
            }
        }
        if undo && before.is_none() {
            continue;
        }
        let after = if remove_file {
            None
        } else {
            Some(doc.to_string())
        };
        plan.changes.push(change(p, before, after));
    }
    plan.notes.push(
        "containerd sends the registry it is pulling from as ?ns=<registry>, so one mirror entry in \
         _default serves every registry. The CRI plugin reads certs.d through config_path; ctr and \
         nerdctl need --hosts-dir pointing at the same directory."
            .into(),
    );
    plan.notes
        .push("hosts.toml files are read on every pull; no restart is needed for them.".into());
    Ok(plan)
}

// ---- Podman and CRI-O -----------------------------------------------------------------

pub fn containers_dropin_path(env: &Env, o: &Opts, crio: bool) -> PathBuf {
    if o.user && !crio {
        env.home
            .join(".config/containers/registries.conf.d/50-ubique.conf")
    } else {
        env.sys("/etc/containers/registries.conf.d/50-ubique.conf")
    }
}

fn containers_conf(env: &Env, o: &Opts, undo: bool, crio: bool) -> Result<Plan, String> {
    let path = containers_dropin_path(env, o, crio);
    let before = read_opt(&path)?;
    let mut doc = parse_doc(&path, &before)?;
    let ours = |loc: &str| loc.starts_with(&format!("{}/", o.mirror));
    if undo {
        if let Some(regs) = doc
            .get_mut("registry")
            .and_then(|r| r.as_array_of_tables_mut())
        {
            for reg in regs.iter_mut() {
                if let Some(ms) = reg
                    .get_mut("mirror")
                    .and_then(|m| m.as_array_of_tables_mut())
                {
                    let keep: Vec<usize> = ms
                        .iter()
                        .enumerate()
                        .filter(|(_, m)| {
                            !m.get("location")
                                .and_then(|l| l.as_str())
                                .map(ours)
                                .unwrap_or(false)
                        })
                        .map(|(i, _)| i)
                        .collect();
                    let mut idx = 0;
                    ms.retain(|_| {
                        let k = keep.contains(&idx);
                        idx += 1;
                        k
                    });
                }
            }
            let mut idx = 0;
            let empty: Vec<bool> = regs
                .iter()
                .map(|r| {
                    r.get("mirror")
                        .and_then(|m| m.as_array_of_tables())
                        .map(|m| m.is_empty())
                        .unwrap_or(true)
                })
                .collect();
            regs.retain(|_| {
                let drop = empty[idx];
                idx += 1;
                !drop
            });
        }
        let none_left = doc
            .get("registry")
            .and_then(|r| r.as_array_of_tables())
            .map(|r| r.is_empty())
            .unwrap_or(true);
        if before.is_none() {
            return Ok(Plan::default());
        }
        let after = if none_left {
            None
        } else {
            Some(doc.to_string())
        };
        let mut p = Plan::default();
        p.changes.push(change(path, before, after));
        p.restart.push(if crio {
            "CRI-O: systemctl restart crio".into()
        } else {
            "none for Podman: the file is read on every run".into()
        });
        return Ok(p);
    }
    if before.is_none() {
        doc.decor_mut().set_prefix(format!("{MARKER}\n"));
    }
    if !doc.contains_key("registry") {
        doc["registry"] = Item::ArrayOfTables(ArrayOfTables::new());
    }
    let regs = doc["registry"]
        .as_array_of_tables_mut()
        .ok_or("\"registry\" is not an array of tables")?;
    for r in &o.registries {
        let loc = format!("{}/{}", o.mirror, r);
        let idx = regs
            .iter()
            .position(|t| t.get("location").and_then(|l| l.as_str()) == Some(r.as_str()));
        let idx = match idx {
            Some(i) => i,
            None => {
                let mut t = Table::new();
                t["location"] = value(r.clone());
                regs.push(t);
                regs.len() - 1
            }
        };
        let reg = regs.get_mut(idx).unwrap();
        if !reg.contains_key("mirror") {
            reg["mirror"] = Item::ArrayOfTables(ArrayOfTables::new());
        }
        let ms = reg["mirror"]
            .as_array_of_tables_mut()
            .ok_or("\"mirror\" is not an array of tables")?;
        let have = ms
            .iter()
            .any(|m| m.get("location").and_then(|l| l.as_str()) == Some(loc.as_str()));
        if !have {
            let mut m = Table::new();
            m["location"] = value(loc);
            m["insecure"] = value(true);
            ms.push(m);
        }
    }
    let mut p = Plan::default();
    p.changes.push(change(path, before, Some(doc.to_string())));
    if crio {
        p.restart.push("CRI-O: systemctl restart crio".into());
    } else {
        p.restart
            .push("none for Podman: the file is read on every run".into());
    }
    p.notes.push(
        "Each registry gets a mirror at <mirror>/<registry>; the mirror reads the registry name from the \
         first path component. insecure = true is needed because the mirror speaks plain HTTP on loopback."
            .into(),
    );
    Ok(p)
}

// ---- llmman ---------------------------------------------------------------------------

pub fn llmman_config_path(env: &Env, o: &Opts) -> PathBuf {
    if o.user {
        env.home.join(".config/llmman/llmman.conf")
    } else {
        env.sys("/etc/llmman/llmman.conf")
    }
}

fn llmman(env: &Env, o: &Opts, undo: bool) -> Result<Plan, String> {
    let path = llmman_config_path(env, o);
    let before = read_opt(&path)?;
    let mut doc = parse_doc(&path, &before)?;
    let url = format!("http://{}", o.mirror);
    for r in &o.registries {
        let regs = ensure_table(doc.as_table_mut(), "registries")?;
        let t = ensure_table(regs, r)?;
        t.set_implicit(false);
        let cur = t
            .get("mirrors")
            .and_then(|m| m.as_str())
            .unwrap_or("")
            .to_string();
        let mut list: Vec<String> = cur
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if undo {
            list.retain(|m| m != &url);
        } else if !list.contains(&url) {
            list.insert(0, url.clone());
        }
        if list.is_empty() {
            t.remove("mirrors");
        } else {
            t["mirrors"] = value(list.join(", "));
        }
    }
    if undo {
        if let Some(regs) = doc.get_mut("registries").and_then(|r| r.as_table_mut()) {
            let empty: Vec<String> = regs
                .iter()
                .filter(|(_, v)| v.as_table().map(|t| t.is_empty()).unwrap_or(false))
                .map(|(k, _)| k.to_string())
                .collect();
            for k in empty {
                regs.remove(&k);
            }
            if regs.is_empty() {
                doc.remove("registries");
            }
        }
        if before.is_none() {
            return Ok(Plan::default());
        }
    }
    let mut p = Plan::default();
    p.changes.push(change(path, before, Some(doc.to_string())));
    p.restart
        .push("llmman: restart the daemon (llmman serve) so it re-reads llmman.conf".into());
    p.notes.push(
        "A mirror that does not have a blob answers 404 and llmman moves on to the next mirror and then the \
         registry, so a stale or stopped ubique never blocks a pull. LLMMAN_REGISTRY_MIRRORS overrides the \
         docker.io list for one process."
            .into(),
    );
    p.notes.push("A per-user llmman.conf value for a host replaces the system file's value; it does not merge.".into());
    Ok(p)
}

// ---- fwupd ----------------------------------------------------------------------------

pub const DBUS_POLICY: &str = r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-BUS Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<!-- Installed by ubique. Lets the ubique daemon (running as root) own the
     org.freedesktop.Passim name and lets every user call the read-only methods.
     Publish and Unpublish are refused to non-root callers by the daemon itself. -->
<busconfig>
  <policy user="root">
    <allow own="org.freedesktop.Passim"/>
  </policy>
  <policy context="default">
    <allow send_destination="org.freedesktop.Passim"/>
    <allow receive_sender="org.freedesktop.Passim"/>
  </policy>
</busconfig>
"#;

pub fn dbus_policy_path(env: &Env) -> PathBuf {
    env.sys("/etc/dbus-1/system.d/org.freedesktop.Passim.conf")
}

fn fwupd(env: &Env, undo: bool) -> Result<Plan, String> {
    if env.os != "linux" {
        return Err("fwupd and the D-Bus name org.freedesktop.Passim exist on Linux only; there is nothing to set up on this platform".into());
    }
    let path = dbus_policy_path(env);
    let before = read_opt(&path)?;
    let mut p = Plan::default();
    match (&before, undo) {
        (Some(b), false) if b == DBUS_POLICY => {}
        (Some(_), false) => {
            return Err(format!(
                "{} already exists and was not written by ubique; refusing to replace it. \
                 If passim is installed, remove or stop it before running ubique's D-Bus service",
                path.display()
            ))
        }
        (None, false) => {}
        (Some(b), true) if b == DBUS_POLICY => {
            p.changes.push(change(path.clone(), before.clone(), None));
        }
        (Some(_), true) => {
            p.notes.push(format!(
                "{} is not ubique's policy file; leaving it",
                path.display()
            ));
        }
        (None, true) => {}
    }
    if !undo {
        p.changes
            .push(change(path, before, Some(DBUS_POLICY.to_string())));
        p.notes.push(
            "fwupd needs no configuration for downloads: it asks https://localhost:27500 first and falls back \
             to the remote. Run the ubique daemon as root (ubique service install) so it can claim the \
             org.freedesktop.Passim name; it refuses to start its D-Bus service while the upstream passim \
             daemon holds the name."
                .into(),
        );
        p.restart.push(
            "dbus: the policy is re-read with: systemctl reload dbus (or dbus-broker)".into(),
        );
    }
    Ok(p)
}

/// Whether the integration's configuration currently contains ubique. None: cannot tell
/// (the client's file is absent, which usually means the client is not set up at all).
pub fn configured(i: Integration, env: &Env, o: &Opts) -> Option<bool> {
    let o = o.clone();
    let url = format!("http://{}", o.mirror);
    match i {
        Integration::Docker => {
            let text = read_opt(&docker_config_path(env, &o)).ok()??;
            Some(text.contains(&o.mirror) || text.contains("host.docker.internal"))
        }
        Integration::Containerd => {
            let dir = env.sys("/etc/containerd/certs.d");
            let hosts = dir.join("_default/hosts.toml");
            match read_opt(&hosts).ok()? {
                Some(t) => Some(t.contains(&url)),
                None => dir.exists().then_some(false),
            }
        }
        Integration::Podman => {
            let p = containers_dropin_path(env, &o, false);
            Some(
                read_opt(&p)
                    .ok()?
                    .map(|t| t.contains(&o.mirror))
                    .unwrap_or(false),
            )
        }
        Integration::Crio => {
            let p = containers_dropin_path(env, &o, true);
            Some(
                read_opt(&p)
                    .ok()?
                    .map(|t| t.contains(&o.mirror))
                    .unwrap_or(false),
            )
        }
        Integration::Llmman => {
            let mut any = false;
            for user in [true, false] {
                let mut oo = o.clone();
                oo.user = user;
                if let Some(t) = read_opt(&llmman_config_path(env, &oo)).ok()? {
                    any |= t.contains(&url);
                }
            }
            Some(any)
        }
        Integration::Fwupd => {
            let t = read_opt(&dbus_policy_path(env)).ok()?;
            Some(t.as_deref() == Some(DBUS_POLICY))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(td: &Path) -> Env {
        Env::under(td, &td.join("home"), "linux")
    }

    fn run(i: Integration, e: &Env, o: &Opts, undo: bool) -> Plan {
        let p = plan(i, e, o, undo).unwrap();
        apply(&p).unwrap();
        p
    }

    #[test]
    fn docker_merges_and_undoes() {
        let td = tempfile::tempdir().unwrap();
        let e = env(td.path());
        let o = Opts::default();
        let path = docker_config_path(&e, &o);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            "{\n    \"log-driver\": \"journald\",\n    \"registry-mirrors\": [\"https://mirror.example.com\"]\n}\n",
        )
        .unwrap();
        let p = run(Integration::Docker, &e, &o, false);
        assert!(render(&p, &e).contains("+"));
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["log-driver"], "journald");
        assert_eq!(v["registry-mirrors"][0], "http://127.0.0.1:27501");
        assert_eq!(v["registry-mirrors"][1], "https://mirror.example.com");
        assert!(td
            .path()
            .join("etc/docker/daemon.json.ubique-backup")
            .exists());
        // idempotent
        let again = plan(Integration::Docker, &e, &o, false).unwrap();
        assert!(again.is_noop());
        // undo restores the user's own list
        run(Integration::Docker, &e, &o, true);
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            v["registry-mirrors"],
            serde_json::json!(["https://mirror.example.com"])
        );
        assert_eq!(v["log-driver"], "journald");
    }

    #[test]
    fn docker_refuses_invalid_json_and_creates_missing() {
        let td = tempfile::tempdir().unwrap();
        let e = env(td.path());
        let o = Opts::default();
        let path = docker_config_path(&e, &o);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{ not json").unwrap();
        assert!(plan(Integration::Docker, &e, &o, false).is_err());
        std::fs::remove_file(&path).unwrap();
        let p = run(Integration::Docker, &e, &o, false);
        assert!(p.changes[0].before.is_none());
        assert!(std::fs::read_to_string(&path)
            .unwrap()
            .contains("registry-mirrors"));
    }

    #[test]
    fn docker_desktop_uses_host_name_and_insecure() {
        let td = tempfile::tempdir().unwrap();
        let e = Env::under(td.path(), &td.path().join("home"), "macos");
        let o = Opts {
            desktop: true,
            ..Opts::default()
        };
        let p = run(Integration::Docker, &e, &o, false);
        let path = td.path().join("home/.docker/daemon.json");
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            v["registry-mirrors"][0],
            "http://host.docker.internal:27501"
        );
        assert_eq!(v["insecure-registries"][0], "host.docker.internal:27501");
        assert!(p.notes.iter().any(|n| n.contains("0.0.0.0")));
    }

    #[test]
    fn containerd_merge_existing_hosts_toml() {
        let td = tempfile::tempdir().unwrap();
        let e = env(td.path());
        let o = Opts::default();
        let dir = td.path().join("etc/containerd");
        std::fs::create_dir_all(dir.join("certs.d/_default")).unwrap();
        std::fs::write(
            dir.join("certs.d/_default/hosts.toml"),
            "# corporate mirror\n[host.\"https://mirror.corp\"]\n  capabilities = [\"pull\"]\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("config.toml"),
            "version = 3\n[debug]\n  level = \"info\"\n",
        )
        .unwrap();
        run(Integration::Containerd, &e, &o, false);
        let hosts = std::fs::read_to_string(dir.join("certs.d/_default/hosts.toml")).unwrap();
        assert!(hosts.contains("# corporate mirror"));
        assert!(hosts.contains("mirror.corp"));
        assert!(hosts.contains("http://127.0.0.1:27501"));
        let cfg = std::fs::read_to_string(dir.join("config.toml")).unwrap();
        assert!(cfg.contains("io.containerd.cri.v1.images"));
        assert!(cfg.contains("config_path"));
        assert!(cfg.contains("[debug]"));
        run(Integration::Containerd, &e, &o, true);
        let hosts = std::fs::read_to_string(dir.join("certs.d/_default/hosts.toml")).unwrap();
        assert!(hosts.contains("mirror.corp"));
        assert!(!hosts.contains("127.0.0.1:27501"));
    }

    #[test]
    fn containerd_empty_config_path_counts_as_unset() {
        let td = tempfile::tempdir().unwrap();
        let e = env(td.path());
        let dir = td.path().join("etc/containerd");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("config.toml"),
            "version = 3\n[plugins.\"io.containerd.cri.v1.images\".registry]\n  config_path = ''\n",
        )
        .unwrap();
        run(Integration::Containerd, &e, &Opts::default(), false);
        let cfg = std::fs::read_to_string(dir.join("config.toml")).unwrap();
        assert!(cfg.contains("/etc/containerd/certs.d"), "{cfg}");
        assert!(dir.join("certs.d/_default/hosts.toml").exists());
    }

    #[test]
    fn containerd_fresh_and_per_registry() {
        let td = tempfile::tempdir().unwrap();
        let e = env(td.path());
        let o = Opts {
            registries: vec!["docker.io".into(), "ghcr.io".into()],
            ..Opts::default()
        };
        run(Integration::Containerd, &e, &o, false);
        let base = td.path().join("etc/containerd");
        let cfg = std::fs::read_to_string(base.join("config.toml")).unwrap();
        assert!(cfg.contains("io.containerd.grpc.v1.cri"));
        let d = std::fs::read_to_string(base.join("certs.d/docker.io/hosts.toml")).unwrap();
        assert!(d.contains("server = \"https://registry-1.docker.io\""));
        assert!(d.contains("capabilities"));
        assert!(base.join("certs.d/ghcr.io/hosts.toml").exists());
        run(Integration::Containerd, &e, &o, true);
        assert!(!base.join("certs.d/docker.io/hosts.toml").exists());
        assert!(!base.join("certs.d/_default/hosts.toml").exists());
    }

    #[test]
    fn podman_dropin_merge_and_undo() {
        let td = tempfile::tempdir().unwrap();
        let e = env(td.path());
        let o = Opts::default();
        let p = containers_dropin_path(&e, &o, false);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(
            &p,
            "[[registry]]\nlocation = \"docker.io\"\n[[registry.mirror]]\nlocation = \"mirror.corp\"\n",
        )
        .unwrap();
        run(Integration::Podman, &e, &o, false);
        let t = std::fs::read_to_string(&p).unwrap();
        assert!(t.contains("mirror.corp"));
        assert!(t.contains("127.0.0.1:27501/docker.io"));
        assert!(t.contains("127.0.0.1:27501/quay.io"));
        assert!(t.contains("insecure = true"));
        let v: toml_edit::DocumentMut = t.parse().unwrap();
        assert_eq!(v["registry"].as_array_of_tables().unwrap().len(), 4);
        assert!(plan(Integration::Podman, &e, &o, false).unwrap().is_noop());
        run(Integration::Podman, &e, &o, true);
        let t = std::fs::read_to_string(&p).unwrap();
        assert!(t.contains("mirror.corp"));
        assert!(!t.contains("127.0.0.1:27501"));
    }

    #[test]
    fn crio_uses_system_path_even_in_user_mode() {
        let td = tempfile::tempdir().unwrap();
        let e = env(td.path());
        let o = Opts {
            user: true,
            ..Opts::default()
        };
        run(Integration::Crio, &e, &o, false);
        assert!(td
            .path()
            .join("etc/containers/registries.conf.d/50-ubique.conf")
            .exists());
        run(Integration::Crio, &e, &o, true);
        assert!(!td
            .path()
            .join("etc/containers/registries.conf.d/50-ubique.conf")
            .exists());
    }

    #[test]
    fn llmman_mirrors_string_merge() {
        let td = tempfile::tempdir().unwrap();
        let e = env(td.path());
        let o = Opts {
            user: true,
            registries: vec!["docker.io".into()],
            ..Opts::default()
        };
        let p = llmman_config_path(&e, &o);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(
            &p,
            "[aliases]\ngemma4 = \"docker.io/ai/gemma4\"\n\n[registries.\"docker.io\"]\nmirrors = \"https://mirror.gcr.io\"\n",
        )
        .unwrap();
        run(Integration::Llmman, &e, &o, false);
        let t = std::fs::read_to_string(&p).unwrap();
        assert!(t.contains("[aliases]"));
        assert!(t.contains("mirrors = \"http://127.0.0.1:27501, https://mirror.gcr.io\""));
        run(Integration::Llmman, &e, &o, true);
        let t = std::fs::read_to_string(&p).unwrap();
        assert!(t.contains("mirrors = \"https://mirror.gcr.io\""));
        assert!(t.contains("gemma4"));
    }

    #[test]
    fn fwupd_policy_install_and_refuse_foreign() {
        let td = tempfile::tempdir().unwrap();
        let e = env(td.path());
        let o = Opts::default();
        run(Integration::Fwupd, &e, &o, false);
        assert_eq!(
            std::fs::read_to_string(dbus_policy_path(&e)).unwrap(),
            DBUS_POLICY
        );
        run(Integration::Fwupd, &e, &o, true);
        assert!(!dbus_policy_path(&e).exists());
        std::fs::create_dir_all(dbus_policy_path(&e).parent().unwrap()).unwrap();
        std::fs::write(dbus_policy_path(&e), "<busconfig/>").unwrap();
        assert!(plan(Integration::Fwupd, &e, &o, false).is_err());
        let mac = Env::under(td.path(), td.path(), "macos");
        assert!(plan(Integration::Fwupd, &mac, &o, false).is_err());
    }
}
