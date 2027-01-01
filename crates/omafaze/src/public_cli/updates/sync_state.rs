//! Session state detection, pre-build version/drift checks, deferred-sync
//! visibility, and bounded locking for automated shell plugin sync.

use std::collections::BTreeMap;
use std::env;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use rustix::fs::{FlockOperation, flock};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::diagnostics::drift;
use super::{BAR_PLUGIN_ID, Layout, manifest_version};

const LOCK_WAIT: Duration = Duration::from_secs(15);
const LOCK_POLL: Duration = Duration::from_millis(50);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SyncMode {
    Manual,
    Auto { login: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ShellStatus {
    NotRunning,
    Starting,
    Ready,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct GraphicalContext {
    pub(super) runtime_dir: PathBuf,
    pub(super) wayland_display: Option<String>,
    pub(super) hypr_sig: Option<String>,
    pub(super) omarchy_path: PathBuf,
    pub(super) shell: ShellStatus,
}

impl GraphicalContext {
    pub(super) fn cmd_envs(&self) -> Vec<(String, String)> {
        let mut envs = Vec::new();
        envs.push((
            "XDG_RUNTIME_DIR".into(),
            self.runtime_dir.to_string_lossy().into_owned(),
        ));
        if let Some(wd) = &self.wayland_display {
            envs.push(("WAYLAND_DISPLAY".into(), wd.clone()));
        }
        if let Some(sig) = &self.hypr_sig {
            envs.push(("HYPRLAND_INSTANCE_SIGNATURE".into(), sig.clone()));
        }
        envs.push((
            "OMARCHY_PATH".into(),
            self.omarchy_path.to_string_lossy().into_owned(),
        ));
        envs
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum SessionKind {
    Headless,
    GraphicalUnlocked(GraphicalContext),
    GraphicalLocked(GraphicalContext),
    GraphicalLockUnknown(GraphicalContext),
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(super) struct DeferredSync {
    pub(super) deferred_reason: String,
    pub(super) installed_version: Option<String>,
    pub(super) package_version: Option<String>,
    pub(super) drifted_files: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::public_cli) struct PluginSyncSummary {
    pub(in crate::public_cli) plugin_installed: bool,
    pub(in crate::public_cli) pending: bool,
    pub(in crate::public_cli) installed_version: Option<String>,
    pub(in crate::public_cli) package_version: Option<String>,
    pub(in crate::public_cli) bar_stale: bool,
    pub(in crate::public_cli) drifted_files: Vec<String>,
    pub(in crate::public_cli) deferred_reason: Option<String>,
}

/// Snapshot of runtime signals used to classify the active UID session cleanly.
/// Abstracted cleanly so both production and isolated tests share exact decision logic.
#[derive(Clone, Debug, Default)]
pub(super) struct UidRuntimeSignals {
    pub(super) runtime_dir: PathBuf,
    pub(super) env_wayland: Option<String>,
    pub(super) env_hypr_sig: Option<String>,
    pub(super) env_omarchy_path: Option<PathBuf>,
    pub(super) systemd_env: BTreeMap<String, String>,
    pub(super) graphical_target_active: bool,
    pub(super) wayland_sockets: Vec<String>,
    pub(super) hypr_socket_dirs: Vec<String>,
    pub(super) hyprctl_instances: Vec<(String, Option<String>)>,
    pub(super) quickshell_omarchy_running: bool,
    pub(super) shell_ping_ok: Option<bool>,
    pub(super) lock_probe_exit: Option<i32>,
}

pub(super) fn parse_systemd_env(raw: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for line in raw.lines() {
        if let Some((k, v)) = line.split_once('=') {
            map.insert(k.trim().to_owned(), v.trim().to_owned());
        }
    }
    map
}

pub(super) fn resolve_runtime_dir() -> PathBuf {
    if let Some(dir) = env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute() && p.is_dir())
    {
        return dir;
    }
    let uid = rustix::process::getuid().as_raw();
    PathBuf::from(format!("/run/user/{uid}"))
}

fn scan_wayland_sockets(runtime_dir: &Path) -> Vec<String> {
    let mut sockets = Vec::new();
    let Ok(entries) = fs::read_dir(runtime_dir) else {
        return sockets;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("wayland-")
            && !name.ends_with(".lock")
            && entry
                .file_type()
                .is_ok_and(|ft| ft.is_socket())
        {
            sockets.push(name.into_owned());
        }
    }
    sockets.sort();
    sockets
}

fn scan_hypr_socket_dirs(runtime_dir: &Path) -> Vec<String> {
    let hypr_root = runtime_dir.join("hypr");
    let Ok(entries) = fs::read_dir(hypr_root) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !entry.file_type().is_ok_and(|ft| ft.is_dir()) {
            continue;
        }
        if path.join(".socket.sock").exists() || path.join(".socket2.sock").exists() {
            let mtime = entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok());
            found.push((mtime, entry.file_name().to_string_lossy().into_owned()));
        }
    }
    found.sort_by_key(|a| std::cmp::Reverse(a.0));
    found.into_iter().map(|(_, name)| name).collect()
}

fn run_with_envs(program: &str, args: &[&str], envs: &[(String, String)]) -> Option<std::process::Output> {
    let mut cmd = Command::new("timeout");
    cmd.arg("2").arg(program).args(args);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.stdin(Stdio::null()).output().ok()
}

fn parse_hyprctl_instances(raw: &str) -> Vec<(String, Option<String>)> {
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let inst = item.get("instance").and_then(Value::as_str)?.to_owned();
            let sock = item
                .get("wl_socket")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            Some((inst, sock))
        })
        .collect()
}

fn parse_quickshell_omarchy(raw: &str) -> bool {
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(raw) else {
        return false;
    };
    items.iter().any(|item| {
        item.get("config_path")
            .and_then(Value::as_str)
            .is_some_and(|p| p.ends_with("/shell/shell.qml"))
    })
}

pub(super) fn collect_uid_signals() -> UidRuntimeSignals {
    let runtime_dir = resolve_runtime_dir();
    let base_envs = vec![(
        "XDG_RUNTIME_DIR".to_string(),
        runtime_dir.to_string_lossy().into_owned(),
    )];
    let systemd_env = run_with_envs("systemctl", &["--user", "show-environment"], &base_envs)
        .filter(|o| o.status.success())
        .map(|o| parse_systemd_env(&String::from_utf8_lossy(&o.stdout)))
        .unwrap_or_default();
    let graphical_target_active =
        run_with_envs("systemctl", &["--user", "is-active", "--quiet", "graphical-session.target"], &base_envs)
            .is_some_and(|o| o.status.success());
    let wayland_sockets = scan_wayland_sockets(&runtime_dir);
    let hypr_socket_dirs = scan_hypr_socket_dirs(&runtime_dir);

    let hyprctl_instances = run_with_envs("hyprctl", &["instances", "-j"], &base_envs)
        .filter(|o| o.status.success())
        .map(|o| parse_hyprctl_instances(&String::from_utf8_lossy(&o.stdout)))
        .unwrap_or_default();

    let quickshell_omarchy_running = run_with_envs("quickshell", &["list", "-a", "-j"], &base_envs)
        .filter(|o| o.status.success())
        .is_some_and(|o| parse_quickshell_omarchy(&String::from_utf8_lossy(&o.stdout)));

    let mut sigs = UidRuntimeSignals {
        runtime_dir,
        env_wayland: env::var("WAYLAND_DISPLAY").ok().filter(|s| !s.is_empty()),
        env_hypr_sig: env::var("HYPRLAND_INSTANCE_SIGNATURE")
            .ok()
            .filter(|s| !s.is_empty()),
        env_omarchy_path: env::var_os("OMARCHY_PATH")
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty()),
        systemd_env,
        graphical_target_active,
        wayland_sockets,
        hypr_socket_dirs,
        hyprctl_instances,
        quickshell_omarchy_running,
        shell_ping_ok: None,
        lock_probe_exit: None,
    };

    if has_graphical_evidence(&sigs) {
        let ctx = build_graphical_context(&sigs);
        let envs = ctx.cmd_envs();
        sigs.lock_probe_exit =
            run_with_envs("omarchy-hyprland-session-locked", &[], &envs)
                .and_then(|o| o.status.code());
        sigs.shell_ping_ok = Some(
            run_with_envs("omarchy-shell", &["shell", "ping"], &envs)
                .is_some_and(|o| o.status.success()),
        );
    }

    sigs
}

