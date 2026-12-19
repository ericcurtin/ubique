use clap::{Parser, Subcommand};
use std::path::PathBuf;
use ubique::client::ControlClient;
use ubique::config::{detect_mode, Config, Mode};
use ubique::setup::{self, Env, Integration, Opts};
use ubique::util::human_bytes;

#[derive(Parser)]
#[command(
    name = "ubique",
    version,
    about = "A LAN content cache for firmware, container image layers and AI models"
)]
struct Cli {
    /// Configuration file (default: platform location, or $UBIQUE_CONFIG)
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// Machine-readable output
    #[arg(long, global = true)]
    json: bool,
    /// Use per-user locations even when running with administrator rights
    #[arg(long, global = true, conflicts_with = "system")]
    user: bool,
    /// Use system locations
    #[arg(long, global = true)]
    system: bool,
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the daemon in the foreground
    Daemon {
        /// Run under the Windows service control manager
        #[arg(long, hide = true)]
        service: bool,
    },
    /// List the items the daemon holds
    #[command(alias = "list")]
    Dump,
    /// Share a file with the LAN
    Publish {
        file: PathBuf,
        /// Seconds until the item expires (default 86400; 4294967295 never)
        max_age: Option<u32>,
        /// Delete after this many downloads (default 5; 0 unlimited)
        share_limit: Option<u32>,
        /// Do not share until the machine has rebooted
        #[arg(long)]
        next_reboot: bool,
    },
    /// Stop sharing an item
    Unpublish { hash: String },
    /// Show daemon status
    Status,
    /// Download a blob from the LAN by sha256 and verify it
    Fetch {
        sha256: String,
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Stop advertising and serving other machines (for metered links)
    Pause,
    /// Resume after pause
    Resume,
    /// Configuration helpers
    Config {
        #[command(subcommand)]
        what: ConfigCmd,
    },
    /// Configure a container client or fwupd to use ubique
    Setup {
        /// docker, containerd, podman, crio, llmman or fwupd
        integration: String,
        /// Print the change as a diff and do nothing
        #[arg(long)]
        dry_run: bool,
        /// Remove ubique's entries again
        #[arg(long)]
        undo: bool,
        /// Mirror address as the client reaches it
        #[arg(long)]
        mirror: Option<String>,
        /// Registry to cover (repeatable)
        #[arg(long = "registry")]
        registries: Vec<String>,
        /// Docker Desktop (macOS, Windows): the engine runs in a VM
        #[arg(long)]
        desktop: bool,
        /// Re-root absolute system paths under DIR (testing, containers)
        #[arg(long, hide = true)]
        root: Option<PathBuf>,
    },
    /// Check the integrations and the network
    Doctor {
        /// Skip checks that need the internet
        #[arg(long)]
        offline: bool,
    },
    /// Install the daemon as an operating system service
    Service {
        #[command(subcommand)]
        what: ServiceCmd,
    },
    /// Print the version
    Version,
}

#[derive(Subcommand)]
enum ConfigCmd {
    /// Print the effective configuration
    Show,
    /// Print where the configuration file is looked for
    Path,
}

#[derive(Subcommand)]
enum ServiceCmd {
    Install {
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        no_start: bool,
    },
    Uninstall {
        #[arg(long)]
        dry_run: bool,
    },
    Status,
}

fn fail(msg: impl std::fmt::Display) -> ! {
    eprintln!("ubique: {msg}");
    std::process::exit(1);
}

fn main() {
    let cli = Cli::parse();
    let mode = if cli.user {
        Mode::User
    } else if cli.system {
        Mode::System
    } else {
        detect_mode()
    };
    #[cfg(windows)]
    if let Cmd::Daemon { service: true } = &cli.command {
        if let Err(e) = ubique::winsvc::run(cli.config.clone()) {
            fail(e);
        }
        return;
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let code = rt.block_on(run(cli, mode));
    std::process::exit(code);
}

fn load(cli: &Cli, mode: Mode) -> (Config, PathBuf) {
    Config::load(cli.config.as_deref(), mode).unwrap_or_else(|e| fail(e))
}

fn print_json(v: &serde_json::Value) {
    println!("{}", serde_json::to_string_pretty(v).unwrap());
}

async fn run(cli: Cli, mode: Mode) -> i32 {
    match &cli.command {
        Cmd::Version => {
            if cli.json {
                print_json(&serde_json::json!({"version": env!("CARGO_PKG_VERSION")}));
            } else {
                println!("ubique {}", env!("CARGO_PKG_VERSION"));
            }
            0
        }
        Cmd::Daemon { .. } => {
            let (cfg, path) = load(&cli, mode);
            ubique::info!("configuration: {}", path.display());
            match ubique::daemon::run(cfg, mode, ubique::daemon::termination()).await {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("ubique: {e}");
                    1
                }
            }
        }
        Cmd::Config { what } => {
            let (cfg, path) = load(&cli, mode);
            match what {
                ConfigCmd::Path => println!("{}", path.display()),
                ConfigCmd::Show => {
                    if cli.json {
                        print_json(&serde_json::to_value(&cfg).unwrap());
                    } else {
                        println!(
                            "# effective configuration (file: {}, state dir: {})",
                            path.display(),
                            cfg.state_dir(mode).display()
                        );
                        print!("{}", cfg.to_toml());
                    }
                }
            }
            0
        }
        Cmd::Setup {
            integration,
            dry_run,
            undo,
            mirror,
            registries,
            desktop,
            root,
        } => {
            let (cfg, _) = load(&cli, mode);
            let Some(i) = Integration::parse(integration) else {
                fail(format!("unknown integration {integration:?}; choose docker, containerd, podman, crio, llmman or fwupd"));
            };
            let o = Opts {
                mirror: mirror
                    .clone()
                    .unwrap_or_else(|| ubique::doctor::client_mirror_addr(&cfg)),
                registries: if registries.is_empty() {
                    Opts::default().registries
                } else {
                    registries.clone()
                },
                desktop: *desktop,
                user: mode == Mode::User,
            };
            let env = match root {
                Some(r) => Env::under(r, &Env::host().home, std::env::consts::OS),
                None => Env::host(),
            };
            let plan = match setup::plan(i, &env, &o, *undo) {
                Ok(p) => p,
                Err(e) => fail(e),
            };
            let diff = setup::render(&plan, &env);
            if cli.json {
                print_json(&serde_json::json!({
                    "integration": i.name(),
                    "dry_run": dry_run,
                    "undo": undo,
                    "changes": plan.changes.iter().map(|c| serde_json::json!({
                        "path": c.path.display().to_string(),
                        "changed": c.before != c.after,
                    })).collect::<Vec<_>>(),
                    "diff": diff,
                    "restart": plan.restart,
                    "notes": plan.notes,
                }));
            } else {
                print!("{diff}");
            }
            if !*dry_run {
                match setup::apply(&plan) {
                    Ok(backups) => {
                        if !cli.json {
                            if plan.is_noop() {
                                println!(
                                    "nothing to change: already {}",
                                    if *undo { "removed" } else { "configured" }
                                );
                            }
                            for b in backups {
                                println!("backup: {}", b.display());
                            }
                        }
                    }
                    Err(e) => fail(e),
                }
            }
            if !cli.json {
                if *dry_run {
                    println!("(dry run: nothing was written)");
                }
                if !plan.is_noop() {
                    for r in &plan.restart {
                        println!("restart needed: {r}");
                    }
                }
                for n in &plan.notes {
                    println!("note: {n}");
                }
            }
            0
        }
        Cmd::Doctor { offline } => {
            let (cfg, _) = load(&cli, mode);
            let findings = ubique::doctor::run(&cfg, &cfg.state_dir(mode), *offline).await;
            if cli.json {
                print_json(&serde_json::to_value(&findings).unwrap());
            } else {
                print!("{}", ubique::doctor::render(&findings));
            }
            if findings.iter().any(|f| f.level == "fail") {
                1
            } else {
                0
            }
        }
        Cmd::Service { what } => service_cmd(&cli, mode, what),
        Cmd::Fetch { sha256, output } => fetch(&cli, mode, sha256, output.clone()).await,
        _ => control_cmd(&cli, mode).await,
    }
}

fn service_cmd(cli: &Cli, mode: Mode, what: &ServiceCmd) -> i32 {
    use ubique::service::*;
    let os = std::env::consts::OS;
    let user = mode == Mode::User;
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("ubique"));
    match what {
        ServiceCmd::Install { dry_run, no_start } => {
            let plan = install_plan(os, &exe, user, !*no_start).unwrap_or_else(|e| fail(e));
            for (p, text) in &plan.files {
                println!("# {}\n{text}", p.display());
            }
            for c in &plan.commands {
                println!("$ {}", c.join(" "));
            }
            if *dry_run {
                println!("(dry run: nothing was written)");
                return 0;
            }
            for (p, text) in &plan.files {
                if let Some(d) = p.parent() {
                    std::fs::create_dir_all(d)
                        .unwrap_or_else(|e| fail(format!("{}: {e}", d.display())));
                }
                std::fs::write(p, text).unwrap_or_else(|e| fail(format!("{}: {e}", p.display())));
            }
            for c in &plan.commands {
                match run_command(c) {
                    Ok(o) => print!("{o}"),
                    Err(e) => fail(e),
                }
            }
            let _ = cli;
            0
        }
        ServiceCmd::Uninstall { dry_run } => {
            let (cmds, files) = uninstall_plan(os, user).unwrap_or_else(|e| fail(e));
            for c in &cmds {
                println!("$ {}", c.join(" "));
            }
            for f in &files {
                println!("remove {}", f.display());
            }
            if *dry_run {
                return 0;
            }
            for c in &cmds {
                if let Err(e) = run_command(c) {
                    eprintln!("ubique: {e}");
                }
            }
            for f in files {
                let _ = std::fs::remove_file(f);
            }
            0
        }
        ServiceCmd::Status => {
            let c = status_command(os, user).unwrap_or_else(|e| fail(e));
            match run_command(&c) {
                Ok(o) => {
                    print!("{o}");
                    0
                }
                Err(e) => {
                    eprintln!("{e}");
                    3
                }
            }
        }
    }
}

