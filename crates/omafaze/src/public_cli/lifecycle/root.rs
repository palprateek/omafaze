//! Fixed-path root transaction. Only the marked Rust instructions are
//! removed on teardown; unrelated PAM edits and legacy data are never removed.

use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use rustix::fs::{FlockOperation, fchown, flock};
use rustix::process::{Gid, Uid};
use serde::{Deserialize, Serialize};

use super::mutate::{LOGIN_DROP_IN, replace_key, theme_configuration};
use crate::public_cli::{
    CONFIG, engine, greetd_in_use, native_engine, on, prefix, sddm_in_use, status_user,
};

const STATE: &str = "/var/lib/omafaze";
const LEDGER: &str = "/var/lib/omafaze/rust-install";
const RECORD: &str = "/var/lib/omafaze/rust-install/state.json";
const RUST_GALLERY: &str = "/var/lib/omafaze/rust";
const PAM_LOCK: &str = "/etc/pam.d/omafaze-lock";
const VENDOR_POLKIT: &str = "/usr/lib/pam.d/polkit-1";
const SYSUSERS: &str = "/usr/lib/sysusers.d/omafaze.conf";
const TMPFILES: &str = "/usr/lib/tmpfiles.d/omafaze.conf";
const GREETD_CONFIG: &str = "/etc/greetd/config.toml";
const GREETD_RUN_CONFIG: &str = "/run/omafaze/greetd.toml";
const GREETD_DROP_IN: &str = "/etc/systemd/system/greetd.service.d/50-omafaze.conf";
const GREETD_LEGACY_DROP_IN: &str = "/etc/systemd/system/greetd.service.d/10-omafaze.conf";
const GREETD_STOCK_GREETER: &str = "/usr/share/omarchy/default/splash/greeter";
const CAMERA_DROP_IN_DIR: &str = "/etc/systemd/system/omafaze-scan@.service.d";
const CAMERA_DROP_IN: &str = "/etc/systemd/system/omafaze-scan@.service.d/50-camera.conf";
const BEGIN: &str = "# BEGIN Omafaze v1\n";
const END: &str = "# END Omafaze v1\n";
const NOTE_BEGIN: &str = "# BEGIN Omafaze password-note v1\n";
const NOTE_END: &str = "# END Omafaze password-note v1\n";
const LOCK_MARK: &str = "# Managed by Omafaze v1\n";
const THEME_MARK: &str =
    "# Omafaze login theme (omafaze disable login reverts to Omarchy's theme)\n";
const DROP_IN_MARK: &str = "# Omafaze: repair face sign-in before greetd starts";
const UNITS: [&str; 2] = ["omafaze-scan.socket", "omafaze.socket"];
const SERVICES: [&str; 2] = ["omafaze@*.service", "omafaze-scan@*.service"];

#[derive(Clone, Debug, PartialEq, Eq)]
struct Snapshot {
    bytes: Vec<u8>,
    mode: u32,
    gid: u32,
}

impl Snapshot {
    fn new(bytes: impl Into<Vec<u8>>, mode: u32) -> Self {
        Self {
            bytes: bytes.into(),
            mode,
            gid: 0,
        }
    }

    fn text(&self) -> Result<&str, String> {
        std::str::from_utf8(&self.bytes).map_err(|_| "configuration is not UTF-8".into())
    }

    fn with_text(&self, text: String) -> Self {
        Self {
            bytes: text.into_bytes(),
            ..self.clone()
        }
    }
}

fn io_context(path: &Path, e: impl std::fmt::Display) -> String {
    format!("{}: {e}", path.display())
}

fn snapshot(path: &Path) -> Result<Option<Snapshot>, String> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_context(path, e)),
    };
    if !meta.is_file() || meta.uid() != 0 || meta.mode() & 0o022 != 0 || meta.len() > 1024 * 1024 {
        return Err(io_context(path, "not a trusted regular file"));
    }
    let bytes = fs::read(path).map_err(|e| io_context(path, e))?;
    Ok(Some(Snapshot {
        bytes,
        mode: meta.mode() & 0o777,
        gid: meta.gid(),
    }))
}

fn require(path: &Path) -> Result<Snapshot, String> {
    snapshot(path)?.ok_or_else(|| io_context(path, "missing"))
}

fn safe_dir(path: &Path, mode: u32) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() && meta.uid() == 0 && meta.mode() & 0o022 == 0 => Ok(()),
        Ok(_) => Err(io_context(path, "not a trusted directory")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => fs::DirBuilder::new()
            .mode(mode)
            .create(path)
            .and_then(|()| fs::set_permissions(path, fs::Permissions::from_mode(mode)))
            .map_err(|e| io_context(path, e)),
        Err(e) => Err(io_context(path, e)),
    }
}

fn existing_dir(path: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(path).map_err(|e| io_context(path, e))?;
    if meta.is_dir() && meta.uid() == 0 && meta.mode() & 0o022 == 0 {
        Ok(())
    } else {
        Err(io_context(path, "not a trusted directory"))
    }
}

fn persist(path: &Path, value: Option<&Snapshot>) -> Result<(), String> {
    let Some(value) = value else {
        return match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(io_context(path, e)),
        };
    };
    let parent = path
        .parent()
        .ok_or_else(|| io_context(path, "invalid target"))?;
    existing_dir(parent)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent).map_err(|e| io_context(path, e))?;
    tmp.write_all(&value.bytes)
        .map_err(|e| io_context(path, e))?;
    fchown(
        tmp.as_file(),
        Some(Uid::ROOT),
        Some(Gid::from_raw(value.gid)),
    )
    .map_err(|e| io_context(path, e))?;
    tmp.as_file()
        .set_permissions(fs::Permissions::from_mode(value.mode))
        .map_err(|e| io_context(path, e))?;
    tmp.as_file().sync_all().map_err(|e| io_context(path, e))?;
    tmp.persist(path).map_err(|e| io_context(path, e))?;
    Ok(())
}

struct Change {
    path: PathBuf,
    before: Option<Snapshot>,
    after: Option<Snapshot>,
}

#[derive(Default)]
struct Transaction {
    planned: Vec<Change>,
    applied: usize,
}

impl Transaction {
    fn add(&mut self, path: impl Into<PathBuf>, before: Option<Snapshot>, after: Option<Snapshot>) {
        if before != after {
            self.planned.push(Change {
                path: path.into(),
                before,
                after,
            });
        }
    }

