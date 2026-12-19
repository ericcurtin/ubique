//! Run ubique as an operating system service: systemd (Linux), launchd (macOS), the
//! service control manager (Windows).

use std::path::{Path, PathBuf};
use std::process::Command;

pub const LAUNCHD_LABEL: &str = "org.ubique.daemon";

pub fn systemd_unit(exe: &Path, user: bool) -> String {
    let state = if user { "" } else { "StateDirectory=ubique\n" };
    let wanted = if user {
        "default.target"
    } else {
        "multi-user.target"
    };
    let hardening = if user {
        ""
    } else {
        "NoNewPrivileges=yes\nProtectHome=read-only\nPrivateTmp=yes\nProtectKernelTunables=yes\nProtectControlGroups=yes\n"
    };
    format!(
        "[Unit]\nDescription=ubique LAN content cache\nDocumentation=https://github.com/ericcurtin/ubique\n\
         After=network-online.target\nWants=network-online.target\n\n\
         [Service]\nType=simple\nExecStart={} daemon\nRestart=on-failure\nRestartSec=5\n\
         {state}{hardening}\n[Install]\nWantedBy={wanted}\n",
        exe.display()
    )
}

pub fn launchd_plist(exe: &Path, user: bool) -> String {
    let log = if user {
        home().join("Library/Logs/ubique.log").display().to_string()
    } else {
        "/var/log/ubique.log".to_string()
    };
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n<dict>\n\
         \t<key>Label</key><string>{LAUNCHD_LABEL}</string>\n\
         \t<key>ProgramArguments</key>\n\t<array><string>{}</string><string>daemon</string></array>\n\
         \t<key>RunAtLoad</key><true/>\n\t<key>KeepAlive</key><true/>\n\
         \t<key>StandardErrorPath</key><string>{log}</string>\n\
         \t<key>StandardOutPath</key><string>{log}</string>\n\
         </dict>\n</plist>\n",
        exe.display()
    )
}

#[derive(Debug, Clone)]
pub struct ServicePlan {
    pub files: Vec<(PathBuf, String)>,
    /// Commands to run after writing the files, as argv vectors.
    pub commands: Vec<Vec<String>>,
}

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_default()
}

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

pub fn install_plan(os: &str, exe: &Path, user: bool, start: bool) -> Result<ServicePlan, String> {
    match os {
        "linux" => {
            let (path, ctl): (PathBuf, Vec<&str>) = if user {
                (
                    home().join(".config/systemd/user/ubique.service"),
                    vec!["systemctl", "--user"],
                )
            } else {
                (
                    PathBuf::from("/etc/systemd/system/ubique.service"),
                    vec!["systemctl"],
                )
            };
            let mut commands = vec![];
            let mut c = ctl.clone();
            c.push("daemon-reload");
            commands.push(s(&c));
            let mut c = ctl.clone();
            c.extend(if start {
                ["enable", "--now", "ubique.service"]
            } else {
                ["enable", "ubique.service", ""]
            });
            c.retain(|x| !x.is_empty());
            commands.push(s(&c));
            Ok(ServicePlan {
                files: vec![(path, systemd_unit(exe, user))],
                commands,
            })
        }
        "macos" => {
            let path = if user {
                home()
                    .join("Library/LaunchAgents")
                    .join(format!("{LAUNCHD_LABEL}.plist"))
            } else {
                PathBuf::from("/Library/LaunchDaemons").join(format!("{LAUNCHD_LABEL}.plist"))
            };
            let domain = if user {
                format!("gui/{}", uid_string())
            } else {
                "system".to_string()
            };
            let mut commands = vec![];
            if start {
                commands.push(vec![
                    "launchctl".into(),
                    "bootstrap".into(),
                    domain,
                    path.display().to_string(),
                ]);
            }
            Ok(ServicePlan {
                files: vec![(path, launchd_plist(exe, user))],
                commands,
            })
        }
        "windows" => {
            let bin = format!("\"{}\" daemon --service", exe.display());
            let mut commands = vec![vec![
                "sc.exe".into(),
                "create".into(),
                "ubique".into(),
                "binPath=".into(),
                bin,
                "start=".into(),
                "auto".into(),
                "DisplayName=".into(),
                "ubique LAN content cache".into(),
            ]];
            if start {
                commands.push(s(&["sc.exe", "start", "ubique"]));
            }
            Ok(ServicePlan {
                files: vec![],
                commands,
            })
        }
        other => Err(format!("services are not supported on {other}")),
    }
}