fn control_client(cli: &Cli, mode: Mode) -> ControlClient {
    let (cfg, _) = load(cli, mode);
    ControlClient::from_config(&cfg, &cfg.state_dir(mode)).unwrap_or_else(|e| fail(e))
}

async fn control_cmd(cli: &Cli, mode: Mode) -> i32 {
    let c = control_client(cli, mode);
    let denied = |r: &ubique::client::ControlReply| {
        if r.status == hyper::StatusCode::UNAUTHORIZED {
            fail("the daemon refused the request: changing state needs the control token, which only the service account or an administrator can read (try with sudo / as Administrator)");
        }
    };
    match &cli.command {
        Cmd::Dump => {
            let r = c
                .request("GET", "/api/v1/items", None)
                .await
                .unwrap_or_else(|e| fail(e));
            let v = r.json().unwrap_or_else(|e| fail(e));
            if cli.json {
                print_json(&v);
                return 0;
            }
            for i in v.as_array().cloned().unwrap_or_default() {
                let origin = i["origin"].as_str().unwrap_or("");
                if origin == "published" {
                    println!(
                        "{} {} (max-age: {}, share-count: {}, share-limit: {})",
                        i["hash"].as_str().unwrap_or(""),
                        i["filename"].as_str().unwrap_or(""),
                        i["max_age"],
                        i["share_count"],
                        i["share_limit"]
                    );
                } else {
                    println!(
                        "{} {} ({}, {})",
                        i["hash"].as_str().unwrap_or(""),
                        i["filename"].as_str().unwrap_or(""),
                        origin,
                        human_bytes(i["size"].as_u64().unwrap_or(0))
                    );
                }
            }
            0
        }
        Cmd::Publish {
            file,
            max_age,
            share_limit,
            next_reboot,
        } => {
            let abs = std::fs::canonicalize(file)
                .unwrap_or_else(|e| fail(format!("{}: {e}", file.display())));
            let name = abs
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            let enc = |s: &str| {
                percent_encoding::utf8_percent_encode(s, percent_encoding::NON_ALPHANUMERIC)
                    .to_string()
            };
            let cmdline = std::env::args().collect::<Vec<_>>().join(" ");
            let mut q = format!("filename={}&cmdline={}", enc(&name), enc(&cmdline));
            if let Some(m) = max_age {
                q.push_str(&format!("&max_age={m}"));
            }
            if let Some(s) = share_limit {
                q.push_str(&format!("&share_limit={s}"));
            }
            if *next_reboot {
                q.push_str("&flags=2");
            }
            let r = c
                .request("PUT", &format!("/api/v1/items?{q}"), Some(&abs))
                .await
                .unwrap_or_else(|e| fail(e));
            denied(&r);
            if r.status == hyper::StatusCode::CONFLICT {
                if cli.json {
                    print_json(&serde_json::json!({"error": "already exists"}));
                } else {
                    println!("already published");
                }
                return 0;
            }
            if !r.status.is_success() {
                fail(format!("{}: {}", r.status, r.text()));
            }
            let v = r.json().unwrap_or_else(|e| fail(e));
            if cli.json {
                print_json(&v);
            } else {
                println!(
                    "{} {}",
                    v["hash"].as_str().unwrap_or(""),
                    v["filename"].as_str().unwrap_or("")
                );
            }
            0
        }
        Cmd::Unpublish { hash } => {
            let r = c
                .request(
                    "DELETE",
                    &format!("/api/v1/items/{}", hash.to_ascii_lowercase()),
                    None,
                )
                .await
                .unwrap_or_else(|e| fail(e));
            denied(&r);
            if !r.status.is_success() {
                fail(format!("{}: {}", r.status, r.text()));
            }
            if cli.json {
                print_json(&r.json().unwrap_or_default());
            } else {
                println!("unpublished {hash}");
            }
            0
        }
        Cmd::Pause | Cmd::Resume => {
            let pause = matches!(cli.command, Cmd::Pause);
            let r = c
                .request(
                    "POST",
                    if pause {
                        "/api/v1/pause"
                    } else {
                        "/api/v1/resume"
                    },
                    None,
                )
                .await
                .unwrap_or_else(|e| fail(e));
            denied(&r);
            if !r.status.is_success() {
                fail(format!("{}: {}", r.status, r.text()));
            }
            if cli.json {
                print_json(&r.json().unwrap_or_default());
            } else {
                println!(
                    "{}",
                    if pause {
                        "paused: not advertising, not serving other machines"
                    } else {
                        "resumed"
                    }
                );
            }
            0
        }
        Cmd::Status => {
            let r = c
                .request("GET", "/api/v1/status", None)
                .await
                .unwrap_or_else(|e| fail(e));
            let v = r.json().unwrap_or_else(|e| fail(e));
            if cli.json {
                print_json(&v);
                return 0;
            }
            let k = &v["counters"];
            println!(
                "ubique {} ({})",
                v["version"].as_str().unwrap_or(""),
                v["instance"].as_str().unwrap_or("")
            );
            println!(
                "state:            {}",
                if v["paused"].as_bool() == Some(true) {
                    "paused"
                } else {
                    "running"
                }
            );
            println!("peer port:        {}", v["peer_port"]);
            println!(
                "items:            {} ({}, cache {})",
                v["items"]["count"],
                human_bytes(v["items"]["bytes"].as_u64().unwrap_or(0)),
                human_bytes(v["items"]["cache_bytes"].as_u64().unwrap_or(0))
            );
            println!(
                "served to peers:  {}",
                human_bytes(k["bytes_served"].as_u64().unwrap_or(0))
            );
            println!(
                "from peers:       {}",
                human_bytes(k["bytes_from_peers"].as_u64().unwrap_or(0))
            );
            println!(
                "from registries:  {}",
                human_bytes(k["bytes_from_upstream"].as_u64().unwrap_or(0))
            );
            println!(
                "peers seen:       {}",
                v["peers"].as_array().map(|a| a.len()).unwrap_or(0)
            );
            for h in v["health"].as_array().cloned().unwrap_or_default() {
                println!(
                    "  {:<16} {:<5} {}",
                    h["name"].as_str().unwrap_or(""),
                    h["state"].as_str().unwrap_or(""),
                    h["detail"].as_str().unwrap_or("")
                );
            }
            0
        }
        _ => 2,
    }
}