    fn apply(&mut self) -> Result<(), String> {
        self.apply_through(self.planned.len())
    }

    fn apply_through(&mut self, limit: usize) -> Result<(), String> {
        for change in &self.planned[self.applied..limit] {
            if snapshot(&change.path)? != change.before {
                return Err(io_context(
                    &change.path,
                    "changed during preflight; not overwritten",
                ));
            }
            persist(&change.path, change.after.as_ref())?;
            self.applied += 1;
        }
        Ok(())
    }

    fn rollback(&self) -> Vec<String> {
        self.planned[..self.applied]
            .iter()
            .rev()
            .filter_map(|c| {
                let result = if snapshot(&c.path).is_ok_and(|now| now == c.after) {
                    persist(&c.path, c.before.as_ref())
                } else {
                    Err(io_context(
                        &c.path,
                        "changed after publication; kept rather than overwritten",
                    ))
                };
                result.err()
            })
            .collect()
    }
}

#[derive(Default, Deserialize, Serialize)]
struct State {
    active: bool,
    config_owned: bool,
    polkit_created: bool,
}

fn read_state() -> Result<(Option<Snapshot>, State), String> {
    let existing = snapshot(Path::new(RECORD))?;
    let state = match &existing {
        Some(file) => {
            serde_json::from_slice(&file.bytes).map_err(|e| io_context(Path::new(RECORD), e))?
        }
        None => State::default(),
    };
    Ok((existing, state))
}

fn record(tx: &mut Transaction, before: Option<Snapshot>, state: &State) -> Result<(), String> {
    let after = serde_json::to_vec(state).map_err(|e| e.to_string())?;
    tx.add(RECORD, before, Some(Snapshot::new(after, 0o600)));
    Ok(())
}

#[derive(Clone, Copy)]
enum Lane {
    Sudo,
    Polkit,
    Sddm,
    OmarchyLogin,
}

impl Lane {
    fn file(self) -> &'static str {
        match self {
            Self::Sudo => "/etc/pam.d/sudo",
            Self::Polkit => "/etc/pam.d/polkit-1",
            Self::Sddm => "/etc/pam.d/sddm",
            Self::OmarchyLogin => "/etc/pam.d/omarchy-login",
        }
    }

    fn asset(self) -> &'static str {
        match self {
            Self::Sudo => "sudo.auth",
            Self::Polkit => "polkit-1.auth",
            Self::Sddm => "sddm.auth",
            Self::OmarchyLogin => "omarchy-login.auth",
        }
    }

    fn is_anchor(self, line: &str) -> bool {
        let mut words = line
            .split_ascii_whitespace()
            .take_while(|w| !w.starts_with('#'));
        matches!(
            (words.next(), words.next(), words.next(), self),
            (
                Some("auth"),
                Some("include" | "substack"),
                Some("system-auth"),
                Self::Sudo | Self::Polkit,
            ) | (
                Some("auth"),
                Some("required"),
                Some("pam_unix.so"),
                Self::Sudo | Self::Polkit
            ) | (
                Some("auth"),
                Some("include" | "substack"),
                Some("system-login"),
                Self::Sddm
            ) | (
                Some("auth"),
                Some("include" | "substack"),
                Some("greetd"),
                Self::OmarchyLogin
            )
        )
    }

    fn rendered(self) -> Result<String, String> {
        rendered(self.asset())
    }
}

fn rendered(name: &str) -> Result<String, String> {
    let path = prefix().join("share/omafaze/pam").join(name);
    let bytes = require(&path)?;
    Ok(bytes
        .text()?
        .replace("@PREFIX@", &prefix().to_string_lossy()))
}

fn password_note_fragment() -> String {
    format!(
        "auth       [success=ignore ignore=ignore default=ignore]  pam_exec.so quiet seteuid type=auth {}/bin/omafaze _pam-note-password\n",
        prefix().to_string_lossy()
    )
}

fn has_external_face(stack: &str) -> bool {
    stack.lines().any(|line| {
        line.split_ascii_whitespace()
            .take_while(|w| !w.starts_with('#'))
            .any(|w| matches!(w.rsplit('/').next(), Some("omafaze-pam" | "pam_omafaze.so")))
    })
}

fn strip_managed_block(stack: &str, begin: &str, end: &str, fragment: &str) -> Result<String, String> {
    let block = format!("{begin}{fragment}{end}");
    let Some((head, tail)) = stack.split_once(&block) else {
        return Err("managed PAM instructions changed; not overwritten".into());
    };
    if !head.is_empty() && !head.ends_with('\n') {
        return Err("multiple or unmanaged Omafaze PAM instructions; not overwritten".into());
    }
    Ok(format!("{head}{tail}"))
}

fn strip(stack: &str, fragment: &str) -> Result<String, String> {
    let has_face_mark = stack.contains(BEGIN.trim_end()) || stack.contains(END.trim_end());
    let has_note_mark =
        stack.contains(NOTE_BEGIN.trim_end()) || stack.contains(NOTE_END.trim_end());
    if !has_face_mark && !has_note_mark {
        return if has_external_face(stack) {
            Err("existing Omafaze PAM instructions are unmanaged; remove them with the previous installation first".into())
        } else {
            Ok(stack.into())
        };
    }
    let mut restored = if has_face_mark {
        strip_managed_block(stack, BEGIN, END, fragment)?
    } else {
        stack.to_string()
    };
    if restored.contains(NOTE_BEGIN.trim_end()) || restored.contains(NOTE_END.trim_end()) {
        restored = strip_managed_block(&restored, NOTE_BEGIN, NOTE_END, &password_note_fragment())?;
    }
    if restored.contains(BEGIN.trim_end())
        || restored.contains(END.trim_end())
        || restored.contains(NOTE_BEGIN.trim_end())
        || restored.contains(NOTE_END.trim_end())
        || has_external_face(&restored)
    {
        return Err("multiple or unmanaged Omafaze PAM instructions; not overwritten".into());
    }
    Ok(restored)
}

