//! Omarchy's user-side handover. Building, validating, publishing and
//! recovering a plugin never change PAM or the greeter's auth stack.

mod diagnostics;
mod sync_state;

pub(super) use diagnostics::doctor;
pub(in crate::public_cli) use sync_state::plugin_sync_status;
use sync_state::{
    GraphicalContext, SessionKind, ShellStatus, SyncMode, check_uid_graphical_alive_for_lock_recheck,
    classify_session, cleanup_stale_staging, clear_deferred, collect_uid_signals, flock_bounded,
    record_deferred, systemd_user_enable_best_effort,
};

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use rustix::fs::{CWD, RenameFlags, renameat_with};
use serde_json::Value;

use super::lifecycle::pam::{PamEnv, inspect_pam};
use super::{CONFIG, CliResult, captured, config_get, on, prefix, text};

const PLUGIN_ID: &str = "io.github.palprateek.omafaze";
const BAR_PLUGIN_ID: &str = "io.github.palprateek.omafaze.bar";
const STOCK_LOCK: &str = "omarchy.lock";
const STOCK_POLKIT: &str = "omarchy.polkit";
const RELEASES_URL: &str = "https://github.com/palprateek/omafaze/releases/latest";
const WAIT: Duration = Duration::from_secs(15);
const POLL_INTERVAL: Duration = Duration::from_millis(500);

pub(in crate::public_cli) struct Layout {
    config_dir: PathBuf,
    installed: PathBuf,
    backups: PathBuf,
    source: PathBuf,
    bar_source: PathBuf,
    upstream: PathBuf,
    omafaze_prefix: PathBuf,
    config_path: PathBuf,
    pub(super) state_file: Option<PathBuf>,
}

impl Layout {
    pub(in crate::public_cli) fn current() -> Result<Self, String> {
        let home = env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .ok_or("cannot find the user’s home directory")?;
        let config_dir = env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| home.join(".config"))
            .join("omarchy");
        let pfx = prefix().to_path_buf();
        Ok(Self {
            installed: config_dir.join("plugins").join(PLUGIN_ID),
            config_dir,
            backups: home.join(".local/share/omarchy-plugin-backups"),
            source: pfx.join("share/omafaze/plugin"),
            bar_source: pfx.join("share/omafaze/bar-widget"),
            upstream: env::var_os("OMAFAZE_UPSTREAM")
                .map(PathBuf::from)
                .unwrap_or_else(|| "/usr/share/omarchy/shell/plugins".into()),
            omafaze_prefix: pfx,
            config_path: PathBuf::from(CONFIG),
            state_file: None,
        })
    }
}

trait ShellOps {
    fn plugin_list(&self) -> Option<String>;
    fn validate(&self, candidate: &Path) -> bool;
    fn rescan_plugins(&self);
    fn omarchy(&self, args: &[&str], envs: &[(String, String)]) -> bool;
    fn wait_live(&self, envs: &[(String, String)]) -> bool;
    fn plugin_live(&self, envs: &[(String, String)]) -> bool;
    fn fallback_notify(&self, confirmed_stock: bool);
    fn is_locked_recheck(&self, ctx: &GraphicalContext) -> bool;
}

struct RealShellOps;

impl ShellOps for RealShellOps {
    fn plugin_list(&self) -> Option<String> {
        captured(
            Path::new("timeout"),
            &["5", "omarchy", "plugin", "list", "--json"],
        )
    }

