//! `install` and `uninstall`: the MCP registration plus the index service.
//!
//! The service is two units compiled in from packaging/: the socket
//! claude-conversation-search-index.socket, enabled under sockets.target, and
//! the .service it activates, which has no [Install] section of its own.
//! Two layouts:
//!
//! - Packaged: the running binary is /usr/bin/claude-conversation-search and
//!   the package shipped both units in /usr/lib/systemd/user/. Install only
//!   enables the socket, after removing units an earlier self-managed install
//!   wrote under the user's config dir, which would otherwise override the
//!   packaged ones.
//! - Self-managed: any other binary path. Install renders both units into
//!   $XDG_CONFIG_HOME/systemd/user/: the service with that path substituted,
//!   the socket with only the marker line added.
//!
//! A rendered unit starts with a marker comment. Uninstall deletes a user
//! unit only when it carries the marker, so a unit the user wrote by hand is
//! never removed.
//!
//! The order of systemctl calls is fixed in `install_calls` and
//! `uninstall_calls`. Install reloads, then runs `disable --now` on the
//! service before `enable --now` on the socket: systemd refuses to start a
//! socket whose service is already active, and this also takes a unit an
//! older install enabled under default.target off it. Nothing runs after
//! install until an MCP server connects. Uninstall runs `disable --now` on
//! both units, removes the marked files, then reloads.
//!
//! `install --standalone` writes `<index dir>/service-notice-off`, which
//! silences the MCP server's notice that the service is not running; an
//! install with the service removes it.
//!
//! The service keeps ConditionFileIsExecutable on its binary: once the binary
//! is removed, systemd skips the unit and leaves it inactive instead of
//! looping it through restarts into a failed state.
//!
//! When `systemctl --user` cannot reach a user manager, install warns and
//! finishes as standalone: the MCP registration already succeeded and is
//! useful alone. Any systemctl failure after that point is an error carrying
//! systemctl's stderr.

use anyhow::{Context, Result, bail};
use std::path::Path;
use std::process::Command;
use tracing::debug;

use crate::shared::service_notice_off_path;

const MCP_NAME: &str = "claude-conversation-search";

/// Register this binary with Claude Code, then set up the index service unless
/// `standalone` (always standalone off Linux).
pub fn install(project_scope: bool, standalone: bool, index_path: &Path) -> Result<()> {
    let exe = std::env::current_exe().context("getting the current executable path")?;
    let exe_path = exe
        .to_str()
        .with_context(|| format!("executable path {} is not UTF-8", exe.display()))?;
    let scope = scope_name(project_scope);

    // Nothing registered yet is the common case, so a failure here is not an error.
    match Command::new("claude")
        .args(["mcp", "remove", "-s", scope, MCP_NAME])
        .output()
    {
        Ok(out)
            if out
                .status
                .success() => {}
        Ok(out) => debug!("claude mcp remove exited with {}", out.status),
        Err(e) => return Err(e).context("running claude mcp remove"),
    }
    let status = Command::new("claude")
        .args(["mcp", "add", "-s", scope, MCP_NAME, exe_path])
        .status()
        .context("running claude mcp add")?;
    if !status.success() {
        bail!("claude mcp add failed with {status}");
    }
    println!("registered {exe_path} with Claude Code ({scope} scope)");

    if standalone {
        return set_service_notice_off(index_path, true);
    }
    #[cfg(target_os = "linux")]
    {
        systemd::install(&exe)?;
        set_service_notice_off(index_path, false)?;
    }
    Ok(())
}

/// Write or remove the marker silencing the MCP server's service notice.
fn set_service_notice_off(index_path: &Path, off: bool) -> Result<()> {
    let marker = service_notice_off_path(index_path);
    let result = if off {
        std::fs::create_dir_all(index_path).and_then(|()| std::fs::write(&marker, ""))
    } else {
        match std::fs::remove_file(&marker) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            removed => removed,
        }
    };
    result.with_context(|| format!("updating {}", marker.display()))
}