async fn fetch(cli: &Cli, mode: Mode, sha: &str, output: Option<PathBuf>) -> i32 {
    use std::sync::Arc;
    use ubique::discovery::Discovery;
    use ubique::mdns::{Mdns, MdnsConfig};
    use ubique::peer_client::{ClientLimits, PeerFetcher};
    use ubique::store::Ingest;
    let Some(hash) = ubique::util::parse_digest(sha) else {
        fail("not a sha256 (64 hex characters, optionally prefixed sha256:)");
    };
    let (cfg, _) = load(cli, mode);
    let mut statics = cfg.discovery.static_peers.clone();
    statics.push(format!("127.0.0.1:{}", cfg.daemon.port));
    let discovery = Discovery::new(
        statics,
        std::time::Duration::from_secs(cfg.discovery.negative_ttl_secs),
        std::time::Duration::from_secs(cfg.discovery.peer_cooldown_secs),
        std::time::Duration::from_millis(cfg.discovery.lookup_timeout_ms),
    );
    if cfg.discovery.mdns {
        let mut mc = MdnsConfig::real(
            format!("Ubique-fetch-{}", ubique::util::random_hex(2)),
            0,
            cfg.discovery.mdns_port,
        );
        mc.advertise = false;
        match Mdns::start(mc, Arc::new(NoIndex)).await {
            Ok(m) => discovery.set_mdns(Arc::new(m)),
            Err(e) => eprintln!("ubique: mDNS unavailable ({e}); using static peers only"),
        }
    }
    let stats = Arc::new(ubique::stats::Stats::default());
    let fetcher = PeerFetcher {
        discovery,
        stats,
        limits: ClientLimits::default(),
    };
    let dest = output.unwrap_or_else(|| PathBuf::from(&hash));
    let max = cfg.daemon.max_item_size.0;
    let d2 = dest.clone();
    let h2 = hash.clone();
    let make = move || {
        let d = d2.clone();
        let h = h2.clone();
        async move { Ingest::begin_file(&h, d, max).await }
    };
    match fetcher.fetch(&hash, &hash, make, None, &|_| {}).await {
        Ok((meta, peer)) => {
            if cli.json {
                print_json(
                    &serde_json::json!({"hash": hash, "path": dest.display().to_string(), "size": meta.size, "peer": peer.addr.to_string()}),
                );
            } else {
                println!(
                    "{} bytes from {} -> {} (sha256 verified)",
                    meta.size,
                    peer.addr,
                    dest.display()
                );
            }
            0
        }
        Err(e) => {
            eprintln!("ubique: {e}");
            1
        }
    }
}

struct NoIndex;
impl ubique::mdns::HashIndex for NoIndex {
    fn has_prefix(&self, _: &str) -> bool {
        false
    }
}