fn populated(lane: Lane, text: &str, fragment: &str) -> Result<String, String> {
    let clean = strip(text, fragment)?;
    let mut anchors = clean
        .match_indices('\n')
        .map(|(n, _)| n + 1)
        .chain(std::iter::once(0))
        .filter(|&pos| lane.is_anchor(clean[pos..].lines().next().unwrap_or_default()));
    let Some(anchor) = anchors.next().filter(|_| anchors.next().is_none()) else {
        return Err(format!(
            "{} has a layout Omafaze does not recognize; nothing was changed",
            lane.file()
        ));
    };
    let anchor_end = match clean[anchor..].find('\n') {
        Some(len) => anchor + len + 1,
        None => clean.len(),
    };
    let note = password_note_fragment();
    let sep = if clean[..anchor_end].ends_with('\n') {
        ""
    } else {
        "\n"
    };
    Ok(format!(
        "{}{BEGIN}{fragment}{END}{}{sep}{NOTE_BEGIN}{note}{NOTE_END}{}",
        &clean[..anchor],
        &clean[anchor..anchor_end],
        &clean[anchor_end..]
    ))
}

fn draft(lane: Lane) -> Result<(Option<Snapshot>, Snapshot), String> {
    let path = Path::new(lane.file());
    let before = snapshot(path)?;
    let source = match &before {
        Some(content) => content.clone(),
        None if matches!(lane, Lane::Polkit) => require(Path::new(VENDOR_POLKIT))?,
        None => return Err(io_context(path, "missing")),
    };
    let after = populated(lane, source.text()?, &lane.rendered()?)?;
    Ok((before, source.with_text(after)))
}

/// Which greeter `command =` line `/etc/greetd/config.toml` should name.
#[derive(Clone, Copy, PartialEq, Eq)]
enum GreetdChange {
    OurGreeter,
    StockGreeter,
}

impl GreetdChange {
    fn paths(self) -> (String, String) {
        let ours = prefix()
            .join("share/omafaze/greetd/greeter")
            .to_string_lossy()
            .into_owned();
        match self {
            Self::OurGreeter => (GREETD_STOCK_GREETER.to_string(), ours),
            Self::StockGreeter => (ours, GREETD_STOCK_GREETER.to_string()),
        }
    }
}

/// Rewrite the `command =` line of greetd's `[default_session]`, keeping the
/// user argument `omarchy-system-login` wrote. `None` means it already points
/// where it should. An unrelated command is never overwritten.
fn greetd_text(text: &str, change: GreetdChange) -> Result<Option<String>, String> {
    let (from, to) = change.paths();
    let mut result = String::with_capacity(text.len());
    let mut section = String::new();
    let mut section_seen = false;
    let mut command_seen = false;
    let mut changed = false;
    for line in text.split_inclusive('\n') {
        let body = line.trim_end_matches('\n');
        let trimmed = body.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            section = trimmed.trim_matches(['[', ']']).trim().to_ascii_lowercase();
            section_seen |= section == "default_session";
        } else if section == "default_session"
            && let Some((key, value)) = trimmed.split_once('=')
            && key.trim() == "command"
        {
            let Some(start) = value.find('"') else {
                return Err(format!("{GREETD_CONFIG} has an unquoted login command"));
            };
            let rest = &value[start + 1..];
            let Some(end) = rest.find('"') else {
                return Err(format!("{GREETD_CONFIG} has an unterminated login command"));
            };
            let command = &rest[..end];
            if command == to || command.starts_with(&format!("{to} ")) {
                result.push_str(line);
            } else if command == from || command.starts_with(&format!("{from} ")) {
                let arguments = &command[from.len()..];
                let indent = &body[..body.len() - body.trim_start().len()];
                result.push_str(&format!("{indent}command = \"{to}{arguments}\""));
                if line.ends_with('\n') {
                    result.push('\n');
                }
                changed = true;
            } else {
                return Err(format!(
                    "{GREETD_CONFIG} does not run Omarchy's login screen; not overwritten"
                ));
            }
            command_seen = true;
            continue;
        }
        result.push_str(line);
    }
    if !section_seen {
        return Err(format!("{GREETD_CONFIG} has no [default_session]"));
    }
    if !command_seen {
        return Err(format!("{GREETD_CONFIG} has no login command"));
    }
    Ok(changed.then_some(result))
}

fn greetd_config(change: GreetdChange) -> Result<(Option<Snapshot>, Snapshot), String> {
    let before = require(Path::new(GREETD_CONFIG))?;
    let after = greetd_text(before.text()?, change)?
        .unwrap_or_else(|| before.text().expect("checked above").to_owned());
    Ok((Some(before.clone()), before.with_text(after)))
}

fn greetd_drop_in() -> Snapshot {
    let bin = prefix().join("bin/omafaze");
    Snapshot::new(
        format!(
            "{DROP_IN_MARK} (omafaze disable login removes this)\n\
             [Service]\n\
             ExecStartPre=-{} _greetd-prepare\n\
             ExecStart=\n\
             ExecStart=/bin/sh -c 'if [ -r {GREETD_RUN_CONFIG} ]; then exec /usr/bin/greetd --config {GREETD_RUN_CONFIG}; fi; exec /usr/bin/greetd'\n",
            bin.display()
        ),
        0o644,
    )
}

/// Build `/run/omafaze/greetd.toml` from `/etc/greetd/config.toml` without
/// mutating `/etc/greetd/config.toml` (matches PR #26). Wraps the greeter
/// command with an inline fallback to Omarchy's stock greeter so even
/// uninstalling while `greetd` is running stays safe.
fn render_greetd_run_config(stock_toml: &str) -> Result<String, String> {
    let ours = prefix()
        .join("share/omafaze/greetd/greeter")
        .to_string_lossy()
        .into_owned();
    let mut result = String::with_capacity(stock_toml.len() + 160);
    let mut section = String::new();
    let mut changed = false;
    for line in stock_toml.split_inclusive('\n') {
        let body = line.trim_end_matches('\n');
        let trimmed = body.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            section = trimmed.trim_matches(['[', ']']).trim().to_ascii_lowercase();
        } else if section == "default_session"
            && let Some((key, value)) = trimmed.split_once('=')
            && key.trim() == "command"
        {
            let Some(start) = value.find('"') else {
                return Err(format!("{GREETD_CONFIG} has an unquoted login command"));
            };
            let rest = &value[start + 1..];
            let Some(end) = rest.find('"') else {
                return Err(format!("{GREETD_CONFIG} has an unterminated login command"));
            };
            let command = &rest[..end];
            let args = if let Some(a) = command.strip_prefix(GREETD_STOCK_GREETER) {
                a.trim()
            } else if let Some(a) = command.strip_prefix(&ours) {
                a.trim()
            } else {
                return Err(format!(
                    "{GREETD_CONFIG} does not run Omarchy's login screen; not wrapped"
                ));
            };
            if !args
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b' ' | b'_' | b'-' | b'.'))
            {
                return Err(format!("{GREETD_CONFIG} has unexpected greeter arguments"));
            }
            let indent = &body[..body.len() - body.trim_start().len()];
            let tail = if args.is_empty() {
                String::new()
            } else {
                format!(" {args}")
            };
            result.push_str(&format!(
                "{indent}command = \"/bin/sh -c 'if [ -x {ours} ]; then exec {ours} \\\"$@\\\"; fi; exec {GREETD_STOCK_GREETER} \\\"$@\\\"' _{tail}\""
            ));
            if line.ends_with('\n') {
                result.push('\n');
            }
            changed = true;
            continue;
        }
        result.push_str(line);
    }
    if !changed {
        return Err(format!("{GREETD_CONFIG} has no [default_session] command"));
    }
    Ok(result)
}