/// Undo `install`: the MCP registration, then the index service. The index
/// itself stays.
pub fn uninstall(project_scope: bool, index_path: &Path) -> Result<()> {
    let scope = scope_name(project_scope);
    let out = Command::new("claude")
        .args(["mcp", "remove", "-s", scope, MCP_NAME])
        .output()
        .context("running claude mcp remove")?;
    let mcp_result = if out
        .status
        .success()
    {
        println!("removed the Claude Code registration ({scope} scope)");
        Ok(())
    } else {
        Err(anyhow::anyhow!(
            "claude mcp remove failed with {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    };

    #[cfg(target_os = "linux")]
    systemd::uninstall()?;

    println!(
        "the index stays at {}; `claude-conversation-search cache clear` removes it",
        index_path.display()
    );
    mcp_result
}

fn scope_name(project_scope: bool) -> &'static str {
    if project_scope { "project" } else { "user" }
}

#[cfg(target_os = "linux")]
mod systemd {
    use anyhow::{Context, Result, bail};
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use crate::shared::SERVICE_UNIT;

    /// A unit file compiled in from packaging/.
    pub(super) struct Unit {
        pub(super) suffix: &'static str,
        pub(super) source: &'static str,
    }

    pub(super) const SERVICE: Unit = Unit {
        suffix: "service",
        source: include_str!("../../packaging/claude-conversation-search-index.service"),
    };
    pub(super) const SOCKET: Unit = Unit {
        suffix: "socket",
        source: include_str!("../../packaging/claude-conversation-search-index.socket"),
    };
    const UNITS: [Unit; 2] = [SOCKET, SERVICE];
    const PACKAGED_BIN: &str = "/usr/bin/claude-conversation-search";
    const PACKAGED_UNIT_DIR: &str = "/usr/lib/systemd/user";
    pub(super) const MARKER: &str = "# Written by `claude-conversation-search install`; \
         `claude-conversation-search uninstall` removes it.";

    impl Unit {
        fn name(&self) -> String {
            format!("{SERVICE_UNIT}.{}", self.suffix)
        }

        fn user_path(&self) -> Result<PathBuf> {
            let config = dirs::config_dir().context("locating the user config directory")?;
            Ok(config
                .join("systemd/user")
                .join(self.name()))
        }

        fn packaged_path(&self) -> PathBuf {
            Path::new(PACKAGED_UNIT_DIR).join(self.name())
        }

        /// This unit for a binary at `exe`, starting with the marker.
        pub(super) fn render(&self, exe: &Path) -> Result<String> {
            let path = exe
                .to_str()
                .with_context(|| format!("{} is not UTF-8", exe.display()))?;
            if !exe.is_absolute()
                || path.contains(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '\\'))
            {
                bail!(
                    "{path} cannot be written into a unit file unquoted; install the binary under a plain absolute path"
                );
            }
            // systemd expands % specifiers in ExecStart and conditions.
            let escaped = path.replace('%', "%%");
            Ok(format!(
                "{MARKER}\n{}",
                self.source
                    .replace(PACKAGED_BIN, &escaped)
            ))
        }
    }

    /// Whether the file at `path` is a unit `install` wrote. Missing reads as no.
    pub(super) fn written_by_install(path: &Path) -> Result<bool> {
        match std::fs::read_to_string(path) {
            Ok(text) => Ok(text
                .lines()
                .next()
                == Some(MARKER)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    fn systemctl<S: AsRef<str>>(args: &[S]) -> Result<()> {
        let args: Vec<&str> = args
            .iter()
            .map(AsRef::as_ref)
            .collect();
        let out = Command::new("systemctl")
            .arg("--user")
            .args(&args)
            .output()
            .with_context(|| format!("running systemctl --user {}", args.join(" ")))?;
        if !out
            .status
            .success()
        {
            bail!(
                "systemctl --user {} failed with {}: {}",
                args.join(" "),
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }

    /// Why the user manager cannot be used, if it cannot.
    fn user_manager_unavailable() -> Option<String> {
        systemctl(&["show-environment"])
            .err()
            .map(|e| format!("{e:#}"))
    }

    pub(super) fn install(exe: &Path) -> Result<()> {
        if let Some(reason) = user_manager_unavailable() {
            eprintln!(
                "warning: no systemd user manager ({reason}); installed without the index service"
            );
            return Ok(());
        }
        let packaged = exe == Path::new(PACKAGED_BIN)
            && UNITS
                .iter()
                .all(|unit| {
                    unit.packaged_path()
                        .exists()
                });
        let mut files = Vec::new();
        if packaged {
            for unit in &UNITS {
                let user_unit = unit.user_path()?;
                if written_by_install(&user_unit)? {
                    remove(&user_unit)?;
                    println!(
                        "removed {}, which would override the packaged unit",
                        user_unit.display()
                    );
                }
                files.push(unit.packaged_path());
            }
        } else {
            for unit in &UNITS {
                let user_unit = unit.user_path()?;
                if user_unit.exists() && !written_by_install(&user_unit)? {
                    bail!(
                        "{} exists and was not written by install; remove it or install with --standalone",
                        user_unit.display()
                    );
                }
            }
            for unit in &UNITS {
                let user_unit = unit.user_path()?;
                let dir = user_unit
                    .parent()
                    .context("unit path has no parent")?;
                std::fs::create_dir_all(dir)
                    .with_context(|| format!("creating {}", dir.display()))?;
                std::fs::write(&user_unit, unit.render(exe)?)
                    .with_context(|| format!("writing {}", user_unit.display()))?;
                files.push(user_unit);
            }
        }
        for call in install_calls() {
            systemctl(&call)?;
        }
        for file in &files {
            println!("using {}", file.display());
        }
        println!(
            "enabled {}, which starts the service when an MCP server connects; \
             `claude-conversation-search uninstall` undoes this",
            SOCKET.name()
        );
        Ok(())
    }

    /// The systemctl calls of install, in order. The service is stopped
    /// before the socket starts: systemd refuses a socket whose service runs.
    pub(super) fn install_calls() -> [Vec<String>; 3] {
        [
            vec!["daemon-reload".to_string()],
            vec!["disable".to_string(), "--now".to_string(), SERVICE.name()],
            vec!["enable".to_string(), "--now".to_string(), SOCKET.name()],
        ]
    }

    /// The call that stops and disables `units`, before their files go.
    pub(super) fn uninstall_call(units: &[&Unit]) -> Vec<String> {
        ["disable", "--now"]
            .map(str::to_string)
            .into_iter()
            .chain(
                units
                    .iter()
                    .map(|unit| unit.name()),
            )
            .collect()
    }

    fn remove(path: &Path) -> Result<()> {
        std::fs::remove_file(path).with_context(|| format!("removing {}", path.display()))
    }

    pub(super) fn uninstall() -> Result<()> {
        let mut ours = Vec::new();
        let mut known = Vec::new();
        for unit in &UNITS {
            let user_unit = unit.user_path()?;
            if written_by_install(&user_unit)? {
                ours.push(user_unit.clone());
            }
            // systemctl disable fails on a unit with no file, such as an older install's socket.
            if user_unit.exists()
                || unit
                    .packaged_path()
                    .exists()
            {
                known.push(unit);
            }
        }
        let manager = user_manager_unavailable();
        match &manager {
            Some(reason) => eprintln!(
                "warning: no systemd user manager ({reason}); the service was not stopped"
            ),
            None if !known.is_empty() => {
                systemctl(&uninstall_call(&known))?;
                let names: Vec<String> = known
                    .iter()
                    .map(|unit| unit.name())
                    .collect();
                println!("stopped and disabled {}", names.join(" "));
            }
            None => {}
        }
        for user_unit in &ours {
            remove(user_unit)?;
            println!("removed {}", user_unit.display());
        }
        if manager.is_none() && !ours.is_empty() {
            systemctl(&["daemon-reload"])?;
        }
        Ok(())
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::set_service_notice_off;
    use super::systemd::{
        MARKER, SERVICE, SOCKET, install_calls, uninstall_call, written_by_install,
    };
    use crate::shared::{SERVICE_UNIT, service_notice_off_path};
    use std::path::Path;

    #[test]
    fn standalone_silences_the_notice_and_an_install_with_the_service_restores_it() {
        let temp = crate::test_support::scratch_dir("notice-off");
        let index = temp
            .path()
            .join("idx");
        set_service_notice_off(&index, true).unwrap();
        assert!(service_notice_off_path(&index).exists());
        set_service_notice_off(&index, true).unwrap();
        set_service_notice_off(&index, false).unwrap();
        assert!(!service_notice_off_path(&index).exists());
        set_service_notice_off(&index, false).unwrap();
    }

    const SHIPPED: &str = SERVICE.source;

    #[test]
    fn rendered_socket_is_the_shipped_one_marked() {
        let unit = SOCKET
            .render(Path::new("/home/u/.local/bin/ccs"))
            .unwrap();
        assert_eq!(unit, format!("{MARKER}\n{}", SOCKET.source));
        assert!(
            !SOCKET
                .source
                .contains(MARKER)
        );
    }

    #[test]
    fn only_the_socket_is_enabled() {
        assert!(
            !SHIPPED
                .lines()
                .any(|line| line == "[Install]"),
            "{SHIPPED}"
        );
        assert!(
            SOCKET
                .source
                .contains("\n[Install]\nWantedBy=sockets.target\n")
        );
    }

    #[test]
    fn install_stops_the_service_before_starting_the_socket() {
        let calls = install_calls();
        let position = |call: &[&str]| {
            calls
                .iter()
                .position(|c| c == call)
                .unwrap_or_else(|| panic!("{call:?} not in {calls:?}"))
        };
        let service = format!("{SERVICE_UNIT}.service");
        let socket = format!("{SERVICE_UNIT}.socket");
        let reload = position(&["daemon-reload"]);
        let stop = position(&["disable", "--now", &service]);
        let start = position(&["enable", "--now", &socket]);
        assert!(reload < stop && stop < start, "{calls:?}");
    }

    #[test]
    fn uninstall_disables_every_unit_present() {
        assert_eq!(
            uninstall_call(&[&SOCKET, &SERVICE]),
            [
                "disable".to_string(),
                "--now".to_string(),
                format!("{SERVICE_UNIT}.socket"),
                format!("{SERVICE_UNIT}.service"),
            ]
        );
        assert_eq!(
            uninstall_call(&[&SERVICE])[2..],
            [format!("{SERVICE_UNIT}.service")]
        );
    }

    #[test]
    fn rendered_unit_names_the_binary_and_carries_the_marker() {
        let unit = SERVICE
            .render(Path::new("/home/u/.local/bin/ccs-50%"))
            .unwrap();
        assert_eq!(
            unit.lines()
                .next(),
            Some(MARKER)
        );
        assert!(unit.contains("\nExecStart=/home/u/.local/bin/ccs-50%% index watch\n"));
        assert!(unit.contains("\nConditionFileIsExecutable=/home/u/.local/bin/ccs-50%%\n"));
        assert!(!unit.contains("/usr/bin/"), "{unit}");
    }

    #[test]
    fn shipped_unit_is_the_packaged_one_unmarked() {
        assert!(!SHIPPED.contains(MARKER));
        assert!(SHIPPED.contains("\nExecStart=/usr/bin/claude-conversation-search index watch\n"));
        assert!(
            SHIPPED.contains("\nConditionFileIsExecutable=/usr/bin/claude-conversation-search\n")
        );
    }

    #[test]
    fn shipped_unit_restarts_cleanly_on_the_binary_replaced_status() {
        let status = crate::cli::watch::EXIT_BINARY_REPLACED;
        assert!(SHIPPED.contains(&format!("\nSuccessExitStatus={status}\n")));
        assert!(SHIPPED.contains(&format!("\nRestartForceExitStatus={status}\n")));
    }

    #[test]
    fn shipped_unit_does_not_restart_on_a_configuration_error() {
        let status = crate::cli::watch::EXIT_CONFIG;
        assert!(SHIPPED.contains(&format!("\nRestartPreventExitStatus={status}\n")));
    }

    #[test]
    fn a_path_systemd_would_split_is_refused() {
        assert!(
            SERVICE
                .render(Path::new("/home/u/my bin/ccs"))
                .is_err()
        );
        assert!(
            SERVICE
                .render(Path::new("relative/ccs"))
                .is_err()
        );
    }

    #[test]
    fn only_a_marked_unit_counts_as_written_by_install() {
        let temp = tempfile::TempDir::new().unwrap();
        let marked = temp
            .path()
            .join("marked.service");
        std::fs::write(
            &marked,
            SERVICE
                .render(Path::new("/opt/ccs"))
                .unwrap(),
        )
        .unwrap();
        let hand = temp
            .path()
            .join("hand.service");
        std::fs::write(&hand, SHIPPED).unwrap();
        assert!(written_by_install(&marked).unwrap());
        assert!(!written_by_install(&hand).unwrap());
        assert!(
            !written_by_install(
                &temp
                    .path()
                    .join("missing")
            )
            .unwrap()
        );
    }
}