    fn validate(&self, candidate: &Path) -> bool {
        Command::new("timeout")
            .args(["10", "omarchy", "plugin", "validate"])
            .arg(candidate)
            .stdout(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    fn rescan_plugins(&self) {
        quietly("timeout", &["5", "omarchy-shell", "shell", "rescanPlugins"]);
    }

    fn omarchy(&self, args: &[&str], envs: &[(String, String)]) -> bool {
        omarchy_with_envs(args, envs)
    }

    fn wait_live(&self, envs: &[(String, String)]) -> bool {
        wait_live_with_envs(envs)
    }

    fn plugin_live(&self, envs: &[(String, String)]) -> bool {
        live_with_envs(Duration::from_secs(3), envs)
    }

    fn fallback_notify(&self, confirmed_stock: bool) {
        quietly(
            "notify-send",
            &[
                "-u",
                "critical",
                "Omafaze",
                if confirmed_stock {
                    "The Omafaze plugin failed to load, so Omarchy's own lock screen is back. Run: omafaze doctor"
                } else {
                    "Could not confirm recovery after an Omafaze failure. Check Omarchy's lock and polkit plugins."
                },
            ],
        );
    }

    fn is_locked_recheck(&self, ctx: &GraphicalContext) -> bool {
        check_uid_graphical_alive_for_lock_recheck(ctx)
    }
}

enum Registry {
    Explicit(BTreeMap<String, bool>),
    Legacy {
        disabled: BTreeSet<String>,
        plugins: Option<BTreeSet<String>>,
    },
}

impl Registry {
    fn read(layout: &Layout) -> Option<Self> {
        Self::read_with(layout, &RealShellOps)
    }

    fn read_with(layout: &Layout, ops: &dyn ShellOps) -> Option<Self> {
        if let Some(raw) = ops.plugin_list()
            && let Ok(Value::Array(items)) = serde_json::from_str::<Value>(&raw)
        {
            let states: BTreeMap<_, _> = items
                .iter()
                .filter_map(|item| {
                    Some((
                        item.get("id")?.as_str()?.to_owned(),
                        item.get("enabled")?.as_bool()?,
                    ))
                })
                .collect();
            if !states.is_empty() {
                return Some(Self::Explicit(states));
            }
        }
        let config: Value =
            serde_json::from_slice(&fs::read(layout.config_dir.join("shell.json")).ok()?).ok()?;
        let disabled = match config.get("disabledPlugins") {
            None | Some(Value::Null) => BTreeSet::new(),
            Some(Value::Array(list)) => list
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            Some(_) => return None,
        };
        let plugins = match config.get("plugins") {
            None | Some(Value::Null) => None,
            Some(Value::Array(list)) => Some(
                list.iter()
                    .filter_map(|item| item.get("id")?.as_str().map(str::to_owned))
                    .collect(),
            ),
            Some(_) => return None,
        };
        Some(Self::Legacy { disabled, plugins })
    }

    fn enabled(&self, id: &str) -> Option<bool> {
        match self {
            Self::Explicit(states) => states.get(id).copied(),
            Self::Legacy { disabled, plugins } => {
                if disabled.contains(id) {
                    return Some(false);
                }
                if id.starts_with("omarchy.") {
                    Some(true)
                } else {
                    Some(plugins.as_ref().is_none_or(|p| p.contains(id)))
                }
            }
        }
    }

    fn handed_over(&self) -> bool {
        self.enabled(STOCK_LOCK) == Some(false) && self.enabled(STOCK_POLKIT) == Some(false)
    }

    fn stock_enabled(&self) -> bool {
        self.enabled(PLUGIN_ID) == Some(false)
            && self.enabled(STOCK_LOCK) == Some(true)
            && self.enabled(STOCK_POLKIT) == Some(true)
    }
}

fn status_is_live(raw: &str) -> bool {
    serde_json::from_str::<Value>(raw).is_ok_and(|status| {
        status.get("plugin").and_then(Value::as_str) == Some(PLUGIN_ID)
            && status.get("polkitRegistered").and_then(Value::as_bool) == Some(true)
    })
}

fn live_with_timeout(max: Duration) -> bool {
    // Coreutils timeout is part of the Linux host; bound a dead shell IPC
    // command as well as the total wait.
    let max = format!("{:.3}", max.as_secs_f64().max(0.001));
    captured(
        Path::new("timeout"),
        &[&max, "omarchy-shell", "omafaze", "status"],
    )
    .is_some_and(|response| status_is_live(&response))
}

fn plugin_live() -> bool {
    live_with_timeout(Duration::from_secs(3))
}

fn wait_live() -> bool {
    let end = Instant::now() + WAIT;
    while let Some(left) = end.checked_duration_since(Instant::now()) {
        if live_with_timeout(left.min(Duration::from_secs(3))) {
            return true;
        }
        let left = end.saturating_duration_since(Instant::now());
        thread::sleep(POLL_INTERVAL.min(left));
    }
    false
}

fn quietly(tool: &str, args: &[&str]) -> bool {
    Command::new(tool)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn omarchy(args: &[&str]) -> bool {
    let mut bounded = vec!["10", "omarchy"];
    bounded.extend_from_slice(args);
    quietly("timeout", &bounded)
}

fn fallback_to_stock_with(layout: &Layout, ops: &dyn ShellOps) {
    eprintln!("omafaze: switching back to Omarchy's own lock screen and polkit dialog");
    // Run all recovery operations even if one fails. Do not discard the
    // previous tree here: only hand control back to the two stock plugins.
    let disabled = ops.omarchy(&["plugin", "disable", PLUGIN_ID], &[]);
    let lock = ops.omarchy(&["plugin", "enable", STOCK_LOCK], &[]);
    let polkit = ops.omarchy(&["plugin", "enable", STOCK_POLKIT], &[]);
    let restarted = ops.omarchy(&["restart", "shell"], &[]);
    let verified = Registry::read_with(layout, ops).is_some_and(|state| state.stock_enabled());
    if !(disabled && lock && polkit && restarted && verified) {
        eprintln!(
            "omafaze: could not confirm stock lock and polkit recovery; check Omarchy's plugin state"
        );
    }
    ops.fallback_notify(verified && restarted);
}

fn fallback_to_stock(layout: &Layout) {
    fallback_to_stock_with(layout, &RealShellOps);
}

pub(super) fn sync(args: &[OsString]) -> CliResult {
    if rustix::process::geteuid().is_root() {
        return Err("run sync as your user, not root".into());
    }
    let mode = match args {
        [] => SyncMode::Manual,
        [a] if a == "--auto" => SyncMode::Auto { login: false },
        [a, b] if a == "--auto" && b == "--login" => SyncMode::Auto { login: true },
        _ => return Err("usage: omafaze sync [--auto [--login]]".into()),
    };
    let layout = Layout::current()?;
    let result = publish_with(&layout, false, mode, collect_uid_signals)?;
    if result && matches!(mode, SyncMode::Manual) {
        ensure_update_timer(false);
        systemd_user_enable_best_effort();
    }
    Ok(result)
}

pub(super) fn update(args: &[OsString]) -> CliResult {
    if rustix::process::geteuid().is_root() {
        return Err("run update as your user, not root".into());
    }
    let mut check_only = false;
    let mut notify = false;
    for arg in args {
        match arg.to_str() {
            Some("--check") if !check_only => check_only = true,
            Some("--notify") if !notify => notify = true,
            _ => return Err("usage: omafaze update [--check] [--notify]".into()),
        }
    }
    let layout = Layout::current()?;
    if !check_only {
        if !sync_at(&layout)? {
            return Ok(false);
        }
        ensure_update_timer(false);
        systemd_user_enable_best_effort();
    }
    if notify {
        // The timer runs unattended: stay quiet when the feature is off, when
        // the plugin was never installed, or when the network is down.
        if update_check_enabled() && layout.installed.join("manifest.json").is_file() {
            let status = update_status(&layout, true)?;
            if status.available() {
                notify_update(&status);
            }
        }
        return Ok(true);
    }
    let status = update_status(&layout, !check_only)?;
    if status.available() {
        println!("{}", status.message());
        if check_only {
            let sync = plugin_sync_status(&layout);
            if let Some(reason) = sync.deferred_reason {
                println!(
                    "  Note: background sync was deferred ({reason}). Run `omafaze update` to apply."
                );
            }
        }
    } else if status.latest.is_none() {
        println!(
            "Omafaze {} is current; the release check could not reach GitHub.",
            status.current
        );
    } else {
        println!("Omafaze {} is up to date.", status.current);
    }
    let pam = inspect_pam(&PamEnv::live());
    if pam.migration_required || pam.conflict {
        println!(
            "PAM schema requires attention (installed: {}, required: v{}):",
            pam.effective_schema
                .map(|v| format!("v{v}"))
                .unwrap_or_else(|| "none".into()),
            pam.required_schema
        );
        for item in pam.mismatch_descriptions() {
            println!("  - {item}");
        }
        println!("  Run: omafaze migrate-pam");
    }
    Ok(!(check_only && (status.available() || pam.migration_required || pam.conflict)))
}

/// Keep the daily release check enabled for an installed plugin. Missing
/// units (a development install) or an unavailable user manager are not
/// errors: `omafaze update --check --notify` remains runnable by hand.
pub(super) fn ensure_update_timer(quiet: bool) {
    let unit = prefix().join("lib/systemd/user/omafaze-update-check.timer");
    if !unit.is_file() {
        return;
    }
    if quietly(
        "systemctl",
        &[
            "--user",
            "is-enabled",
            "--quiet",
            "omafaze-update-check.timer",
        ],
    ) {
        return;
    }
    quietly("systemctl", &["--user", "daemon-reload"]);
    if !quietly(
        "systemctl",
        &["--user", "enable", "--now", "omafaze-update-check.timer"],
    ) && !quiet
    {
        eprintln!("omafaze: could not enable the update notification timer");
    }
}

pub(super) fn disable_update_timer() {
    quietly(
        "systemctl",
        &["--user", "disable", "--now", "omafaze-update-check.timer"],
    );
}

struct UpdateStatus {
    current: String,
    plugin: String,
    latest: Option<String>,
}

impl UpdateStatus {
    fn release_available(&self) -> bool {
        self.latest
            .as_deref()
            .is_some_and(|latest| newer_version(latest, &self.current))
    }

    fn plugin_stale(&self) -> bool {
        self.plugin != self.current
    }

    fn available(&self) -> bool {
        self.release_available() || self.plugin_stale()
    }

    fn message(&self) -> String {
        if self.release_available() {
            format!(
                "Omafaze {} is available (you have {}).\n  \
                 Update the package with your AUR helper, then run: omafaze update",
                self.latest.as_deref().unwrap_or_default(),
                self.current
            )
        } else {
            format!(
                "The shell plugin is {}, but Omafaze {} is installed.\n  \
                 Refresh it with: omafaze update",
                self.plugin, self.current
            )
        }
    }

    fn notification(&self) -> (String, String) {
        if self.release_available() {
            (
                format!(
                    "Omafaze {} is available",
                    self.latest.as_deref().unwrap_or_default()
                ),
                format!(
                    "You have {}. Update the package with your AUR helper, \
                     then run: omafaze update",
                    self.current
                ),
            )
        } else {
            (
                "Omafaze plugin needs a refresh".into(),
                format!(
                    "The shell plugin is {}; {} is installed. Run: omafaze update",
                    self.plugin, self.current
                ),
            )
        }
    }

    fn notification_key(&self) -> String {
        format!(
            "{}|{}|{}",
            self.current,
            self.plugin,
            self.latest.as_deref().unwrap_or("")
        )
    }
}

fn update_status(layout: &Layout, tolerate_network: bool) -> Result<UpdateStatus, String> {
    let current = package_version()?;
    let plugin = plugin_version(layout)?;
    let latest = match latest_release() {
        Ok(latest) => Some(latest),
        Err(error) if tolerate_network => {
            eprintln!("omafaze: {error}");
            None
        }
        Err(error) => return Err(error),
    };
    Ok(UpdateStatus {
        current,
        plugin,
        latest,
    })
}

fn package_version() -> Result<String, String> {
    manifest_version(&prefix().join("share/omafaze/plugin/manifest.json"))
        .ok_or_else(|| "cannot read the installed Omafaze version".into())
}

fn plugin_version(layout: &Layout) -> Result<String, String> {
    manifest_version(&layout.installed.join("manifest.json"))
        .ok_or_else(|| "the shell plugin is not installed: omafaze setup".into())
}

fn manifest_version(path: &Path) -> Option<String> {
    let value: Value = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    value.get("version")?.as_str().map(str::to_owned)
}

fn latest_release() -> Result<String, String> {
    let url = captured(
        Path::new("timeout"),
        &[
            "12",
            "curl",
            "--fail",
            "--silent",
            "--location",
            "--max-time",
            "8",
            "--output",
            "/dev/null",
            "--write-out",
            "%{url_effective}",
            RELEASES_URL,
        ],
    )
    .ok_or("could not check the latest release (no network?)")?;
    release_tag(&url).ok_or_else(|| "could not read the latest release tag".into())
}

fn release_tag(url: &str) -> Option<String> {
    let tag = url.trim_end_matches('/').rsplit('/').next()?;
    let tag = tag.strip_prefix('v').unwrap_or(tag);
    version_key(tag).is_some().then(|| tag.to_owned())
}

fn version_key(raw: &str) -> Option<(u64, u64, u64, u64)> {
    let raw = raw.strip_prefix('v').unwrap_or(raw);
    let (base, release) = raw.split_once('-').unwrap_or((raw, "0"));
    let mut parts = base.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    let release = release.split('.').next().unwrap_or("0").parse().ok()?;
    Some((major, minor, patch, release))
}

fn newer_version(latest: &str, current: &str) -> bool {
    match (version_key(latest), version_key(current)) {
        (Some(latest), Some(current)) => latest > current,
        _ => latest != current,
    }
}

fn update_check_enabled() -> bool {
    config_get(
        &fs::read_to_string(CONFIG).unwrap_or_default(),
        "update_check",
        "on",
    ) != "off"
}

fn notify_update(status: &UpdateStatus) {
    let Some(cache) = update_cache() else {
        return;
    };
    let key = status.notification_key();
    if fs::read_to_string(&cache).is_ok_and(|old| old.trim() == key) {
        return;
    }
    let (title, body) = status.notification();
    if quietly(
        "notify-send",
        &[
            "-a",
            "Omafaze",
            "-i",
            "omafaze",
            "-h",
            "string:x-canonical-private-synchronous:omafaze-update",
            title.as_str(),
            body.as_str(),
        ],
    ) {
        if let Some(parent) = cache.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::write(&cache, key);
    }
}

fn update_cache() -> Option<PathBuf> {
    env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map(|home| home.join(".cache"))
        })
        .map(|base| base.join("omafaze/update-notified"))
}

pub(super) fn install() -> CliResult {
    let layout = Layout::current()?;
    fs::create_dir_all(&layout.config_dir).map_err(|e| e.to_string())?;
    publish(&layout, true)
}

pub(super) fn preview_install() -> CliResult {
    let layout = Layout::current()?;
    let existing = installed_tree(&layout, true)?;
    let stage = tempfile::Builder::new()
        .prefix("omafaze-preview.")
        .tempdir()
        .map_err(|err| err.to_string())?;
    let candidate = stage.path().join("plugin");
    if !build_candidate(&layout, &candidate, &RealShellOps)? {
        return Ok(false);
    }
    let registry = Registry::read(&layout).ok_or("cannot read Omarchy's plugin registry")?;
    let action = if !existing {
        "Install plugin at"
    } else if !same_tree(&candidate, &layout.installed).map_err(|err| err.to_string())? {
        println!(
            "  Back up the previous plugin under {}.",
            layout.backups.display()
        );
        "Replace plugin at"
    } else {
        "Keep existing plugin at"
    };
    println!("  {action} {}.", layout.installed.display());
    if registry.enabled(PLUGIN_ID) != Some(true) || !registry.handed_over() {
        println!("  Hand over stock lock screen and polkit to {PLUGIN_ID}.");
    } else {
        println!("  Keep the existing lock screen and polkit handover.");
    }
    println!("  Setup may restart Omarchy Shell and checks that lock and polkit respond.");
    Ok(true)
}

/// Public uninstall must not remove the backend while the desktop still
/// depends on it. A successful restart and lock IPC are both required.
pub(super) fn restore_stock() -> Result<(), String> {
    let layout = Layout::current()?;
    let was_stock = Registry::read(&layout).is_some_and(|state| state.stock_enabled());
    if !was_stock || layout.installed.is_dir() {
        let disabled = omarchy(&["plugin", "disable", PLUGIN_ID]);
        let lock = omarchy(&["plugin", "enable", STOCK_LOCK]);
        let polkit = omarchy(&["plugin", "enable", STOCK_POLKIT]);
        let restarted = omarchy(&["restart", "shell"]);
        let stock = Registry::read(&layout).is_some_and(|state| state.stock_enabled());
        if !(disabled && lock && polkit && restarted && stock) {
            return Err(
                "cannot confirm Omarchy's stock lock and polkit; the desktop was not fully handed back"
                    .into(),
            );
        }
    }
    if !quietly("timeout", &["3", "omarchy-shell", "lock", "status"]) {
        return Err(
            "stock lock screen is not answering; the desktop was not fully handed back".into(),
        );
    }
    let _ = omarchy(&["plugin", "disable", BAR_PLUGIN_ID]);
    Ok(())
}

pub(super) fn archive() -> Result<(), String> {
    let layout = Layout::current()?;
    let bar_dir = layout.config_dir.join("plugins").join(BAR_PLUGIN_ID);
    if matches!(fs::symlink_metadata(&bar_dir), Ok(meta) if meta.is_dir()) {
        let _ = fs::remove_dir_all(&bar_dir);
    }
    let layout = Layout::current()?;
    match fs::symlink_metadata(&layout.installed) {
        Ok(meta) if meta.is_dir() => {
            let lock = File::open(&layout.config_dir).map_err(|e| e.to_string())?;
            flock_bounded(&lock).map_err(|e| e.to_string())?;
            let saved = backup(&layout).map_err(|e| e.to_string())?;
            fs::remove_dir_all(&layout.installed).map_err(|e| e.to_string())?;
            println!("Plugin moved to {}", saved.display());
            let _ = prune_backups(&layout.backups);
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        _ => Err("installed plugin is not a real directory".into()),
    }
}

fn sync_at(layout: &Layout) -> CliResult {
    publish_with(layout, false, SyncMode::Manual, collect_uid_signals)
}

fn installed_tree(layout: &Layout, setup: bool) -> Result<bool, String> {
    match fs::symlink_metadata(&layout.installed) {
        Ok(meta) if meta.is_dir() => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound && setup => Ok(false),
        _ if !layout.installed.is_dir() && !setup => {
            Err("not set up for you yet: omafaze setup".into())
        }
        _ => Err("installed plugin is not a real directory".into()),
    }
}

fn build_candidate(layout: &Layout, candidate: &Path, ops: &dyn ShellOps) -> CliResult {
    if let Err(error) = omafaze::plugin_port::build_plugin(
        &layout.upstream,
        &layout.omafaze_prefix.to_string_lossy(),
        &layout.source,
        candidate,
    ) {
        eprintln!("{error}");
        return Ok(false);
    }
    if !ops.validate(candidate) {
        return Err("the built plugin failed Omarchy's manifest validation".into());
    }
    Ok(true)
}

fn sync_bar_widget(layout: &Layout, rescan_shell: bool, ops: &dyn ShellOps) {
    let src = &layout.bar_source;
    if !src.is_dir() {
        return;
    }
    let dst = layout.config_dir.join("plugins").join(BAR_PLUGIN_ID);
    let prefix_str = layout.omafaze_prefix.to_string_lossy();
    let files = ["manifest.json", "BarWidget.qml", "FaceGlyph.qml"];
    let stage = match tempfile::Builder::new()
        .prefix(".omafaze-bar.")
        .tempdir_in(&layout.config_dir)
    {
        Ok(dir) => dir,
        Err(err) => {
            eprintln!("omafaze: could not stage optional bar widget: {err}");
            return;
        }
    };
    let candidate = stage.path().join("bar-widget");
    if fs::create_dir_all(&candidate).is_err() {
        return;
    }
    for name in files {
        let Ok(raw) = fs::read_to_string(src.join(name)) else {
            return;
        };
        let rendered = raw.replace("@PREFIX@", &prefix_str);
        if fs::write(candidate.join(name), rendered).is_err() {
            return;
        }
    }
    if !ops.validate(&candidate) {
        eprintln!("omafaze: optional bar widget failed validation; skipping");
        return;
    }
    let existed = matches!(fs::symlink_metadata(&dst), Ok(meta) if meta.is_dir());
    if existed && same_tree(&candidate, &dst).unwrap_or(false) {
        return;
    }
    let _ = fs::create_dir_all(layout.config_dir.join("plugins"));
    let result = if existed {
        exchange(&candidate, &dst)
    } else {
        renameat_with(CWD, &candidate, CWD, &dst, RenameFlags::NOREPLACE).map_err(io::Error::from)
    };
    if let Err(err) = result {
        eprintln!("omafaze: could not install optional bar widget: {err}");
    } else if rescan_shell {
        ops.rescan_plugins();
    }
}

fn omarchy_with_envs(args: &[&str], envs: &[(String, String)]) -> bool {
    let mut cmd = Command::new("timeout");
    cmd.arg("10").arg("omarchy").args(args);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn live_with_envs(max: Duration, envs: &[(String, String)]) -> bool {
    let max = format!("{:.3}", max.as_secs_f64().max(0.001));
    let mut cmd = Command::new("timeout");
    cmd.args([&max, "omarchy-shell", "omafaze", "status"]);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.stdin(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .is_some_and(|o| status_is_live(&text(&o)))
}

fn wait_live_with_envs(envs: &[(String, String)]) -> bool {
    let end = Instant::now() + WAIT;
    while let Some(left) = end.checked_duration_since(Instant::now()) {
        if live_with_envs(left.min(Duration::from_secs(3)), envs) {
            return true;
        }
        let left = end.saturating_duration_since(Instant::now());
        thread::sleep(POLL_INTERVAL.min(left));
    }
    false
}

fn publish(layout: &Layout, setup: bool) -> CliResult {
    publish_with(layout, setup, SyncMode::Manual, collect_uid_signals)
}

fn publish_with<F>(
    layout: &Layout,
    setup: bool,
    mode: SyncMode,
    probe: F,
) -> CliResult
where
    F: Fn() -> sync_state::UidRuntimeSignals,
{
    publish_with_ops(layout, setup, mode, probe, &RealShellOps)
}

fn publish_with_ops<F>(
    layout: &Layout,
    setup: bool,
    mode: SyncMode,
    probe: F,
    ops: &dyn ShellOps,
) -> CliResult
where
    F: Fn() -> sync_state::UidRuntimeSignals,
{
    if matches!(mode, SyncMode::Auto { .. })
        && matches!(fs::symlink_metadata(&layout.installed), Err(e) if e.kind() == io::ErrorKind::NotFound)
    {
        return Ok(true);
    }

    let existing = installed_tree(layout, setup)?;
    fs::create_dir_all(&layout.config_dir).map_err(|err| err.to_string())?;
    // A bounded blocking lock on config_dir serializes concurrent hooks or
    // triggers without spurious lock-contention failures.
    let lock = File::open(&layout.config_dir).map_err(|err| err.to_string())?;
    flock_bounded(&lock).map_err(|err| format!("cannot lock shell plugin updates: {err}"))?;
    cleanup_stale_staging(&layout.config_dir);

    let before = Registry::read_with(layout, ops).ok_or("cannot read Omarchy's plugin registry")?;
    let was_enabled = before.enabled(PLUGIN_ID) == Some(true);
    let already_handed_over = before.handed_over();
    let sync_status = plugin_sync_status(layout);

    if !setup && existing && !sync_status.pending && was_enabled && already_handed_over {
        clear_deferred(layout);
        if matches!(mode, SyncMode::Auto { .. }) {
            return Ok(true);
        }
        let sigs = probe();
        match classify_session(&sigs) {
            SessionKind::GraphicalUnlocked(ctx) if ctx.shell == ShellStatus::Ready => {
                let envs = ctx.cmd_envs();
                if ops.plugin_live(&envs) {
                    sync_bar_widget(layout, true, ops);
                    println!("Plugin already up to date.");
                    println!("Omafaze plugin is live.");
                    return Ok(true);
                }
            }
            SessionKind::GraphicalLocked(_) => {
                println!("Plugin already up to date (session is locked; skipped shell check).");
                return Ok(true);
            }
            SessionKind::GraphicalLockUnknown(_) => {
                println!("Plugin already up to date (lock state undetermined; skipped shell check).");
                return Ok(true);
            }
            SessionKind::Headless | SessionKind::GraphicalUnlocked(_) => {
                println!("Plugin already up to date.");
                return Ok(true);
            }
        }
    }

    let session = if setup {
        SessionKind::GraphicalUnlocked(GraphicalContext {
            runtime_dir: sync_state::resolve_runtime_dir(),
            wayland_display: env::var("WAYLAND_DISPLAY").ok(),
            hypr_sig: env::var("HYPRLAND_INSTANCE_SIGNATURE").ok(),
            omarchy_path: env::var_os("OMARCHY_PATH")
                .map(PathBuf::from)
                .unwrap_or_else(|| "/usr/share/omarchy".into()),
            shell: ShellStatus::Ready,
        })
    } else {
        classify_session(&probe())
    };

    if matches!(mode, SyncMode::Auto { .. }) {
        match &session {
            SessionKind::GraphicalLocked(_) => {
                record_deferred(layout, "locked", &sync_status);
                return Ok(true);
            }
            SessionKind::GraphicalLockUnknown(_) => {
                record_deferred(layout, "lock-status-unknown", &sync_status);
                return Ok(true);
            }
            SessionKind::Headless | SessionKind::GraphicalUnlocked(_) => {}
        }
    }

    let stage = tempfile::Builder::new()
        .prefix(".omafaze-candidate.")
        .tempdir_in(&layout.config_dir)
        .map_err(|err| err.to_string())?;
    let candidate = stage.path().join("plugin");
    if !build_candidate(layout, &candidate, ops)? {
        return Ok(false);
    }

    let replaced =
        !existing || !same_tree(&candidate, &layout.installed).map_err(|err| err.to_string())?;
    if !existing {
        fs::create_dir_all(layout.config_dir.join("plugins")).map_err(|e| e.to_string())?;
        renameat_with(
            CWD,
            &candidate,
            CWD,
            &layout.installed,
            RenameFlags::NOREPLACE,
        )
        .map_err(|e| format!("cannot publish plugin: {e}"))?;
        println!("Plugin installed.");
    } else if replaced {
        let saved = backup(layout).map_err(|err| format!("cannot back up plugin: {err}"))?;
        exchange(&candidate, &layout.installed)
            .map_err(|err| format!("cannot publish plugin: {err}"))?;
        println!("Plugin rebuilt (previous copy in {}).", saved.display());
        if let Err(err) = prune_backups(&layout.backups) {
            eprintln!("omafaze: could not prune plugin backups: {err}");
        }
    } else {
        println!("Plugin already up to date.");
    }

    let config = fs::read_to_string(&layout.config_path).unwrap_or_default();
    let handover = (!was_enabled || !already_handed_over)
        && (setup || was_enabled || on(&config, "lock") || on(&config, "polkit"));
    let envs: Vec<(String, String)> = match &session {
        SessionKind::GraphicalUnlocked(ctx)
        | SessionKind::GraphicalLocked(ctx)
        | SessionKind::GraphicalLockUnknown(ctx) => ctx.cmd_envs(),
        SessionKind::Headless => Vec::new(),
    };

    if matches!(session, SessionKind::Headless) {
        sync_bar_widget(layout, false, ops);
        clear_deferred(layout);
        if !replaced && !handover {
            println!("Plugin already up to date.");
        } else {
            println!("Synchronized plugin files on disk (no active graphical shell running).");
        }
        return Ok(true);
    }

    if setup && replaced {
        ops.rescan_plugins();
    }

    let shell_state = match &session {
        SessionKind::GraphicalUnlocked(ctx) => ctx.shell,
        _ => ShellStatus::NotRunning,
    };

    // During early login, omarchy-shell may not be ready yet: do not misclassify
    // an unready shell as broken plugin files and fall back to stock.
    if matches!(mode, SyncMode::Auto { login: true })
        && matches!(shell_state, ShellStatus::NotRunning)
    {
        sync_bar_widget(layout, false, ops);
        clear_deferred(layout);
        return Ok(true);
    }

    if handover {
        let polkit = ops.omarchy(&["plugin", "disable", STOCK_POLKIT], &envs);
        let enabled = polkit && ops.omarchy(&["plugin", "enable", PLUGIN_ID], &envs);
        let verified = Registry::read_with(layout, ops)
            .is_some_and(|state| state.enabled(PLUGIN_ID) == Some(true) && state.handed_over());
        if !(enabled && verified) {
            eprintln!("omafaze: the plugin is not enabled; run: omafaze setup");
            if replaced
                && let Err(error) = undo_publication(&candidate, &layout.installed, existing)
            {
                eprintln!("omafaze: could not restore previous plugin files: {error}");
            }
            fallback_to_stock_with(layout, ops);
            return Ok(false);
        }
    } else if !was_enabled {
        return Err("the plugin is not enabled; run: omafaze setup".into());
    }

    if !replaced && !handover && ops.plugin_live(&envs) {
        sync_bar_widget(layout, true, ops);
        clear_deferred(layout);
        println!("Omafaze plugin is live.");
        return Ok(true);
    }

    sync_bar_widget(layout, shell_state == ShellStatus::Ready, ops);
    clear_deferred(layout);

    if !replaced && !handover && matches!(mode, SyncMode::Auto { .. }) {
        return Ok(true);
    }

    println!("Restarting the shell to load it…");
    let restarted = ops.omarchy(&["restart", "shell"], &envs);
    if (restarted && ops.wait_live(&envs)) || (!restarted && !replaced && ops.plugin_live(&envs)) {
        println!("Omafaze plugin is live.");
        return Ok(true);
    }

    if !restarted
        && let SessionKind::GraphicalUnlocked(ctx) = &session
        && ops.is_locked_recheck(ctx)
    {
        if replaced {
            let _ = undo_publication(&candidate, &layout.installed, existing);
        }
        record_deferred(layout, "locked", &plugin_sync_status(layout));
        return Ok(matches!(mode, SyncMode::Auto { .. }));
    }

    if !restarted
        && matches!(mode, SyncMode::Auto { login: true })
        && shell_state == ShellStatus::Starting
    {
        return Ok(true);
    }

    if !restarted {
        eprintln!("omafaze: shell restart did not complete");
    }
    eprintln!("omafaze: the rebuilt plugin did not come up; restoring the previous copy");
    if replaced {
        match undo_publication(&candidate, &layout.installed, existing) {
            Ok(()) if existing => {
                ops.omarchy(&["restart", "shell"], &envs);
                if ops.wait_live(&envs) {
                    println!("Previous plugin restored.");
                    return Ok(false);
                }
            }
            Ok(()) => {}
            Err(error) => eprintln!("omafaze: could not restore previous plugin files: {error}"),
        }
    }
    fallback_to_stock_with(layout, ops);
    Ok(false)
}

fn undo_publication(candidate: &Path, installed: &Path, existing: bool) -> io::Result<()> {
    if existing {
        exchange(candidate, installed)
    } else {
        fs::rename(installed, candidate)
    }
}

fn exchange(left: &Path, right: &Path) -> io::Result<()> {
    Ok(renameat_with(CWD, left, CWD, right, RenameFlags::EXCHANGE)?)
}

fn same_tree(left: &Path, right: &Path) -> io::Result<bool> {
    let left_type = fs::symlink_metadata(left)?.file_type();
    let right_type = fs::symlink_metadata(right)?.file_type();
    if left_type != right_type {
        return Ok(false);
    }
    if left_type.is_file() {
        return Ok(fs::read(left)? == fs::read(right)?);
    }
    if left_type.is_symlink() {
        return Ok(fs::read_link(left)? == fs::read_link(right)?);
    }
    if !left_type.is_dir() {
        return Ok(false);
    }
    let names = |path: &Path| -> io::Result<BTreeSet<_>> {
        fs::read_dir(path)?
            .map(|entry| entry.map(|value| value.file_name()))
            .collect()
    };
    let entries = names(left)?;
    if entries != names(right)? {
        return Ok(false);
    }
    for name in entries {
        if !same_tree(&left.join(&name), &right.join(name))? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn copy_tree(source: &Path, dest: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(source)?;
    if metadata.is_dir() {
        fs::create_dir(dest)?;
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            copy_tree(&entry.path(), &dest.join(entry.file_name()))?;
        }
        fs::set_permissions(dest, metadata.permissions())?;
    } else if metadata.is_file() {
        fs::copy(source, dest)?;
    } else if metadata.is_symlink() {
        std::os::unix::fs::symlink(fs::read_link(source)?, dest)?;
    } else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported plugin file type",
        ));
    }
    Ok(())
}

fn backup(layout: &Layout) -> io::Result<PathBuf> {
    fs::create_dir_all(&layout.backups)?;
    let stamp = Command::new("date").arg("+%Y%m%d-%H%M%S").output()?;
    let stamp_text = text(&stamp);
    if !stamp.status.success()
        || stamp_text.len() != 15
        || !stamp_text.bytes().all(|b| b.is_ascii_digit() || b == b'-')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid backup timestamp",
        ));
    }
    let stage = tempfile::tempdir_in(&layout.backups)?;
    let previous = stage.path().join("plugin");
    copy_tree(&layout.installed, &previous)?;
    for index in 0..100 {
        let suffix = if index == 0 {
            String::new()
        } else {
            format!("-{index:02}")
        };
        let name = layout
            .backups
            .join(format!("{PLUGIN_ID}-{stamp_text}{suffix}"));
        match renameat_with(CWD, &previous, CWD, &name, RenameFlags::NOREPLACE) {
            Ok(()) => return Ok(name),
            Err(rustix::io::Errno::EXIST) => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "too many backups for one timestamp",
    ))
}