fn write_greetd_run_config() -> Result<(), String> {
    let stock = require(Path::new(GREETD_CONFIG))?;
    let clean = greetd_text(stock.text()?, GreetdChange::StockGreeter)?
        .unwrap_or_else(|| stock.text().unwrap_or_default().to_owned());
    let rendered = render_greetd_run_config(&clean)?;
    safe_dir(Path::new("/run/omafaze"), 0o755)?;
    persist(
        Path::new(GREETD_RUN_CONFIG),
        Some(&Snapshot::new(rendered, 0o644)),
    )
}

/// Conditional systemd drop-in granting `omafaze-scan@.service` media devices
/// only when the selected camera uses `libcamera` or a `qcom-camss` pipeline.
/// The root broker (`omafaze@.service`) never receives camera/media access.
pub(crate) fn camera_access_content(backend: &str) -> Option<&'static str> {
    match backend {
        "libcamera" => Some(
            "# Written by Omafaze (camera-access): the camera is read through libcamera.\n\
             [Service]\n\
             DeviceAllow=char-media rw\n\
             DeviceAllow=char-dma_heap rw\n\
             DeviceAllow=/dev/udmabuf rw\n\
             Environment=LIBCAMERA_LOG_LEVELS=*:ERROR\n",
        ),
        "media" => Some(
            "# Written by Omafaze (camera-access): the IR camera sits behind a camera pipeline.\n\
             [Service]\n\
             DeviceAllow=char-media rw\n",
        ),
        _ => None,
    }
}

pub(crate) fn sync_camera_access() -> Result<(), String> {
    let probe = Command::new(engine()).arg("probe").output().ok();
    let line = probe
        .as_ref()
        .filter(|o| o.status.success())
        .map(crate::public_cli::text)
        .unwrap_or_default();
    let backend = crate::public_cli::tsv(&line, 5);
    let path = Path::new(CAMERA_DROP_IN);
    let dir = Path::new(CAMERA_DROP_IN_DIR);
    if let Some(content) = camera_access_content(backend) {
        let want = Snapshot::new(content, 0o644);
        if snapshot(path)?.as_ref() != Some(&want) {
            safe_dir(dir, 0o755)?;
            persist(path, Some(&want))?;
            let _ = ctl(&["daemon-reload"]);
        }
    } else if path.is_file() {
        persist(path, None)?;
        let _ = fs::remove_dir(dir);
        let _ = ctl(&["daemon-reload"]);
    }
    Ok(())
}

fn remove_camera_access() {
    let _ = fs::remove_file(CAMERA_DROP_IN);
    let _ = fs::remove_dir(CAMERA_DROP_IN_DIR);
}

fn greetd_drop_in_owned() -> Result<Option<Snapshot>, String> {
    let before = snapshot(Path::new(GREETD_DROP_IN))?;
    if before
        .as_ref()
        .is_some_and(|file| !file.bytes.starts_with(DROP_IN_MARK.as_bytes()))
    {
        return Err(format!(
            "{GREETD_DROP_IN} is not managed by Omafaze; not overwritten"
        ));
    }
    Ok(before)
}

pub(super) fn acceptable_login() -> Result<(), String> {
    if greetd_in_use() {
        draft(Lane::OmarchyLogin)?;
        require(&prefix().join("share/omafaze/greetd/greeter"))?;
        require(&prefix().join("share/omafaze/greetd/greeter.lua"))?;
        require(&prefix().join("share/omafaze/greetd/ui/greeter.qml"))?;
        let config = require(Path::new(GREETD_CONFIG))?;
        greetd_text(config.text()?, GreetdChange::OurGreeter)?;
        return Ok(());
    }
    draft(Lane::Sddm)?;
    require(Path::new("/usr/share/sddm/themes/omafaze/Main.qml"))?;
    Ok(())
}

pub(super) fn preflight_pam(login: bool) -> Result<(), String> {
    existing_dir(Path::new("/etc/pam.d"))?;
    for path in [
        "/etc/pam.d/sudo",
        "/etc/pam.d/polkit-1",
        "/etc/pam.d/sddm",
        "/etc/pam.d/omarchy-login",
    ] {
        if let Some(stack) = snapshot(Path::new(path))?
            && stack.text()?.lines().any(|line| {
                line.split_ascii_whitespace()
                    .take_while(|word| !word.starts_with('#'))
                    .any(|word| {
                        matches!(
                            word.rsplit('/').next(),
                            Some("omaface-pam" | "pam_omaface.so")
                        )
                    })
            })
        {
            return Err(format!(
                "{path} still uses omaFace. Run `omaface uninstall --keep-data` before setting up Omafaze."
            ));
        }
    }
    if Path::new("/etc/sddm.conf.d/20-omaface.conf").exists() {
        return Err(
            "omaFace still manages the SDDM theme. Run `omaface uninstall --keep-data` first."
                .into(),
        );
    }
    draft(Lane::Sudo)?;
    draft(Lane::Polkit)?;
    if login {
        acceptable_login()?;
    }
    lock_stack()?;
    Ok(())
}