pub fn uninstall_plan(os: &str, user: bool) -> Result<(Vec<Vec<String>>, Vec<PathBuf>), String> {
    match os {
        "linux" => {
            let (path, ctl): (PathBuf, Vec<&str>) = if user {
                (
                    home().join(".config/systemd/user/ubique.service"),
                    vec!["systemctl", "--user"],
                )
            } else {
                (
                    PathBuf::from("/etc/systemd/system/ubique.service"),
                    vec!["systemctl"],
                )
            };
            let mut a = ctl.clone();
            a.extend(["disable", "--now", "ubique.service"]);
            let mut b = ctl.clone();
            b.push("daemon-reload");
            Ok((vec![s(&a), s(&b)], vec![path]))
        }
        "macos" => {
            let path = if user {
                home()
                    .join("Library/LaunchAgents")
                    .join(format!("{LAUNCHD_LABEL}.plist"))
            } else {
                PathBuf::from("/Library/LaunchDaemons").join(format!("{LAUNCHD_LABEL}.plist"))
            };
            let domain = if user {
                format!("gui/{}", uid_string())
            } else {
                "system".to_string()
            };
            Ok((
                vec![vec![
                    "launchctl".into(),
                    "bootout".into(),
                    format!("{domain}/{LAUNCHD_LABEL}"),
                ]],
                vec![path],
            ))
        }
        "windows" => Ok((
            vec![
                s(&["sc.exe", "stop", "ubique"]),
                s(&["sc.exe", "delete", "ubique"]),
            ],
            vec![],
        )),
        other => Err(format!("services are not supported on {other}")),
    }
}

pub fn status_command(os: &str, user: bool) -> Result<Vec<String>, String> {
    match os {
        "linux" => Ok(if user {
            s(&[
                "systemctl",
                "--user",
                "status",
                "ubique.service",
                "--no-pager",
            ])
        } else {
            s(&["systemctl", "status", "ubique.service", "--no-pager"])
        }),
        "macos" => {
            let domain = if user {
                format!("gui/{}", uid_string())
            } else {
                "system".to_string()
            };
            Ok(vec![
                "launchctl".into(),
                "print".into(),
                format!("{domain}/{LAUNCHD_LABEL}"),
            ])
        }
        "windows" => Ok(s(&["sc.exe", "query", "ubique"])),
        other => Err(format!("services are not supported on {other}")),
    }
}

fn uid_string() -> String {
    #[cfg(unix)]
    {
        unsafe { libc::geteuid() }.to_string()
    }
    #[cfg(not(unix))]
    {
        "0".to_string()
    }
}

pub fn run_command(argv: &[String]) -> Result<String, String> {
    let out = Command::new(&argv[0])
        .args(&argv[1..])
        .output()
        .map_err(|e| format!("{}: {e}", argv[0]))?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if out.status.success() {
        Ok(text)
    } else {
        Err(format!("{} failed: {}", argv.join(" "), text.trim()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_and_plist_mention_the_binary() {
        let exe = Path::new("/usr/local/bin/ubique");
        let u = systemd_unit(exe, false);
        assert!(u.contains("ExecStart=/usr/local/bin/ubique daemon"));
        assert!(u.contains("WantedBy=multi-user.target"));
        assert!(systemd_unit(exe, true).contains("WantedBy=default.target"));
        let p = launchd_plist(exe, false);
        assert!(p.contains("<string>/usr/local/bin/ubique</string>"));
        assert!(p.contains(LAUNCHD_LABEL));
    }

    #[test]
    fn plans_per_os() {
        let exe = Path::new("/opt/ubique");
        let l = install_plan("linux", exe, false, true).unwrap();
        assert_eq!(
            l.files[0].0,
            PathBuf::from("/etc/systemd/system/ubique.service")
        );
        assert!(l
            .commands
            .iter()
            .any(|c| c.join(" ") == "systemctl enable --now ubique.service"));
        let m = install_plan("macos", exe, false, true).unwrap();
        assert!(m.commands[0]
            .join(" ")
            .starts_with("launchctl bootstrap system"));
        let w = install_plan("windows", Path::new("C:\\ubique.exe"), false, true).unwrap();
        assert!(w.commands[0].join(" ").contains("sc.exe create ubique"));
        assert!(install_plan("plan9", exe, false, true).is_err());
    }
}