pub(super) fn has_graphical_evidence(sigs: &UidRuntimeSignals) -> bool {
    sigs.env_wayland.is_some()
        || sigs.env_hypr_sig.is_some()
        || sigs.systemd_env.contains_key("WAYLAND_DISPLAY")
        || sigs.systemd_env.contains_key("HYPRLAND_INSTANCE_SIGNATURE")
        || sigs.graphical_target_active
        || !sigs.wayland_sockets.is_empty()
        || !sigs.hypr_socket_dirs.is_empty()
        || !sigs.hyprctl_instances.is_empty()
        || sigs.quickshell_omarchy_running
}

fn build_graphical_context(sigs: &UidRuntimeSignals) -> GraphicalContext {
    let hypr_sig = sigs
        .env_hypr_sig
        .clone()
        .or_else(|| {
            sigs.hyprctl_instances
                .first()
                .map(|(inst, _)| inst.clone())
        })
        .or_else(|| sigs.systemd_env.get("HYPRLAND_INSTANCE_SIGNATURE").cloned())
        .or_else(|| sigs.hypr_socket_dirs.first().cloned());

    let wayland_display = sigs
        .env_wayland
        .clone()
        .or_else(|| {
            sigs.hyprctl_instances
                .first()
                .and_then(|(_, sock)| sock.clone())
        })
        .or_else(|| sigs.systemd_env.get("WAYLAND_DISPLAY").cloned())
        .or_else(|| sigs.wayland_sockets.first().cloned());

    let omarchy_path = sigs
        .systemd_env
        .get("OMARCHY_PATH")
        .map(PathBuf::from)
        .or_else(|| sigs.env_omarchy_path.clone())
        .unwrap_or_else(|| PathBuf::from("/usr/share/omarchy"));

    let shell = match (sigs.shell_ping_ok, sigs.quickshell_omarchy_running) {
        (Some(true), _) => ShellStatus::Ready,
        (Some(false) | None, true) => ShellStatus::Starting,
        (Some(false) | None, false) => ShellStatus::NotRunning,
    };

    GraphicalContext {
        runtime_dir: sigs.runtime_dir.clone(),
        wayland_display,
        hypr_sig,
        omarchy_path,
        shell,
    }
}