pub(super) fn check_payload() -> Result<(), String> {
    for file in [
        prefix().join("lib/omafaze/omafaze-engine"),
        prefix().join("lib/omafaze/omafaze-pam"),
        prefix().join("lib/omafaze/pam_omafaze.so"),
        prefix().join("share/omafaze/config"),
        prefix().join("share/omafaze/hooks/post-update"),
        PathBuf::from("/usr/lib/security/pam_exec.so"),
        PathBuf::from(SYSUSERS),
        PathBuf::from(TMPFILES),
    ] {
        // Executables and libraries exceed the size cap used for config text.
        if !fs::symlink_metadata(&file)
            .is_ok_and(|m| m.is_file() && m.uid() == 0 && m.mode() & 0o022 == 0)
        {
            return Err(io_context(&file, "missing or not owned by the package"));
        }
    }
    for name in [
        "omafaze.socket",
        "omafaze@.service",
        "omafaze-scan.socket",
        "omafaze-scan@.service",
    ] {
        require(&Path::new("/usr/lib/systemd/system").join(name))?;
    }
    Ok(())
}

fn lock_stack() -> Result<(Option<Snapshot>, Snapshot), String> {
    let before = snapshot(Path::new(PAM_LOCK))?;
    let after = format!("{LOCK_MARK}{}", rendered("omafaze-lock")?);
    if before
        .as_ref()
        .is_some_and(|current| current.bytes != after.as_bytes())
    {
        return Err(format!(
            "{PAM_LOCK} is not the managed Rust stack; not overwritten"
        ));
    }
    Ok((before, Snapshot::new(after, 0o644)))
}

