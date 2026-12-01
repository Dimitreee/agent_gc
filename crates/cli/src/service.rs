//! Auto mode as a login service: a LaunchAgent on macOS, a systemd user unit
//! on Linux, both running `agent-gc daemon`.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};

pub const LABEL: &str = "dev.agentgc.daemon";
pub const UNIT: &str = "agent-gc.service";

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Os {
    Mac,
    Linux,
}

impl Os {
    pub fn current() -> Os {
        if cfg!(target_os = "macos") {
            Os::Mac
        } else {
            Os::Linux
        }
    }
}

/// Runs system commands; a trait so tests can record them.
pub trait Runner {
    fn run(&self, prog: &str, args: &[&str]) -> Result<String>;
}

pub struct System;

impl Runner for System {
    fn run(&self, prog: &str, args: &[&str]) -> Result<String> {
        let out = Command::new(prog)
            .args(args)
            .output()
            .with_context(|| format!("running {prog}"))?;
        if !out.status.success() {
            bail!(
                "{prog} {}: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

/// Where the service lives and what it runs with.
pub struct Setup {
    pub os: Os,
    pub home: PathBuf,
    /// Agent GC's data dir: the log goes there.
    pub data: PathBuf,
    /// `$XDG_CONFIG_HOME`, if set.
    pub xdg_config: Option<PathBuf>,
    pub uid: u32,
    /// Environment the service gets: PATH and the agent variables.
    pub env: Vec<(String, String)>,
}

impl Setup {
    pub fn file(&self) -> PathBuf {
        match self.os {
            Os::Mac => self
                .home
                .join("Library/LaunchAgents")
                .join(format!("{LABEL}.plist")),
            Os::Linux => self
                .xdg_config
                .clone()
                .unwrap_or_else(|| self.home.join(".config"))
                .join("systemd/user")
                .join(UNIT),
        }
    }
    fn log(&self) -> PathBuf {
        self.data.join("daemon.log")
    }
}

/// Places a binary only passes through: package runner caches and
/// project-local installs.
const TRANSIENT: &[&str] = &[
    "/_npx/",
    "/node_modules/.bin",
    "/.pnpm-store/",
    "/pnpm/dlx",
    "/dlx-",
    "/.bun/install/cache",
    "/bunx-",
    "/target/debug",
    "/target/release",
];

/// A stable `agent-gc` on PATH: the brew or `npm -g` link, which survives
/// upgrades. A copy in a package runner's cache or a project does not count.
pub fn find_exe(path_var: Option<&str>) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    std::env::split_paths(path_var?)
        .map(|d| d.join("agent-gc"))
        .filter(|p| {
            let s = p.to_string_lossy();
            !TRANSIENT.iter().any(|t| s.contains(t))
        })
        .find(|p| {
            std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

pub fn plist(exe: &Path, s: &Setup) -> String {
    let env: String = s
        .env
        .iter()
        .map(|(k, v)| {
            format!(
                "\t\t<key>{}</key>\n\t\t<string>{}</string>\n",
                xml(k),
                xml(v)
            )
        })
        .collect();
    let log = xml(&s.log().display().to_string());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{LABEL}</string>
	<key>ProgramArguments</key>
	<array>
		<string>{}</string>
		<string>daemon</string>
	</array>
	<key>RunAtLoad</key>
	<true/>
	<key>KeepAlive</key>
	<dict>
		<key>SuccessfulExit</key>
		<false/>
	</dict>
	<key>ProcessType</key>
	<string>Background</string>
	<key>LowPriorityIO</key>
	<true/>
	<key>EnvironmentVariables</key>
	<dict>
{env}	</dict>
	<key>StandardOutPath</key>
	<string>{log}</string>
	<key>StandardErrorPath</key>
	<string>{log}</string>
</dict>
</plist>
"#,
        xml(&exe.display().to_string())
    )
}

fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

pub fn unit(exe: &Path, s: &Setup) -> String {
    let env: String = s
        .env
        .iter()
        .map(|(k, v)| {
            let kv = format!("{k}={v}").replace('%', "%%");
            format!("Environment={}\n", quote(&kv))
        })
        .collect();
    let log = s.log().display().to_string();
    format!(
        "[Unit]\nDescription=Agent GC: cleans what coding agents leave behind\n\n\
         [Service]\nExecStart={} daemon\nRestart=on-failure\nRestartSec=30\nNice=10\n\
         IOSchedulingClass=idle\n{env}StandardOutput=append:{log}\nStandardError=append:{log}\n\n\
         [Install]\nWantedBy=default.target\n",
        quote(&exe.display().to_string())
    )
}

/// Write the service and start it.
pub fn install(r: &dyn Runner, s: &Setup, exe: &Path) -> Result<PathBuf> {
    let file = s.file();
    std::fs::create_dir_all(file.parent().context("service path")?)?;
    std::fs::create_dir_all(&s.data)?;
    match s.os {
        Os::Mac => {
            std::fs::write(&file, plist(exe, s))?;
            // Replace a running one (after an upgrade, for instance).
            let _ = r.run("launchctl", &["bootout", &format!("gui/{}/{LABEL}", s.uid)]);
            r.run(
                "launchctl",
                &[
                    "bootstrap",
                    &format!("gui/{}", s.uid),
                    &file.display().to_string(),
                ],
            )?;
        }
        Os::Linux => {
            std::fs::write(&file, unit(exe, s))?;
            r.run("systemctl", &["--user", "daemon-reload"])?;
            r.run("systemctl", &["--user", "enable", "--now", UNIT])?;
        }
    }
    Ok(file)
}

/// Stop and remove the service. `false` when it was not installed.
pub fn uninstall(r: &dyn Runner, s: &Setup) -> Result<bool> {
    let file = s.file();
    if !file.exists() {
        return Ok(false);
    }
    match s.os {
        Os::Mac => {
            let _ = r.run("launchctl", &["bootout", &format!("gui/{}/{LABEL}", s.uid)]);
        }
        Os::Linux => {
            let _ = r.run("systemctl", &["--user", "disable", "--now", UNIT]);
        }
    }
    std::fs::remove_file(&file)?;
    if s.os == Os::Linux {
        let _ = r.run("systemctl", &["--user", "daemon-reload"]);
    }
    Ok(true)
}

#[derive(Debug, PartialEq)]
pub struct Status {
    pub installed: bool,
    pub running: bool,
}

pub fn status(r: &dyn Runner, s: &Setup) -> Status {
    let installed = s.file().exists();
    let running = installed
        && match s.os {
            Os::Mac => r
                .run("launchctl", &["print", &format!("gui/{}/{LABEL}", s.uid)])
                .is_ok_and(|o| o.contains("state = running")),
            Os::Linux => r
                .run("systemctl", &["--user", "is-active", UNIT])
                .is_ok_and(|o| o.trim() == "active"),
        };
    Status { installed, running }
}

/// The real machine.
pub fn setup(data: PathBuf) -> Result<Setup> {
    let home = PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?);
    let env = [
        "PATH",
        "CLAUDE_CONFIG_DIR",
        "CLAUDE_CODE_TMPDIR",
        "AGENT_GC_DATA_DIR",
    ]
    .iter()
    .filter_map(|k| std::env::var(k).ok().map(|v| (k.to_string(), v)))
    .collect();
    Ok(Setup {
        os: Os::current(),
        home,
        data,
        xdg_config: std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from),
        uid: unsafe { libc::getuid() },
        env,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[derive(Default)]
    struct Rec(RefCell<Vec<String>>);
    impl Runner for Rec {
        fn run(&self, prog: &str, args: &[&str]) -> Result<String> {
            self.0
                .borrow_mut()
                .push(format!("{prog} {}", args.join(" ")));
            Ok(String::new())
        }
    }

    fn setup(os: Os, home: &Path) -> Setup {
        Setup {
            os,
            home: home.to_path_buf(),
            data: home.join("data"),
            xdg_config: None,
            uid: 501,
            env: vec![("PATH".into(), "/opt/homebrew/bin:/usr/bin".into())],
        }
    }

    #[test]
    fn plist_points_at_path_binary() {
        let d = tempfile::tempdir().unwrap();
        let p = plist(
            Path::new("/opt/homebrew/bin/agent-gc"),
            &setup(Os::Mac, d.path()),
        );
        assert!(
            p.contains("<string>/opt/homebrew/bin/agent-gc</string>\n\t\t<string>daemon</string>")
        );
        assert!(p.contains("<key>PATH</key>"));
        assert!(p.contains("daemon.log"));
        assert!(p.contains("<key>SuccessfulExit</key>"));
    }

    #[test]
    fn unit_restarts_on_failure() {
        let d = tempfile::tempdir().unwrap();
        let u = unit(
            Path::new("/usr/local/bin/agent-gc"),
            &setup(Os::Linux, d.path()),
        );
        assert!(u.contains("ExecStart=\"/usr/local/bin/agent-gc\" daemon"));
        assert!(u.contains("Restart=on-failure"));
        assert!(u.contains("Environment=\"PATH=/opt/homebrew/bin:/usr/bin\""));
        assert!(u.contains("WantedBy=default.target"));
    }

    #[test]
    fn install_refuses_without_stable_path() {
        let d = tempfile::tempdir().unwrap();
        let npx = d.path().join(".npm/_npx/abc/node_modules/.bin");
        std::fs::create_dir_all(&npx).unwrap();
        let bin = npx.join("agent-gc");
        std::fs::write(&bin, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&bin, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        assert_eq!(find_exe(Some(npx.to_str().unwrap())), None);
        let local = d.path().join("proj/node_modules/.bin");
        std::fs::create_dir_all(&local).unwrap();
        std::fs::copy(&bin, local.join("agent-gc")).unwrap();
        assert_eq!(find_exe(Some(local.to_str().unwrap())), None);
        let stable = d.path().join("bin");
        std::fs::create_dir_all(&stable).unwrap();
        std::fs::copy(&bin, stable.join("agent-gc")).unwrap();
        let path = format!("{}:{}", npx.display(), stable.display());
        assert_eq!(find_exe(Some(&path)), Some(stable.join("agent-gc")));
    }

    #[test]
    fn install_runs_bootstrap() {
        let d = tempfile::tempdir().unwrap();
        let s = setup(Os::Mac, d.path());
        let r = Rec::default();
        let file = install(&r, &s, Path::new("/opt/homebrew/bin/agent-gc")).unwrap();
        assert!(file.ends_with("Library/LaunchAgents/dev.agentgc.daemon.plist"));
        assert!(file.exists());
        let log = r.0.borrow();
        assert_eq!(log[0], "launchctl bootout gui/501/dev.agentgc.daemon");
        assert_eq!(
            log[1],
            format!("launchctl bootstrap gui/501 {}", file.display())
        );
        drop(log);
        let s = setup(Os::Linux, d.path());
        let r = Rec::default();
        install(&r, &s, Path::new("/usr/bin/agent-gc")).unwrap();
        assert_eq!(
            *r.0.borrow(),
            [
                "systemctl --user daemon-reload",
                "systemctl --user enable --now agent-gc.service"
            ]
        );
    }

    #[test]
    fn off_when_not_installed_is_ok() {
        let d = tempfile::tempdir().unwrap();
        let r = Rec::default();
        assert!(!uninstall(&r, &setup(Os::Mac, d.path())).unwrap());
        assert!(r.0.borrow().is_empty());
        let s = setup(Os::Mac, d.path());
        install(&r, &s, Path::new("/x/agent-gc")).unwrap();
        assert!(uninstall(&r, &s).unwrap());
        assert!(!s.file().exists());
    }
}