pub(super) fn classify_session(sigs: &UidRuntimeSignals) -> SessionKind {
    if !has_graphical_evidence(sigs) {
        return SessionKind::Headless;
    }
    let ctx = build_graphical_context(sigs);
    match sigs.lock_probe_exit {
        Some(0) => SessionKind::GraphicalLocked(ctx),
        Some(1) => SessionKind::GraphicalUnlocked(ctx),
        // Exit 2 (undetermined), missing helper, or timeout must defer safely
        // rather than treating lock state as unlocked and risking live plugins.
        _ => SessionKind::GraphicalLockUnknown(ctx),
    }
}

pub(super) fn flock_bounded(lock_file: &File) -> io::Result<()> {
    let start = Instant::now();
    loop {
        match flock(lock_file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => return Ok(()),
            Err(rustix::io::Errno::WOULDBLOCK) if start.elapsed() < LOCK_WAIT => {
                thread::sleep(LOCK_POLL);
            }
            Err(err) => return Err(err.into()),
        }
    }
}

pub(super) fn cleanup_stale_staging(config_dir: &Path) {
    let Ok(entries) = fs::read_dir(config_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if (name.starts_with(".omafaze-candidate.") || name.starts_with(".omafaze-bar."))
            && entry.file_type().is_ok_and(|ft| ft.is_dir())
        {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

fn default_state_file() -> Option<PathBuf> {
    env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| {
            env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .map(|home| home.join(".local/state"))
        })
        .map(|base| base.join("omafaze/plugin-sync-state.json"))
}

pub(super) fn resolve_deferred_file(layout: &Layout) -> Option<PathBuf> {
    layout.state_file.clone().or_else(default_state_file)
}

pub(super) fn record_deferred(
    layout: &Layout,
    reason: &str,
    summary: &PluginSyncSummary,
) {
    let Some(path) = resolve_deferred_file(layout) else {
        return;
    };
    let Some(parent) = path.parent() else {
        return;
    };
    if fs::create_dir_all(parent).is_err() {
        return;
    }
    let payload = DeferredSync {
        deferred_reason: reason.to_owned(),
        installed_version: summary.installed_version.clone(),
        package_version: summary.package_version.clone(),
        drifted_files: summary.drifted_files.clone(),
    };
    if let Ok(json) = serde_json::to_vec(&payload)
        && let Ok(mut tmp) = tempfile::NamedTempFile::new_in(parent)
    {
        use std::io::Write as _;
        if tmp.write_all(&json).is_ok() {
            let _ = tmp.persist(path);
        }
    }
}

pub(super) fn clear_deferred(layout: &Layout) {
    if let Some(path) = resolve_deferred_file(layout) {
        let _ = fs::remove_file(path);
    }
}

pub(super) fn read_deferred(layout: &Layout) -> Option<DeferredSync> {
    let path = resolve_deferred_file(layout)?;
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub(in crate::public_cli) fn bar_widget_needs_sync(layout: &Layout) -> bool {
    let src = &layout.bar_source;
    let dst = layout.config_dir.join("plugins").join(BAR_PLUGIN_ID);
    if !dst.is_dir() || !src.is_dir() {
        return false;
    }
    let prefix_str = layout.omafaze_prefix.to_string_lossy();
    for name in ["manifest.json", "BarWidget.qml", "FaceGlyph.qml"] {
        let Ok(raw) = fs::read_to_string(src.join(name)) else {
            continue;
        };
        let rendered = raw.replace("@PREFIX@", &prefix_str);
        if fs::read_to_string(dst.join(name)).ok().as_deref() != Some(rendered.as_str()) {
            return true;
        }
    }
    false
}

pub(in crate::public_cli) fn plugin_sync_status(layout: &Layout) -> PluginSyncSummary {
    let pkg_version = manifest_version(&layout.source.join("manifest.json"));
    let installed_version = manifest_version(&layout.installed.join("manifest.json"));
    let plugin_installed = matches!(fs::symlink_metadata(&layout.installed), Ok(m) if m.is_dir());
    let drifted_files = if plugin_installed {
        let meta = layout.installed.join("upstream.json");
        if meta.is_file() {
            drift(&meta).unwrap_or_else(|_| vec!["upstream.json".into()])
        } else {
            vec!["upstream.json".into()]
        }
    } else {
        Vec::new()
    };
    let bar_stale = bar_widget_needs_sync(layout);
    let version_mismatch = match (&pkg_version, &installed_version) {
        (Some(pkg), Some(inst)) => pkg != inst,
        (Some(_), None) if plugin_installed => true,
        _ => false,
    };
    let pending = plugin_installed && (version_mismatch || !drifted_files.is_empty() || bar_stale);
    let deferred_reason = if pending {
        read_deferred(layout).map(|d| d.deferred_reason)
    } else {
        clear_deferred(layout);
        None
    };

    PluginSyncSummary {
        plugin_installed,
        pending,
        installed_version,
        package_version: pkg_version,
        bar_stale,
        drifted_files,
        deferred_reason,
    }
}

pub(super) fn systemd_user_enable_best_effort() {
    let _ = super::quietly(
        "systemctl",
        &[
            "--user",
            "enable",
            "--now",
            "omafaze-plugin-sync.path",
        ],
    );
    let _ = super::quietly(
        "systemctl",
        &["--user", "enable", "omafaze-plugin-login-sync.service"],
    );
}

pub(super) fn check_uid_graphical_alive_for_lock_recheck(ctx: &GraphicalContext) -> bool {
    run_with_envs("omarchy-hyprland-session-locked", &[], &ctx.cmd_envs())
        .is_some_and(|o| o.status.code() == Some(0))
}

/// Ensure root-less socket / directory checks don't panic when checking runtime dir.
#[allow(dead_code)]
fn _socket_uid(path: &Path) -> Option<u32> {
    fs::symlink_metadata(path).ok().map(|m| m.uid())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_treats_missing_wayland_display_alone_as_headless() {
        let mut sigs = UidRuntimeSignals::default();
        assert_eq!(classify_session(&sigs), SessionKind::Headless);

        // Even with WAYLAND_DISPLAY=None and HYPRLAND_INSTANCE_SIGNATURE=None in
        // caller env (SSH / TTY), an active Hyprland socket dir means graphical.
        sigs.hypr_socket_dirs = vec!["1234_abcd".into()];
        sigs.lock_probe_exit = Some(1);
        assert!(matches!(
            classify_session(&sigs),
            SessionKind::GraphicalUnlocked(_)
        ));
    }

    #[test]
    fn lock_status_unknown_or_locked_both_defer() {
        let mut sigs = UidRuntimeSignals {
            wayland_sockets: vec!["wayland-1".into()],
            ..Default::default()
        };
        sigs.lock_probe_exit = Some(0);
        assert!(matches!(
            classify_session(&sigs),
            SessionKind::GraphicalLocked(_)
        ));

        sigs.lock_probe_exit = Some(2);
        assert!(matches!(
            classify_session(&sigs),
            SessionKind::GraphicalLockUnknown(_)
        ));

        sigs.lock_probe_exit = None;
        assert!(matches!(
            classify_session(&sigs),
            SessionKind::GraphicalLockUnknown(_)
        ));
    }

    #[test]
    fn distinguishes_shell_ready_starting_and_not_running() {
        let mut sigs = UidRuntimeSignals {
            graphical_target_active: true,
            lock_probe_exit: Some(1),
            ..Default::default()
        };
        sigs.quickshell_omarchy_running = false;
        sigs.shell_ping_ok = Some(false);
        match classify_session(&sigs) {
            SessionKind::GraphicalUnlocked(ctx) => assert_eq!(ctx.shell, ShellStatus::NotRunning),
            other => panic!("unexpected: {other:?}"),
        }

        sigs.quickshell_omarchy_running = true;
        sigs.shell_ping_ok = Some(false);
        match classify_session(&sigs) {
            SessionKind::GraphicalUnlocked(ctx) => assert_eq!(ctx.shell, ShellStatus::Starting),
            other => panic!("unexpected: {other:?}"),
        }

        sigs.shell_ping_ok = Some(true);
        match classify_session(&sigs) {
            SessionKind::GraphicalUnlocked(ctx) => assert_eq!(ctx.shell, ShellStatus::Ready),
            other => panic!("unexpected: {other:?}"),
        }
    }
}