fn configure_command(tool: &str, args: &[&str]) -> bool {
    Command::new("/usr/bin/timeout")
        .args(["30", tool])
        .args(args)
        .env_clear()
        .env("PATH", "/usr/bin")
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn ctl(args: &[&str]) -> bool {
    configure_command("/usr/bin/systemctl", args)
}

#[derive(Clone, Copy)]
struct UnitState {
    active: bool,
    enabled: bool,
}

fn unit_state(name: &str) -> UnitState {
    UnitState {
        active: ctl(&["is-active", "--quiet", name]),
        enabled: ctl(&["is-enabled", "--quiet", name]),
    }
}

fn restore_units(before: [UnitState; 2]) -> Vec<String> {
    let mut errors = Vec::new();
    for (name, old) in UNITS.into_iter().zip(before).rev() {
        let now = unit_state(name);
        if now.enabled != old.enabled
            && !ctl(&[if old.enabled { "enable" } else { "disable" }, name])
        {
            errors.push(format!("could not restore enable state of {name}"));
        }
        if now.active != old.active && !ctl(&[if old.active { "start" } else { "stop" }, name]) {
            errors.push(format!("could not restore activity of {name}"));
        }
    }
    errors
}

fn failure(message: String, tx: &Transaction, prior_units: [UnitState; 2]) -> String {
    let mut errors = tx.rollback();
    errors.extend(restore_units(prior_units));
    if errors.is_empty() {
        message
    } else {
        format!("{message}; rollback incomplete: {}", errors.join("; "))
    }
}

fn socket_ready(path: &str, mode: u32) -> bool {
    fs::symlink_metadata(path)
        .is_ok_and(|s| s.file_type().is_socket() && s.mode() & 0o777 == mode && s.uid() == 0)
}

fn installed_invocation() -> Result<(), String> {
    if std::env::current_exe().is_ok_and(|path| path == prefix().join("bin/omafaze")) {
        Ok(())
    } else {
        Err("refusing system changes from a worktree; use the installed omafaze command".into())
    }
}

fn lock() -> Result<File, String> {
    safe_dir(Path::new(STATE), 0o755)?;
    safe_dir(Path::new(LEDGER), 0o700)?;
    let lock = File::open(LEDGER).map_err(|e| io_context(Path::new(LEDGER), e))?;
    flock(&lock, FlockOperation::NonBlockingLockExclusive)
        .map_err(|e| format!("another setup or uninstall may be running: {e}"))?;
    Ok(lock)
}

fn backups(tx: &Transaction) -> Result<(), String> {
    let dir = Path::new(LEDGER).join("backups");
    safe_dir(&dir, 0o700)?;
    for c in &tx.planned {
        if c.path.parent() == Some(Path::new("/etc/pam.d"))
            && let (Some(old), Some(name)) = (&c.before, c.path.file_name())
        {
            let backup = dir.join(name);
            if snapshot(&backup)?.is_none() {
                persist(&backup, Some(&Snapshot::new(old.bytes.clone(), 0o600)))?;
            }
        }
    }
    Ok(())
}

fn draft_setup(login: bool, webcam: bool) -> Result<(Transaction, String), String> {
    let mut tx = Transaction::default();
    let config = snapshot(Path::new(CONFIG))?;
    let default = require(&prefix().join("share/omafaze/config"))?;
    let base = config.as_ref().unwrap_or(&default);
    let mut settings = base.text()?.to_owned();
    if !login {
        settings = replace_key(&settings, "login", "off");
    }
    if webcam && !on(&settings, "rgb_fallback") {
        settings = replace_key(&settings, "rgb_fallback", "on");
    }
    tx.add(
        CONFIG,
        config.clone(),
        Some(base.with_text(settings.clone())),
    );
    for lane in [Lane::Sudo, Lane::Polkit] {
        let (before, after) = draft(lane)?;
        tx.add(lane.file(), before, Some(after));
    }
    let (before, after) = lock_stack()?;
    tx.add(PAM_LOCK, before, Some(after));
    if login {
        if greetd_in_use() {
            let (before, after) = draft(Lane::OmarchyLogin)?;
            tx.add(Lane::OmarchyLogin.file(), before, Some(after));
            // Migrate off legacy `/etc/greetd/config.toml` rewrites cleanly:
            // restore stock `/etc/greetd/config.toml` and use the drop-in +
            // `/run/omafaze/greetd.toml` wrapper instead (PR #26 design).
            let (before, after) = greetd_config(GreetdChange::StockGreeter)?;
            tx.add(GREETD_CONFIG, before, Some(after));
            if let Some(old) = snapshot(Path::new(GREETD_LEGACY_DROP_IN))?
                && old.bytes.starts_with(DROP_IN_MARK.as_bytes())
            {
                tx.add(GREETD_LEGACY_DROP_IN, Some(old), None);
            }
            let before = greetd_drop_in_owned()?;
            tx.add(GREETD_DROP_IN, before, Some(greetd_drop_in()));
        } else {
            let (before, after) = draft(Lane::Sddm)?;
            tx.add(Lane::Sddm.file(), before, Some(after));
        }
    }
    // greetd does not read SDDM's PAM or theme. Leftovers from Omarchy 4.5
    // are removed as part of the migration, and when login is off on SDDM.
    if greetd_in_use() || !login {
        if let Some(before) = snapshot(Path::new(Lane::Sddm.file()))?
            && before.text()?.contains(BEGIN)
        {
            let after = before.with_text(strip(before.text()?, &Lane::Sddm.rendered()?)?);
            tx.add(Lane::Sddm.file(), Some(before), Some(after));
        }
        if let Some(before) = owned_theme()? {
            tx.add(LOGIN_DROP_IN, Some(before), None);
        }
    }
    Ok((tx, settings))
}

pub(super) fn preview_setup(login: bool, webcam: bool) -> Result<(), String> {
    let (tx, settings) = draft_setup(login, webcam)?;
    if tx.planned.is_empty() {
        println!("  PAM and config already match the proposed file changes.");
    }
    for change in &tx.planned {
        let action = match (&change.before, &change.after) {
            (None, _) => "Create",
            (_, None) => "Remove",
            _ => "Update",
        };
        println!("  {action} {}", change.path.display());
    }
    if !login {
        println!("  Leave login-screen face sign-in off (set login=on to install it).");
    } else if greetd_in_use() {
        println!(
            "  Install greetd face sign-in: PAM, the Omafaze greeter, and its boot-time repair."
        );
        println!("  The login screen scans a face and keeps the password field as fallback.");
    } else if on(&settings, "login") {
        println!("  Set {LOGIN_DROP_IN} only if the user already has a Rust enrollment.");
    } else {
        println!("  Leave the SDDM theme unchanged (face login is off).");
    }
    if webcam {
        println!("  Use rgb_fallback=on.");
    }
    println!("  Back up any existing PAM files that change under {LEDGER}/backups.");
    println!("  Record setup state in {RECORD}.");
    println!("  Prepare scanner account and runtime directories with sysusers and tmpfiles.");
    println!(
        "  Reload systemd and enable/start {} and {}.",
        UNITS[0], UNITS[1]
    );
    Ok(())
}

pub(super) fn setup(login: bool, webcam: bool) -> Result<(), String> {
    installed_invocation()?;
    check_payload()?;
    if !native_engine(&engine()) {
        return Err("setup requires the Rust Omafaze package".into());
    }
    if login && !greetd_in_use() && !sddm_in_use() {
        return Err("no supported login manager is active".into());
    }
    preflight_pam(login)?;
    let _lock = lock()?;
    let (before_state, mut state) = read_state()?;
    let config_dir = Path::new("/etc/omafaze");
    safe_dir(config_dir, 0o755)?;
    // Repair installs created under a restrictive sudo umask. The scanner
    // and desktop clients need to traverse this directory to read config.
    fs::set_permissions(config_dir, fs::Permissions::from_mode(0o755))
        .map_err(|e| io_context(config_dir, e))?;
    if login && greetd_in_use() {
        safe_dir(Path::new("/etc/greetd"), 0o755)?;
        safe_dir(Path::new("/etc/systemd/system/greetd.service.d"), 0o755)?;
    }
    let (mut tx, settings) = draft_setup(login, webcam)?;
    for change in tx.planned.iter().filter(|change| change.before.is_none()) {
        state.config_owned |= change.path == Path::new(CONFIG);
        state.polkit_created |= change.path == Path::new(Lane::Polkit.file());
    }
    if login
        && !greetd_in_use()
        && on(&settings, "login")
        && status_user()
            .ok()
            .is_some_and(|user| !crate::public_cli::appearances(&engine(), &user).is_empty())
        && let Some(content) = theme_configuration()?
    {
        safe_dir(Path::new("/etc/sddm.conf.d"), 0o755)?;
        let before = owned_theme()?;
        tx.add(LOGIN_DROP_IN, before, Some(Snapshot::new(content, 0o644)));
    }
    state.active = true;
    let pre_state = tx.planned.len();
    record(&mut tx, before_state, &state)?;
    let publish_marker = if tx.planned.len() > pre_state {
        tx.planned.rotate_right(1);
        1
    } else {
        0
    };
    backups(&tx)?;

    let before = UNITS.map(unit_state);
    let result = (|| {
        // Leave a recognizable cleanup marker even if the process is killed
        // between activation and publishing all PAM files.
        tx.apply_through(publish_marker)?;
        if !configure_command("/usr/bin/systemd-sysusers", &[SYSUSERS])
            || !configure_command("/usr/bin/systemd-tmpfiles", &["--create", TMPFILES])
            || !ctl(&["daemon-reload"])
        {
            return Err("could not prepare scanner services; PAM was not changed".into());
        }
        for unit in UNITS {
            if !ctl(&["enable", "--now", unit]) || !unit_state(unit).active {
                return Err(format!("could not start {unit}; PAM was not changed"));
            }
        }
        if !socket_ready("/run/omafaze.sock", 0o666)
            || !socket_ready("/run/omafaze-scan.sock", 0o600)
        {
            return Err("socket ownership or permissions do not match the package".into());
        }
        tx.apply()?;
        sync_camera_access()?;
        if login && greetd_in_use() {
            let _ = write_greetd_run_config();
            let _ = ctl(&["daemon-reload"]);
        }
        Ok(())
    })();
    result.map_err(|error| failure(error, &tx, before))?;
    println!("  system setup complete");
    Ok(())
}

fn owned_theme() -> Result<Option<Snapshot>, String> {
    let before = snapshot(Path::new(LOGIN_DROP_IN))?;
    if before
        .as_ref()
        .is_some_and(|file| !file.bytes.starts_with(THEME_MARK.as_bytes()))
    {
        return Err(format!(
            "{LOGIN_DROP_IN} is not the managed Omafaze theme; not overwritten"
        ));
    }
    Ok(before)
}

/// Switch greetd face sign-in on or off outside `omafaze setup`. `enable`
/// requires an active setup so the PAM helper and broker exist; `disable`
/// is safe to run on a half-installed system.
pub(crate) fn set_greetd_login(enable: bool) -> Result<(), String> {
    let mut tx = Transaction::default();
    if enable {
        let (_, state) = read_state()?;
        if !state.active {
            return Err("run `omafaze setup` before enabling login".into());
        }
        let (before, after) = draft(Lane::OmarchyLogin)?;
        tx.add(Lane::OmarchyLogin.file(), before, Some(after));
        let (before, after) = greetd_config(GreetdChange::StockGreeter)?;
        tx.add(GREETD_CONFIG, before, Some(after));
        if let Some(old) = snapshot(Path::new(GREETD_LEGACY_DROP_IN))?
            && old.bytes.starts_with(DROP_IN_MARK.as_bytes())
        {
            tx.add(GREETD_LEGACY_DROP_IN, Some(old), None);
        }
        let before = greetd_drop_in_owned()?;
        let after = greetd_drop_in();
        if before.as_ref() != Some(&after) {
            if let Some(parent) = Path::new(GREETD_DROP_IN).parent() {
                safe_dir(parent, 0o755)?;
            }
            tx.add(GREETD_DROP_IN, before, Some(after));
        }
        tx.apply()?;
        write_greetd_run_config()?;
        let _ = ctl(&["daemon-reload"]);
        return Ok(());
    } else {
        if let Some(before) = snapshot(Path::new(Lane::OmarchyLogin.file()))?
            && before.text()?.contains(BEGIN)
        {
            let after = before.with_text(strip(before.text()?, &Lane::OmarchyLogin.rendered()?)?);
            tx.add(Lane::OmarchyLogin.file(), Some(before), Some(after));
        }
        if let Some(before) = snapshot(Path::new(GREETD_CONFIG))?
            && let Ok(Some(restored)) = greetd_text(before.text()?, GreetdChange::StockGreeter)
        {
            tx.add(
                GREETD_CONFIG,
                Some(before.clone()),
                Some(before.with_text(restored)),
            );
        }
        for path in [GREETD_DROP_IN, GREETD_LEGACY_DROP_IN] {
            if let Some(before) = snapshot(Path::new(path))?
                && before.bytes.starts_with(DROP_IN_MARK.as_bytes())
            {
                tx.add(path, Some(before), None);
            }
        }
        let _ = fs::remove_file(GREETD_RUN_CONFIG);
    }
    tx.apply()?;
    let _ = ctl(&["daemon-reload"]);
    Ok(())
}

/// Runs as greetd's `ExecStartPre`: re-apply the login integration if an
/// Omarchy update replaced a package-owned file. It never blocks the login
/// screen; a failure here leaves the stock password path working.
pub(super) fn greetd_prepare() -> Result<(), String> {
    if !greetd_in_use() {
        return Ok(());
    }
    let (_, state) = read_state()?;
    if !state.active {
        return Ok(());
    }
    let config = fs::read_to_string(CONFIG).unwrap_or_default();
    if !on(&config, "login") {
        return Ok(());
    }
    let mut tx = Transaction::default();
    let (before, after) = draft(Lane::OmarchyLogin)?;
    tx.add(Lane::OmarchyLogin.file(), before, Some(after));
    let (before, after) = greetd_config(GreetdChange::StockGreeter)?;
    tx.add(GREETD_CONFIG, before, Some(after));
    if let Some(old) = snapshot(Path::new(GREETD_LEGACY_DROP_IN))?
        && old.bytes.starts_with(DROP_IN_MARK.as_bytes())
    {
        tx.add(GREETD_LEGACY_DROP_IN, Some(old), None);
    }
    let before = greetd_drop_in_owned()?;
    let after = greetd_drop_in();
    if before.as_ref() != Some(&after) {
        if let Some(parent) = Path::new(GREETD_DROP_IN).parent() {
            safe_dir(parent, 0o755)?;
        }
        tx.add(GREETD_DROP_IN, before, Some(after));
    }
    tx.apply()?;
    write_greetd_run_config()
}

pub(super) fn teardown(keep: bool) -> Result<(), String> {
    installed_invocation()?;
    match fs::symlink_metadata(LEDGER) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            println!("No Rust system setup to remove.");
            return Ok(());
        }
        Ok(_) => {}
        Err(e) => return Err(io_context(Path::new(LEDGER), e)),
    }
    let _lock = lock()?;
    let (before_state, mut state) = read_state()?;
    if before_state.is_none() {
        println!("No Rust system setup to remove.");
        return Ok(());
    }
    let mut tx = Transaction::default();
    if state.active {
        for lane in [Lane::Sudo, Lane::Polkit, Lane::Sddm, Lane::OmarchyLogin] {
            let path = lane.file();
            let Some(before) = snapshot(Path::new(path))? else {
                continue;
            };
            let restored = strip(before.text()?, &lane.rendered()?)?;
            if before.text()?.contains(BEGIN) && !restored.lines().any(|line| lane.is_anchor(line))
            {
                return Err(format!(
                    "{path} has lost its password fallback; not overwritten"
                ));
            }
            let vendor = matches!(lane, Lane::Polkit)
                && state.polkit_created
                && snapshot(Path::new(VENDOR_POLKIT))?
                    .is_some_and(|v| v.bytes == restored.as_bytes());
            let after = (!vendor).then(|| before.with_text(restored));
            tx.add(path, Some(before), after);
        }
        if let (Some(before), _) = lock_stack()? {
            tx.add(PAM_LOCK, Some(before), None);
        }
        if let Some(before) = owned_theme()? {
            tx.add(LOGIN_DROP_IN, Some(before), None);
        }
        if let Some(before) = snapshot(Path::new(GREETD_CONFIG))?
            && let Ok(Some(restored)) = greetd_text(before.text()?, GreetdChange::StockGreeter)
        {
            tx.add(
                GREETD_CONFIG,
                Some(before.clone()),
                Some(before.with_text(restored)),
            );
        }
        for path in [GREETD_DROP_IN, GREETD_LEGACY_DROP_IN] {
            if let Some(before) = snapshot(Path::new(path))?
                && before.bytes.starts_with(DROP_IN_MARK.as_bytes())
            {
                tx.add(path, Some(before), None);
            }
        }
        let _ = fs::remove_file(GREETD_RUN_CONFIG);
        remove_camera_access();
        state.polkit_created = false;
    }
    if !keep && state.config_owned {
        tx.add(CONFIG, snapshot(Path::new(CONFIG))?, None);
        state.config_owned = false;
    }
    let was_active = state.active;
    state.active = false;
    let pre_state = tx.planned.len();
    record(&mut tx, before_state, &state)?;
    let before = UNITS.map(unit_state);
    let result = (|| {
        tx.apply_through(pre_state)?;
        if was_active {
            for unit in UNITS.into_iter().rev() {
                if !ctl(&["disable", "--now", unit])
                    || unit_state(unit).active
                    || unit_state(unit).enabled
                {
                    return Err(format!("could not stop {unit}"));
                }
            }
            // A socket stop prevents new starts. Also stop existing broker
            // and scanner instances before touching template data.
            if !ctl(&["stop", SERVICES[0], SERVICES[1]]) {
                return Err("could not stop the active Omafaze instances".into());
            }
        }
        tx.apply()
    })();
    result.map_err(|error| failure(error, &tx, before))?;
    if !keep {
        let path = Path::new(RUST_GALLERY);
        match fs::symlink_metadata(path) {
            Ok(_) => {
                existing_dir(path)?;
                fs::remove_dir_all(path).map_err(|e| io_context(path, e))?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(io_context(path, e)),
        }
        println!("Deleted the Rust gallery and any configuration created by Rust setup.");
    } else {
        println!("Kept the Rust gallery and /etc/omafaze/config.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAGMENT: &str = "auth sufficient /usr/lib/omafaze/pam_omafaze.so\n";

    #[test]
    fn pam_edit_is_idempotent_and_preserves_stock_bytes() {
        let stock = "# comment\r\nauth sufficient pam_fprintd.so\r\n\
                     auth\tinclude\tsystem-auth   # password\r\n";
        let installed = populated(Lane::Sudo, stock, FRAGMENT).unwrap();
        assert!(installed.contains(&format!("{FRAGMENT}{END}auth\tinclude")));
        assert!(installed.contains(&format!("{NOTE_BEGIN}{}", password_note_fragment())));
        let legacy = format!("# comment\r\nauth sufficient pam_fprintd.so\r\n{BEGIN}{FRAGMENT}{END}auth\tinclude\tsystem-auth   # password\r\n");
        assert_eq!(strip(&legacy, FRAGMENT).unwrap(), stock);
        assert_eq!(populated(Lane::Sudo, &legacy, FRAGMENT).unwrap(), installed);
        assert_eq!(
            populated(Lane::Sudo, &installed, FRAGMENT).unwrap(),
            installed
        );
        assert_eq!(strip(&installed, FRAGMENT).unwrap(), stock);
    }

    #[test]
    fn refusing_ambiguous_or_unmanaged_pam_stacks() {
        for stack in [
            "auth include system-auth\nauth required pam_unix.so\n",
            "auth required pam_unknown.so\n",
            "auth sufficient pam_exec.so /usr/lib/omafaze/omafaze-pam\nauth include system-auth\n",
            "# BEGIN Omafaze v1\nauth required pam_unix.so\n",
        ] {
            assert!(populated(Lane::Sudo, stack, FRAGMENT).is_err(), "{stack}");
        }
    }

    #[test]
    fn greetd_login_pam_edit_is_idempotent_and_preserves_stock_bytes() {
        let stock = "auth      include                     greetd\n\
                     auth      [success=ignore ignore=ignore default=1]  pam_exec.so quiet quiet_log /bin/sh -c true\n\
                     account   include                     greetd\n";
        let installed = populated(Lane::OmarchyLogin, stock, FRAGMENT).unwrap();
        assert!(installed.contains(&format!("{BEGIN}{FRAGMENT}{END}auth      include")));
        let note_idx = installed.find(NOTE_END).unwrap();
        let guard_idx = installed.find("auth      [success=ignore").unwrap();
        assert!(note_idx < guard_idx, "password-note must sit before keyring guard");
        assert_eq!(
            populated(Lane::OmarchyLogin, &installed, FRAGMENT).unwrap(),
            installed
        );
        assert_eq!(strip(&installed, FRAGMENT).unwrap(), stock);
    }

    #[test]
    fn greetd_config_swaps_only_omarchys_greeter_command() {
        let (_, ours) = GreetdChange::OurGreeter.paths();
        let stock = "[terminal]\nvt = 1\n\n[default_session]\n\
                     command = \"/usr/share/omarchy/default/splash/greeter prateek\"\n\
                     user = \"greeter\"\n";
        let swapped = greetd_text(stock, GreetdChange::OurGreeter)
            .unwrap()
            .expect("stock config changes");
        assert!(
            swapped.contains(&format!("command = \"{ours} prateek\"")),
            "{swapped}"
        );
        assert!(
            greetd_text(&swapped, GreetdChange::OurGreeter)
                .unwrap()
                .is_none()
        );
        let restored = greetd_text(&swapped, GreetdChange::StockGreeter)
            .unwrap()
            .expect("our greeter changes back");
        assert_eq!(restored, stock);
        assert!(
            greetd_text(stock, GreetdChange::StockGreeter)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn greetd_run_config_wraps_without_modifying_stock_and_scopes_camera_dropin() {
        let stock = "[terminal]\nvt = 1\n\n[default_session]\n\
                     command = \"/usr/share/omarchy/default/splash/greeter prateek\"\n\
                     user = \"greeter\"\n";
        let wrapped = render_greetd_run_config(stock).unwrap();
        assert!(wrapped.contains("exec /usr/share/omarchy/default/splash/greeter"));
        assert!(wrapped.contains("prateek"));
        assert!(camera_access_content("v4l2").is_none());
        assert!(camera_access_content("media").unwrap().contains("char-media rw"));
        assert!(camera_access_content("libcamera").unwrap().contains("char-dma_heap rw"));
    }

    #[test]
    fn greetd_config_refuses_unrelated_or_incomplete_configs() {
        for config in [
            "[default_session]\ncommand = \"/usr/bin/cage greetd\"\n",
            "[default_session]\ncommand = /usr/bin/greeter\n",
            "[general]\nservice = \"omarchy-login\"\n",
            "[default_session]\nuser = \"greeter\"\n",
        ] {
            assert!(
                greetd_text(config, GreetdChange::OurGreeter).is_err(),
                "{config}"
            );
        }
    }
}