fn prune_backups(root: &Path) -> io::Result<()> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        if entry.file_type()?.is_dir()
            && name.to_string_lossy().starts_with(&format!("{PLUGIN_ID}-"))
        {
            entries.push(entry.path());
        }
    }
    entries.sort();
    let old = entries.len().saturating_sub(3);
    for path in entries.into_iter().take(old) {
        fs::remove_dir_all(path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_order_compares_package_releases() {
        assert!(newer_version("0.1.0-13", "0.1.0-12"));
        assert!(newer_version("v0.2.0-1", "0.1.9-28"));
        assert!(newer_version("1.0.0", "0.99.99"));
        assert!(!newer_version("0.1.0-12", "0.1.0-12"));
        assert!(!newer_version("0.1.0-11", "0.1.0-12"));
        assert!(!newer_version("0.1.0-12", "0.1.0-13"));
        assert_eq!(version_key("v0.1.0-12"), Some((0, 1, 0, 12)));
        assert_eq!(version_key("0.1.0"), Some((0, 1, 0, 0)));
        assert_eq!(version_key("not-a-version"), None);
    }

    #[test]
    fn release_urls_yield_a_version_tag() {
        assert_eq!(
            release_tag("https://github.com/palprateek/omafaze/releases/tag/v0.1.0-13"),
            Some("0.1.0-13".into())
        );
        assert_eq!(
            release_tag("https://github.com/palprateek/omafaze/releases/latest/"),
            None
        );
        assert_eq!(release_tag(""), None);
        assert_eq!(release_tag("v"), None);
    }

    #[test]
    fn update_status_only_reports_work_to_do() {
        let current = UpdateStatus {
            current: "0.1.0-13".into(),
            plugin: "0.1.0-13".into(),
            latest: Some("0.1.0-13".into()),
        };
        assert!(!current.available());
        let stale = UpdateStatus {
            current: "0.1.0-13".into(),
            plugin: "0.1.0-12".into(),
            latest: Some("0.1.0-13".into()),
        };
        assert!(stale.available());
        assert!(stale.message().contains("omafaze update"));
        let newer = UpdateStatus {
            current: "0.1.0-12".into(),
            plugin: "0.1.0-12".into(),
            latest: Some("0.1.0-13".into()),
        };
        assert!(newer.available());
        assert!(newer.message().contains("0.1.0-13"));
    }

    #[test]
    fn liveness_requires_the_current_plugin_and_registered_polkit() {
        let reply = format!(r#"{{"plugin":"{PLUGIN_ID}","polkitRegistered":true}}"#);
        assert!(status_is_live(&reply));
        assert!(!status_is_live(&reply.replace("true", "\"true\"")));
        assert!(!status_is_live(&reply.replace(PLUGIN_ID, "old")));
        assert!(!status_is_live(&format!("invalid {reply}")));
    }

    #[test]
    fn trees_compare_bytes_and_do_not_follow_symlinks() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        fs::create_dir(&a)?;
        fs::write(a.join("data"), b"original")?;
        std::os::unix::fs::symlink("missing", a.join("link"))?;
        copy_tree(&a, &b)?;
        assert!(same_tree(&a, &b)?);
        fs::write(b.join("data"), b"new")?;
        assert!(!same_tree(&a, &b)?);
        Ok(())
    }

    #[test]
    fn retains_three_backups_without_removing_unrelated_files() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        for id in 0..5 {
            fs::create_dir(dir.path().join(format!("{PLUGIN_ID}-20261119-12345{id}")))?;
        }
        fs::create_dir(dir.path().join("user-data"))?;
        prune_backups(dir.path())?;
        assert_eq!(fs::read_dir(dir.path())?.count(), 4);
        assert!(dir.path().join("user-data").is_dir());
        assert!(
            !dir.path()
                .join(format!("{PLUGIN_ID}-20261119-123450"))
                .exists()
        );
        Ok(())
    }

    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[derive(Default)]
    struct MockOps {
        valid: AtomicBool,
        wait_live_ok: AtomicBool,
        live_ok: AtomicBool,
        restart_ok: AtomicBool,
        locked_recheck: AtomicBool,
        validate_calls: AtomicUsize,
        restart_calls: AtomicUsize,
        fallback_calls: AtomicUsize,
        omarchy_calls: Mutex<Vec<Vec<String>>>,
        validate_delay_ms: AtomicUsize,
    }

    impl MockOps {
        fn healthy() -> Self {
            Self {
                valid: AtomicBool::new(true),
                wait_live_ok: AtomicBool::new(true),
                live_ok: AtomicBool::new(true),
                restart_ok: AtomicBool::new(true),
                locked_recheck: AtomicBool::new(false),
                validate_calls: AtomicUsize::new(0),
                restart_calls: AtomicUsize::new(0),
                fallback_calls: AtomicUsize::new(0),
                omarchy_calls: Mutex::new(Vec::new()),
                validate_delay_ms: AtomicUsize::new(0),
            }
        }
    }

    impl ShellOps for MockOps {
        fn plugin_list(&self) -> Option<String> {
            None
        }

        fn validate(&self, _candidate: &Path) -> bool {
            self.validate_calls.fetch_add(1, Ordering::SeqCst);
            let delay = self.validate_delay_ms.load(Ordering::SeqCst);
            if delay > 0 {
                thread::sleep(Duration::from_millis(delay as u64));
            }
            self.valid.load(Ordering::SeqCst)
        }

        fn rescan_plugins(&self) {}

        fn omarchy(&self, args: &[&str], _envs: &[(String, String)]) -> bool {
            self.omarchy_calls
                .lock()
                .unwrap()
                .push(args.iter().map(|s| (*s).to_owned()).collect());
            if args == ["restart", "shell"] {
                self.restart_calls.fetch_add(1, Ordering::SeqCst);
                return self.restart_ok.load(Ordering::SeqCst);
            }
            true
        }

        fn wait_live(&self, _envs: &[(String, String)]) -> bool {
            self.wait_live_ok.load(Ordering::SeqCst)
        }

        fn plugin_live(&self, _envs: &[(String, String)]) -> bool {
            self.live_ok.load(Ordering::SeqCst)
        }

        fn fallback_notify(&self, _confirmed_stock: bool) {
            self.fallback_calls.fetch_add(1, Ordering::SeqCst);
        }

        fn is_locked_recheck(&self, _ctx: &GraphicalContext) -> bool {
            self.locked_recheck.load(Ordering::SeqCst)
        }
    }

    fn build_synthetic_upstream(upstream: &Path) {
        let profiles: Value =
            serde_json::from_str(include_str!("../plugin_port/profiles.json")).unwrap();
        let files = profiles[0][1].as_array().unwrap();
        for spec in files {
            let src_rel = spec[0].as_str().unwrap();
            let patches = spec[2].as_array().unwrap();
            let mut body = String::new();
            let mut tail = String::new();
            let mut inserted = Vec::<String>::new();
            let mut saw_truncating_range = false;
            for p in patches {
                let arr = p.as_array().unwrap();
                let (anchor, replacement, end_opt) = if let Some(s) = arr[0].as_str() {
                    if arr.len() == 3 {
                        (s.to_owned(), arr[2].as_str().unwrap().to_owned(), arr[1].as_str())
                    } else {
                        (s.to_owned(), arr[1].as_str().unwrap().to_owned(), None)
                    }
                } else {
                    let alt = arr[0].as_array().unwrap();
                    (
                        alt[0].as_str().unwrap().to_owned(),
                        alt[1].as_str().unwrap().to_owned(),
                        None,
                    )
                };
                if inserted.iter().any(|prev| prev.contains(&anchor)) {
                    inserted.push(replacement);
                    continue;
                }
                let mut chunk = anchor;
                if let Some(end_s) = end_opt {
                    chunk.push_str("\n  // middle placeholder\n");
                    chunk.push_str(end_s);
                }
                chunk.push('\n');
                if arr.len() == 3 && arr[1].is_null() {
                    tail.push_str(&chunk);
                    saw_truncating_range = true;
                } else {
                    let _ = saw_truncating_range;
                    body.push_str(&chunk);
                }
                inserted.push(replacement);
            }
            body.push_str(&tail);
            if src_rel.contains("Service.qml") && !body.starts_with("import") {
                body = format!("// synthetic upstream header\n{body}");
            }
            let target = upstream.join(src_rel);
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            fs::write(target, body).unwrap();
        }
    }

    fn setup_test_layout(version_pkg: &str, version_inst: &str) -> (tempfile::TempDir, Layout) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let config_dir = root.join("config/omarchy");
        let plugins = config_dir.join("plugins");
        let installed = plugins.join(PLUGIN_ID);
        let backups = root.join("backups");
        let source = root.join("usr/share/omafaze/plugin");
        let bar_source = root.join("usr/share/omafaze/bar-widget");
        let upstream = root.join("usr/share/omarchy/shell/plugins");
        let config_path = root.join("etc/omafaze/config");
        let state_file = root.join("state/omafaze/plugin-sync-state.json");

        fs::create_dir_all(&plugins).unwrap();
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&bar_source).unwrap();
        fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        fs::write(&config_path, "lock=on\npolkit=on\nlogin=on\nsudo=on\n").unwrap();
        build_synthetic_upstream(&upstream);

        let write_own = |dir_p: &Path, ver: &str| {
            fs::write(
                dir_p.join("manifest.json"),
                format!(
                    r#"{{"schemaVersion":1,"id":"{PLUGIN_ID}","name":"Omafaze","version":"{ver}","kinds":["service"],"entryPoints":{{"service":"Service.qml"}}}}"#
                ),
            )
            .unwrap();
            for name in [
                "FaceGlyph.qml",
                "Settings.qml",
                "EnrollRing.qml",
                "SettingRow.qml",
                "AppearanceRow.qml",
            ] {
                fs::write(dir_p.join(name), format!("// {name} {ver}\n")).unwrap();
            }
        };
        write_own(&source, version_pkg);

        fs::write(
            bar_source.join("manifest.json"),
            format!(
                r#"{{"schemaVersion":1,"id":"{BAR_PLUGIN_ID}","name":"Bar","version":"{ver}","kinds":["bar-widget"],"entryPoints":{{"barWidget":"BarWidget.qml"}}}}"#,
                ver = version_pkg
            ),
        )
        .unwrap();
        fs::write(bar_source.join("BarWidget.qml"), "// @PREFIX@/bin/omafaze\n").unwrap();
        fs::write(bar_source.join("FaceGlyph.qml"), "// glyph\n").unwrap();

        fs::write(
            config_dir.join("shell.json"),
            format!(
                r#"{{"disabledPlugins":["{STOCK_LOCK}","{STOCK_POLKIT}"],"plugins":[{{"id":"{PLUGIN_ID}"}}]}}"#
            ),
        )
        .unwrap();

        let prev_source = root.join("prev-source");
        fs::create_dir_all(&prev_source).unwrap();
        write_own(&prev_source, version_inst);
        omafaze::plugin_port::build_plugin(
            &upstream,
            &root.join("usr").to_string_lossy(),
            &prev_source,
            &installed,
        )
        .unwrap();

        let layout = Layout {
            config_dir,
            installed,
            backups,
            source,
            bar_source,
            upstream,
            omafaze_prefix: root.join("usr"),
            config_path,
            state_file: Some(state_file),
        };
        (dir, layout)
    }

    fn sig_unlocked(shell_ready: bool) -> sync_state::UidRuntimeSignals {
        sync_state::UidRuntimeSignals {
            graphical_target_active: true,
            wayland_sockets: vec!["wayland-1".into()],
            quickshell_omarchy_running: true,
            shell_ping_ok: Some(shell_ready),
            lock_probe_exit: Some(1),
            ..Default::default()
        }
    }

    #[test]
    fn auto_sync_unlocked_graphical_upgrades_and_restarts() {
        let (_dir, layout) = setup_test_layout("0.1.0-20", "0.1.0-19");
        let ops = MockOps::healthy();
        let ok = publish_with_ops(
            &layout,
            false,
            SyncMode::Auto { login: false },
            || sig_unlocked(true),
            &ops,
        )
        .unwrap();
        assert!(ok);
        assert_eq!(
            manifest_version(&layout.installed.join("manifest.json")).as_deref(),
            Some("0.1.0-20")
        );
        assert_eq!(
            manifest_version(
                &layout
                    .config_dir
                    .join("plugins")
                    .join(BAR_PLUGIN_ID)
                    .join("manifest.json")
            )
            .as_deref(),
            Some("0.1.0-20")
        );
        // 1 validation for main plugin + 1 validation for optional bar widget
        assert_eq!(ops.validate_calls.load(Ordering::SeqCst), 2);
        assert_eq!(ops.restart_calls.load(Ordering::SeqCst), 1);
        assert_eq!(ops.fallback_calls.load(Ordering::SeqCst), 0);
        assert!(!plugin_sync_status(&layout).pending);
    }

    #[test]
    fn auto_sync_fast_path_skips_rebuild_when_versions_and_hashes_match() {
        let (_dir, layout) = setup_test_layout("0.1.0-20", "0.1.0-20");
        let ops = MockOps::healthy();
        let ok = publish_with_ops(
            &layout,
            false,
            SyncMode::Auto { login: true },
            || sig_unlocked(false),
            &ops,
        )
        .unwrap();
        assert!(ok);
        assert_eq!(ops.validate_calls.load(Ordering::SeqCst), 0);
        assert_eq!(ops.restart_calls.load(Ordering::SeqCst), 0);
        assert_eq!(ops.fallback_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn auto_sync_early_login_shell_unavailable_never_falls_back_to_stock() {
        let (_dir, layout) = setup_test_layout("0.1.0-20", "0.1.0-19");
        let ops = MockOps::healthy();
        ops.restart_ok.store(false, Ordering::SeqCst);
        ops.live_ok.store(false, Ordering::SeqCst);
        ops.wait_live_ok.store(false, Ordering::SeqCst);

        // Cold login before omarchy-shell is running -> swap files cleanly, do not restart/fallback
        let sigs = sync_state::UidRuntimeSignals {
            graphical_target_active: true,
            quickshell_omarchy_running: false,
            shell_ping_ok: Some(false),
            lock_probe_exit: Some(1),
            ..Default::default()
        };
        let ok = publish_with_ops(
            &layout,
            false,
            SyncMode::Auto { login: true },
            || sigs.clone(),
            &ops,
        )
        .unwrap();
        assert!(ok);
        assert_eq!(
            manifest_version(&layout.installed.join("manifest.json")).as_deref(),
            Some("0.1.0-20")
        );
        assert_eq!(ops.restart_calls.load(Ordering::SeqCst), 0);
        assert_eq!(ops.fallback_calls.load(Ordering::SeqCst), 0);

        // Also when shell is starting (`quickshell` spawned, ping not ready yet)
        let (_dir2, layout2) = setup_test_layout("0.1.0-20", "0.1.0-19");
        let ops2 = MockOps::healthy();
        ops2.restart_ok.store(false, Ordering::SeqCst);
        ops2.live_ok.store(false, Ordering::SeqCst);
        ops2.wait_live_ok.store(false, Ordering::SeqCst);
        let starting = sync_state::UidRuntimeSignals {
            graphical_target_active: true,
            quickshell_omarchy_running: true,
            shell_ping_ok: Some(false),
            lock_probe_exit: Some(1),
            ..Default::default()
        };
        let ok2 = publish_with_ops(
            &layout2,
            false,
            SyncMode::Auto { login: true },
            || starting.clone(),
            &ops2,
        )
        .unwrap();
        assert!(ok2);
        assert_eq!(
            manifest_version(&layout2.installed.join("manifest.json")).as_deref(),
            Some("0.1.0-20")
        );
        assert_eq!(ops2.fallback_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn auto_sync_headless_tty_or_ssh_syncs_disk_without_restart_or_fallback() {
        let (_dir, layout) = setup_test_layout("0.1.0-20", "0.1.0-19");
        let ops = MockOps::healthy();
        ops.restart_ok.store(false, Ordering::SeqCst);
        ops.wait_live_ok.store(false, Ordering::SeqCst);
        let ok = publish_with_ops(
            &layout,
            false,
            SyncMode::Auto { login: false },
            sync_state::UidRuntimeSignals::default,
            &ops,
        )
        .unwrap();
        assert!(ok);
        assert_eq!(
            manifest_version(&layout.installed.join("manifest.json")).as_deref(),
            Some("0.1.0-20")
        );
        assert_eq!(ops.restart_calls.load(Ordering::SeqCst), 0);
        assert_eq!(ops.fallback_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn auto_sync_ssh_with_active_gui_defers_when_locked_or_unknown_and_exposes_pending() {
        for (exit_code, expected_reason) in [(0, "locked"), (2, "lock-status-unknown")] {
            let (_dir, layout) = setup_test_layout("0.1.0-20", "0.1.0-19");
            let ops = MockOps::healthy();
            // WAYLAND_DISPLAY absent in env, but Hyprland socket dir exists for UID
            let sigs = sync_state::UidRuntimeSignals {
                hypr_socket_dirs: vec!["hypr_1".into()],
                lock_probe_exit: Some(exit_code),
                ..Default::default()
            };
            let ok = publish_with_ops(
                &layout,
                false,
                SyncMode::Auto { login: false },
                || sigs.clone(),
                &ops,
            )
            .unwrap();
            assert!(ok);
            // Live plugin preserved untouched at 0.1.0-19; 0 validates/restarts/fallbacks
            assert_eq!(
                manifest_version(&layout.installed.join("manifest.json")).as_deref(),
                Some("0.1.0-19")
            );
            assert_eq!(ops.validate_calls.load(Ordering::SeqCst), 0);
            assert_eq!(ops.restart_calls.load(Ordering::SeqCst), 0);
            assert_eq!(ops.fallback_calls.load(Ordering::SeqCst), 0);
            let status = plugin_sync_status(&layout);
            assert!(status.pending);
            assert_eq!(status.deferred_reason.as_deref(), Some(expected_reason));
        }
    }

    #[test]
    fn auto_sync_concurrent_triggers_serialize_cleanly() {
        let (_dir, layout) = setup_test_layout("0.1.0-20", "0.1.0-19");
        let ops = MockOps::healthy();
        ops.validate_delay_ms.store(80, Ordering::SeqCst);
        let (r1, r2) = thread::scope(|s| {
            let h1 = s.spawn(|| {
                publish_with_ops(
                    &layout,
                    false,
                    SyncMode::Auto { login: false },
                    || sig_unlocked(true),
                    &ops,
                )
            });
            thread::sleep(Duration::from_millis(15));
            let h2 = s.spawn(|| {
                publish_with_ops(
                    &layout,
                    false,
                    SyncMode::Auto { login: false },
                    || sig_unlocked(true),
                    &ops,
                )
            });
            (h1.join().unwrap(), h2.join().unwrap())
        });
        assert!(r1.unwrap());
        assert!(r2.unwrap());
        // Thread 1 rebuilt main + bar widget (2 validates); thread 2 waited on
        // bounded flock, hit fast path, and performed 0 extra validations.
        assert_eq!(ops.validate_calls.load(Ordering::SeqCst), 2);
        assert_eq!(ops.restart_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn auto_sync_recovers_stale_staging_and_damaged_plugin_and_rolls_back_bad_shell() {
        // 1. Leftover staging dirs + damaged manifest.json -> recovers cleanly
        let (_dir, layout) = setup_test_layout("0.1.0-20", "0.1.0-19");
        let stale_stage = layout.config_dir.join(".omafaze-candidate.interrupted");
        fs::create_dir_all(&stale_stage).unwrap();
        fs::write(stale_stage.join("partial"), b"half").unwrap();
        fs::remove_file(layout.installed.join("manifest.json")).unwrap();
        let ops = MockOps::healthy();
        let ok = publish_with_ops(
            &layout,
            false,
            SyncMode::Auto { login: false },
            || sig_unlocked(true),
            &ops,
        )
        .unwrap();
        assert!(ok);
        assert!(!stale_stage.exists());
        assert_eq!(
            manifest_version(&layout.installed.join("manifest.json")).as_deref(),
            Some("0.1.0-20")
        );

        // 2. Shell fails to become live after unlocked swap -> rollback restores 0.1.0-19
        let (_dir2, layout2) = setup_test_layout("0.1.0-20", "0.1.0-19");
        let ops2 = MockOps::healthy();
        ops2.wait_live_ok.store(false, Ordering::SeqCst);
        let ok2 = publish_with_ops(
            &layout2,
            false,
            SyncMode::Auto { login: false },
            || sig_unlocked(true),
            &ops2,
        )
        .unwrap();
        assert!(!ok2);
        assert_eq!(
            manifest_version(&layout2.installed.join("manifest.json")).as_deref(),
            Some("0.1.0-19")
        );
        assert_eq!(ops2.fallback_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn upstream_omarchy_drift_triggers_sync_even_when_version_matches() {
        let (_dir, layout) = setup_test_layout("0.1.0-20", "0.1.0-20");
        assert!(!plugin_sync_status(&layout).pending);
        // Simulate upstream Omarchy changing lock/Service.qml cleanly while anchors remain valid
        let svc = layout.upstream.join("lock/Service.qml");
        let updated = format!("// omarchy patch note\n{}", fs::read_to_string(&svc).unwrap());
        fs::write(&svc, updated).unwrap();
        let st = plugin_sync_status(&layout);
        assert!(st.pending);
        assert!(st.drifted_files.contains(&"lock/Service.qml".to_string()));
        let ops = MockOps::healthy();
        let ok = publish_with_ops(
            &layout,
            false,
            SyncMode::Auto { login: true },
            || sig_unlocked(true),
            &ops,
        )
        .unwrap();
        assert!(ok);
        assert!(!plugin_sync_status(&layout).pending);
    }

    #[test]
    fn auto_sync_locked_during_restart_restores_previous_plugin_and_defers() {
        let (_dir, layout) = setup_test_layout("0.1.0-20", "0.1.0-19");
        let ops = MockOps::healthy();
        ops.restart_ok.store(false, Ordering::SeqCst);
        ops.live_ok.store(false, Ordering::SeqCst);
        ops.wait_live_ok.store(false, Ordering::SeqCst);
        ops.locked_recheck.store(true, Ordering::SeqCst);

        let ok = publish_with_ops(
            &layout,
            false,
            SyncMode::Auto { login: false },
            || sig_unlocked(true),
            &ops,
        )
        .unwrap();
        assert!(ok);
        assert_eq!(
            manifest_version(&layout.installed.join("manifest.json")).as_deref(),
            Some("0.1.0-19")
        );
        let status = plugin_sync_status(&layout);
        assert!(status.pending);
        assert_eq!(status.deferred_reason.as_deref(), Some("locked"));
        assert_eq!(ops.fallback_calls.load(Ordering::SeqCst), 0);
    }
}
