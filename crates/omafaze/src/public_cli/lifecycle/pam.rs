//! Shared PAM schema tracking, live inspection, diff preview, and safe
//! migration helpers reused by `setup`, `migrate-pam`, `doctor`, and `status`.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub(in crate::public_cli) const CURRENT_PAM_SCHEMA: u32 = 2;
pub(super) const BEGIN: &str = "# BEGIN Omafaze v1\n";
pub(super) const END: &str = "# END Omafaze v1\n";
pub(super) const NOTE_BEGIN: &str = "# BEGIN Omafaze password-note v1\n";
pub(super) const NOTE_END: &str = "# END Omafaze password-note v1\n";
pub(super) const LOCK_MARK: &str = "# Managed by Omafaze v1\n";
const LOCK_MARK_PREFIX: &str = "# Managed by Omafaze v";

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub(in crate::public_cli) struct State {
    pub(in crate::public_cli) active: bool,
    pub(in crate::public_cli) config_owned: bool,
    pub(in crate::public_cli) polkit_created: bool,
    #[serde(default)]
    pub(in crate::public_cli) pam_schema: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::public_cli) enum Lane {
    Sudo,
    Polkit,
    Sddm,
    OmarchyLogin,
}

impl Lane {
    pub(in crate::public_cli) fn file_name(self) -> &'static str {
        match self {
            Self::Sudo => "sudo",
            Self::Polkit => "polkit-1",
            Self::Sddm => "sddm",
            Self::OmarchyLogin => "omarchy-login",
        }
    }

    pub(in crate::public_cli) fn file(self) -> &'static str {
        match self {
            Self::Sudo => "/etc/pam.d/sudo",
            Self::Polkit => "/etc/pam.d/polkit-1",
            Self::Sddm => "/etc/pam.d/sddm",
            Self::OmarchyLogin => "/etc/pam.d/omarchy-login",
        }
    }

    pub(in crate::public_cli) fn asset(self) -> &'static str {
        match self {
            Self::Sudo => "sudo.auth",
            Self::Polkit => "polkit-1.auth",
            Self::Sddm => "sddm.auth",
            Self::OmarchyLogin => "omarchy-login.auth",
        }
    }

    pub(in crate::public_cli) fn is_anchor(self, line: &str) -> bool {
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
}

pub(in crate::public_cli) struct PamEnv {
    pub(in crate::public_cli) prefix: PathBuf,
    pub(in crate::public_cli) pam_dir: PathBuf,
    pub(in crate::public_cli) vendor_polkit: PathBuf,
    pub(in crate::public_cli) config: PathBuf,
    pub(in crate::public_cli) record: PathBuf,
    pub(in crate::public_cli) templates: PathBuf,
    pub(in crate::public_cli) greetd_in_use: bool,
    pub(in crate::public_cli) sddm_in_use: bool,
}

impl PamEnv {
    pub(in crate::public_cli) fn live() -> Self {
        let prefix = crate::public_cli::prefix().to_path_buf();
        Self {
            pam_dir: PathBuf::from("/etc/pam.d"),
            vendor_polkit: PathBuf::from("/usr/lib/pam.d/polkit-1"),
            config: PathBuf::from(crate::public_cli::CONFIG),
            record: PathBuf::from(super::root::RECORD),
            templates: prefix.join("share/omafaze/pam"),
            prefix,
            greetd_in_use: crate::public_cli::greetd_in_use(),
            sddm_in_use: crate::public_cli::sddm_in_use(),
        }
    }

    pub(in crate::public_cli) fn lane_path(&self, lane: Lane) -> PathBuf {
        self.pam_dir.join(lane.file_name())
    }

    pub(in crate::public_cli) fn lock_path(&self) -> PathBuf {
        self.pam_dir.join("omafaze-lock")
    }

    pub(in crate::public_cli) fn template(&self, name: &str) -> Result<String, String> {
        let path = self.templates.join(name);
        let text = fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(text.replace("@PREFIX@", &self.prefix.to_string_lossy()))
    }
}

pub(in crate::public_cli) fn password_note_fragment(prefix: &Path) -> String {
    format!(
        "auth       [success=ignore ignore=ignore default=ignore]  pam_exec.so quiet seteuid type=auth {}/bin/omafaze _pam-note-password\n",
        prefix.to_string_lossy()
    )
}

pub(in crate::public_cli) fn has_external_face(stack: &str) -> bool {
    stack.lines().any(|line| {
        line.split_ascii_whitespace()
            .take_while(|w| !w.starts_with('#'))
            .any(|w| matches!(w.rsplit('/').next(), Some("omafaze-pam" | "pam_omafaze.so")))
    })
}

pub(in crate::public_cli) fn has_omaface_legacy(stack: &str) -> bool {
    stack.lines().any(|line| {
        line.split_ascii_whitespace()
            .take_while(|w| !w.starts_with('#'))
            .any(|w| matches!(w.rsplit('/').next(), Some("omaface-pam" | "pam_omaface.so")))
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::public_cli) struct ParsedBlocks {
    pub(in crate::public_cli) clean: String,
    pub(in crate::public_cli) has_face_block: bool,
    pub(in crate::public_cli) has_note_block: bool,
}

fn strip_managed_block(
    stack: &str,
    begin: &str,
    end: &str,
    fragment: &str,
) -> Result<String, String> {
    let block = format!("{begin}{fragment}{end}");
    let Some((head, tail)) = stack.split_once(&block) else {
        return Err("managed PAM instructions changed; not overwritten".into());
    };
    if !head.is_empty() && !head.ends_with('\n') {
        return Err("multiple or unmanaged Omafaze PAM instructions; not overwritten".into());
    }
    Ok(format!("{head}{tail}"))
}

pub(in crate::public_cli) fn strip_known_blocks(
    stack: &str,
    face_fragment: &str,
    note_fragment: &str,
) -> Result<ParsedBlocks, String> {
    let has_face_mark = stack.contains(BEGIN.trim_end()) || stack.contains(END.trim_end());
    let has_note_mark =
        stack.contains(NOTE_BEGIN.trim_end()) || stack.contains(NOTE_END.trim_end());
    if !has_face_mark && !has_note_mark {
        return if has_external_face(stack) {
            Err("existing Omafaze PAM instructions are unmanaged; remove them with the previous installation first".into())
        } else {
            Ok(ParsedBlocks {
                clean: stack.to_string(),
                has_face_block: false,
                has_note_block: false,
            })
        };
    }
    let mut restored = if has_face_mark {
        strip_managed_block(stack, BEGIN, END, face_fragment)?
    } else {
        stack.to_string()
    };
    if has_note_mark {
        restored = strip_managed_block(&restored, NOTE_BEGIN, NOTE_END, note_fragment)?;
    }
    if restored.contains(BEGIN.trim_end())
        || restored.contains(END.trim_end())
        || restored.contains(NOTE_BEGIN.trim_end())
        || restored.contains(NOTE_END.trim_end())
        || has_external_face(&restored)
    {
        return Err("multiple or unmanaged Omafaze PAM instructions; not overwritten".into());
    }
    Ok(ParsedBlocks {
        clean: restored,
        has_face_block: has_face_mark,
        has_note_block: has_note_mark,
    })
}

pub(in crate::public_cli) fn populated_with(
    lane: Lane,
    stack: &str,
    face_fragment: &str,
    note_fragment: &str,
) -> Result<String, String> {
    let parsed = strip_known_blocks(stack, face_fragment, note_fragment)?;
    let clean = parsed.clean;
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
    let sep = if clean[..anchor_end].ends_with('\n') {
        ""
    } else {
        "\n"
    };
    Ok(format!(
        "{}{BEGIN}{face_fragment}{END}{}{sep}{NOTE_BEGIN}{note_fragment}{NOTE_END}{}",
        &clean[..anchor],
        &clean[anchor..anchor_end],
        &clean[anchor_end..]
    ))
}

pub(in crate::public_cli) fn face_auth(line: &str) -> bool {
    let mut words = line
        .split_ascii_whitespace()
        .take_while(|word| !word.starts_with('#'));
    words.next() == Some("auth")
        && words.next() == Some("sufficient")
        && words.any(|word| word.ends_with("/omafaze-pam") || word.ends_with("/pam_omafaze.so"))
}

pub(in crate::public_cli) fn password_follows_face(stack: &str) -> bool {
    let lines: Vec<_> = stack.lines().collect();
    let faces: Vec<_> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| face_auth(line))
        .collect();
    let [(index, _)] = faces.as_slice() else {
        return false;
    };
    let index = *index;
    fn auth(line: &str) -> [&str; 3] {
        let mut words = line.split_ascii_whitespace();
        std::array::from_fn(|_| words.next().unwrap_or_default())
    }
    let mut include = Vec::new();
    let mut unix = Vec::new();
    for (line_number, line) in lines.into_iter().enumerate() {
        match auth(line) {
            ["auth", "include" | "substack", "system-auth"] => include.push(line_number),
            ["auth", "required", "pam_unix.so"] => unix.push(line_number),
            _ => {}
        }
    }
    matches!(include.as_slice(), [password] if *password > index)
        || matches!(unix.as_slice(), [password] if *password > index)
}

pub(in crate::public_cli) fn password_follows_login(stack: &str) -> bool {
    let lines: Vec<_> = stack.lines().collect();
    let Some(index) = lines.iter().position(|line| face_auth(line)) else {
        return true;
    };
    lines.iter().skip(index + 1).any(|line| {
        let mut words = line
            .split_ascii_whitespace()
            .take_while(|word| !word.starts_with('#'));
        matches!(
            (words.next(), words.next(), words.next()),
            (
                Some("auth"),
                Some("include" | "substack"),
                Some("greetd" | "system-auth")
            ) | (Some("auth"), Some("required"), Some("pam_unix.so"))
        )
    })
}

fn note_ordering_valid(lane: Lane, stack: &str) -> bool {
    let Some(face_pos) = stack.find(BEGIN) else {
        return false;
    };
    let Some(note_pos) = stack.find(NOTE_BEGIN) else {
        return false;
    };
    if note_pos <= face_pos {
        return false;
    }
    if matches!(lane, Lane::OmarchyLogin)
        && let Some(guard_pos) = stack.find("pam_gnome_keyring.so")
        && note_pos >= guard_pos
    {
        return false;
    }
    match lane {
        Lane::Sudo | Lane::Polkit => password_follows_face(stack),
        Lane::OmarchyLogin => password_follows_login(stack),
        Lane::Sddm => stack
            .find("auth")
            .is_some_and(|_| has_anchor_after_face(lane, stack)),
    }
}

fn has_anchor_after_face(lane: Lane, stack: &str) -> bool {
    let Some(idx) = stack.lines().position(face_auth) else {
        return false;
    };
    stack.lines().skip(idx + 1).any(|line| lane.is_anchor(line))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::public_cli) enum LaneStatus {
    NotConfigured,
    UpToDate {
        schema: u32,
    },
    NeedsMigration {
        detected_schema: Option<u32>,
        required_schema: u32,
        reason: String,
    },
    Conflict(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::public_cli) struct LaneAudit {
    pub(in crate::public_cli) target: String,
    pub(in crate::public_cli) path: PathBuf,
    pub(in crate::public_cli) status: LaneStatus,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::public_cli) struct PamAudit {
    pub(in crate::public_cli) active: bool,
    pub(in crate::public_cli) state_readable: bool,
    pub(in crate::public_cli) state_permission_denied: bool,
    pub(in crate::public_cli) state_error: Option<String>,
    pub(in crate::public_cli) recorded_schema: Option<u32>,
    pub(in crate::public_cli) effective_schema: Option<u32>,
    pub(in crate::public_cli) required_schema: u32,
    pub(in crate::public_cli) migration_required: bool,
    pub(in crate::public_cli) conflict: bool,
    pub(in crate::public_cli) lanes: Vec<LaneAudit>,
}

impl PamAudit {
    pub(in crate::public_cli) fn mismatch_descriptions(&self) -> Vec<String> {
        let mut items = Vec::new();
        for lane in &self.lanes {
            match &lane.status {
                LaneStatus::NeedsMigration {
                    detected_schema,
                    required_schema,
                    reason,
                } => {
                    let installed = detected_schema
                        .map(|v| format!("v{v}"))
                        .unwrap_or_else(|| "none".into());
                    items.push(format!(
                        "{}: installed {installed}, requires v{required_schema} ({reason})",
                        lane.path.display()
                    ));
                }
                LaneStatus::Conflict(err) => {
                    items.push(format!("{}: conflict ({err})", lane.path.display()));
                }
                LaneStatus::NotConfigured | LaneStatus::UpToDate { .. } => {}
            }
        }
        items
    }
}

pub(in crate::public_cli) fn inspect_pam(env: &PamEnv) -> PamAudit {
    let config_text = fs::read_to_string(&env.config).unwrap_or_default();
    let (state, state_readable, state_permission_denied, state_error) = match fs::read(&env.record) {
        Ok(bytes) => match serde_json::from_slice::<State>(&bytes) {
            Ok(state) => (state, true, false, None),
            Err(e) => (
                State::default(),
                false,
                false,
                Some(format!("{}: invalid setup state ({e})", env.record.display())),
            ),
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => (State::default(), true, false, None),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => (
            State::default(),
            false,
            true,
            Some(format!("{}: {e}", env.record.display())),
        ),
        Err(e) => (
            State::default(),
            false,
            false,
            Some(format!("{}: {e}", env.record.display())),
        ),
    };

    let note_frag = password_note_fragment(&env.prefix);
    let login_on = crate::public_cli::on(&config_text, "login");
    let inferred_active = if state_readable {
        state.active
    } else {
        env.lock_path().is_file()
            || ["sudo", "polkit-1", "omarchy-login", "sddm"]
                .iter()
                .any(|name| {
                    fs::read_to_string(env.pam_dir.join(name))
                        .is_ok_and(|s| s.contains(BEGIN) || has_external_face(&s))
                })
    };

    let mut lanes = Vec::new();
    for lane in [Lane::Sudo, Lane::Polkit, Lane::OmarchyLogin, Lane::Sddm] {
        let should_manage = match lane {
            Lane::Sudo | Lane::Polkit => inferred_active,
            Lane::OmarchyLogin => inferred_active && env.greetd_in_use && login_on,
            Lane::Sddm => {
                inferred_active
                    && !env.greetd_in_use
                    && env.sddm_in_use
                    && login_on
                    && env.pam_dir.join("sddm").is_file()
            }
        };
        let path = env.lane_path(lane);
        let status = inspect_one_lane(env, lane, &path, &note_frag, should_manage);
        lanes.push(LaneAudit {
            target: lane.file_name().to_owned(),
            path,
            status,
        });
    }

    let lock_path = env.lock_path();
    let lock_status = inspect_lock_stack(env, &lock_path, inferred_active);
    lanes.push(LaneAudit {
        target: "omafaze-lock".into(),
        path: lock_path,
        status: lock_status,
    });

    let migration_required = lanes
        .iter()
        .any(|l| matches!(l.status, LaneStatus::NeedsMigration { .. }));
    let conflict = lanes
        .iter()
        .any(|l| matches!(l.status, LaneStatus::Conflict(_)));

    let effective_schema = if !inferred_active {
        None
    } else {
        let mut saw_v2 = false;
        let mut saw_v1 = false;
        let mut saw_none = false;
        for l in &lanes {
            match l.status {
                LaneStatus::UpToDate { schema: 2 } => saw_v2 = true,
                LaneStatus::UpToDate { schema } if schema < 2 => saw_v1 = true,
                LaneStatus::NeedsMigration {
                    detected_schema: Some(ver),
                    ..
                } if ver < 2 => saw_v1 = true,
                LaneStatus::NeedsMigration { .. } | LaneStatus::Conflict(_) => saw_none = true,
                LaneStatus::NotConfigured | LaneStatus::UpToDate { .. } => {}
            }
        }
        if saw_none && !saw_v2 && !saw_v1 {
            None
        } else if saw_v1 {
            Some(1)
        } else if saw_none {
            None
        } else if saw_v2 {
            Some(CURRENT_PAM_SCHEMA)
        } else {
            None
        }
    };

    PamAudit {
        active: inferred_active,
        state_readable,
        state_permission_denied,
        state_error,
        recorded_schema: state.pam_schema,
        effective_schema,
        required_schema: CURRENT_PAM_SCHEMA,
        migration_required,
        conflict,
        lanes,
    }
}

fn inspect_one_lane(
    env: &PamEnv,
    lane: Lane,
    path: &Path,
    note_frag: &str,
    should_manage: bool,
) -> LaneStatus {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if matches!(lane, Lane::Polkit) && should_manage && env.vendor_polkit.is_file() {
                return LaneStatus::NeedsMigration {
                    detected_schema: None,
                    required_schema: CURRENT_PAM_SCHEMA,
                    reason: "polkit PAM stack not yet populated from vendor file".into(),
                };
            }
            if should_manage {
                return LaneStatus::Conflict(format!("{} missing", path.display()));
            }
            return LaneStatus::NotConfigured;
        }
        Err(e) => return LaneStatus::Conflict(e.to_string()),
    };

    if has_omaface_legacy(&text) {
        return LaneStatus::Conflict(
            "still uses omaFace; run `omaface uninstall --keep-data` first".into(),
        );
    }

    let face_frag = match env.template(lane.asset()) {
        Ok(f) => f,
        Err(e) => return LaneStatus::Conflict(e),
    };

    match strip_known_blocks(&text, &face_frag, note_frag) {
        Err(e) => LaneStatus::Conflict(e),
        Ok(parsed) => {
            if !parsed.has_face_block && !parsed.has_note_block {
                if should_manage {
                    LaneStatus::NeedsMigration {
                        detected_schema: None,
                        required_schema: CURRENT_PAM_SCHEMA,
                        reason: "missing managed Omafaze v2 block".into(),
                    }
                } else {
                    LaneStatus::NotConfigured
                }
            } else if parsed.has_face_block && !parsed.has_note_block {
                LaneStatus::NeedsMigration {
                    detected_schema: Some(1),
                    required_schema: CURRENT_PAM_SCHEMA,
                    reason: "missing managed password-note v1 block".into(),
                }
            } else if !parsed.has_face_block && parsed.has_note_block {
                LaneStatus::NeedsMigration {
                    detected_schema: None,
                    required_schema: CURRENT_PAM_SCHEMA,
                    reason: "missing managed Omafaze v1 auth block".into(),
                }
            } else if !note_ordering_valid(lane, &text) {
                LaneStatus::NeedsMigration {
                    detected_schema: Some(1),
                    required_schema: CURRENT_PAM_SCHEMA,
                    reason: "managed PAM block ordering differs from schema v2".into(),
                }
            } else {
                LaneStatus::UpToDate {
                    schema: CURRENT_PAM_SCHEMA,
                }
            }
        }
    }
}

fn inspect_lock_stack(env: &PamEnv, path: &Path, should_manage: bool) -> LaneStatus {
    let expected = match env.template("omafaze-lock") {
        Ok(t) => format!("{LOCK_MARK}{t}"),
        Err(e) => return LaneStatus::Conflict(e),
    };
    match fs::read_to_string(path) {
        Ok(actual) => {
            if actual == expected {
                LaneStatus::UpToDate {
                    schema: CURRENT_PAM_SCHEMA,
                }
            } else if actual.starts_with(LOCK_MARK_PREFIX) {
                LaneStatus::NeedsMigration {
                    detected_schema: Some(1),
                    required_schema: CURRENT_PAM_SCHEMA,
                    reason: "omafaze-lock template differs from schema v2".into(),
                }
            } else {
                LaneStatus::Conflict("not the managed Omafaze lock PAM stack".into())
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if should_manage {
                LaneStatus::NeedsMigration {
                    detected_schema: None,
                    required_schema: CURRENT_PAM_SCHEMA,
                    reason: "missing /etc/pam.d/omafaze-lock".into(),
                }
            } else {
                LaneStatus::NotConfigured
            }
        }
        Err(e) => LaneStatus::Conflict(e.to_string()),
    }
}

pub(in crate::public_cli) fn render_line_diff(path: &Path, before: &str, after: &str) -> String {
    let mut out = format!("--- {}\n+++ {}\n", path.display(), path.display());
    let old_lines: Vec<&str> = before.lines().collect();
    let new_lines: Vec<&str> = after.lines().collect();
    let prefix = old_lines
        .iter()
        .zip(&new_lines)
        .take_while(|(a, b)| a == b)
        .count();
    let old_rem = &old_lines[prefix..];
    let new_rem = &new_lines[prefix..];
    let suffix = old_rem
        .iter()
        .rev()
        .zip(new_rem.iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    for line in &old_rem[..old_rem.len().saturating_sub(suffix)] {
        out.push_str(&format!("-{line}\n"));
    }
    for line in &new_rem[..new_rem.len().saturating_sub(suffix)] {
        out.push_str(&format!("+{line}\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn make_pam_env(dir: &TempDir) -> PamEnv {
        let prefix = dir.path().join("usr");
        let templates = prefix.join("share/omafaze/pam");
        let pam_dir = dir.path().join("etc/pam.d");
        let vendor = dir.path().join("usr/lib/pam.d/polkit-1");
        let state_dir = dir.path().join("var/lib/omafaze/rust-install");
        let config = dir.path().join("etc/omafaze/config");
        fs::create_dir_all(&templates).unwrap();
        fs::create_dir_all(&pam_dir).unwrap();
        fs::create_dir_all(vendor.parent().unwrap()).unwrap();
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        fs::write(
            templates.join("sudo.auth"),
            "auth       sufficient  @PREFIX@/lib/omafaze/pam_omafaze.so\n",
        )
        .unwrap();
        fs::write(
            templates.join("polkit-1.auth"),
            "auth       sufficient  pam_exec.so quiet @PREFIX@/lib/omafaze/omafaze-pam\n",
        )
        .unwrap();
        fs::write(
            templates.join("omarchy-login.auth"),
            "auth       sufficient  pam_exec.so quiet expose_authtok @PREFIX@/lib/omafaze/omafaze-pam\n",
        )
        .unwrap();
        fs::write(
            templates.join("sddm.auth"),
            "auth       sufficient  pam_exec.so quiet expose_authtok @PREFIX@/lib/omafaze/omafaze-pam\n",
        )
        .unwrap();
        fs::write(
            templates.join("omafaze-lock"),
            "#%PAM-1.0\nauth       sufficient  pam_exec.so quiet @PREFIX@/lib/omafaze/omafaze-pam\nauth       required    pam_deny.so\naccount    include     system-local-login\n",
        )
        .unwrap();
        fs::write(
            &vendor,
            "#%PAM-1.0\nauth       include      system-auth\naccount    include      system-auth\n",
        )
        .unwrap();
        fs::write(&config, "lock=on\nlogin=on\nsudo=on\npolkit=on\n").unwrap();
        PamEnv {
            prefix,
            pam_dir,
            vendor_polkit: vendor,
            config,
            record: state_dir.join("state.json"),
            templates,
            greetd_in_use: true,
            sddm_in_use: false,
        }
    }

    #[test]
    fn recognizes_existing_0_1_0_19_files_without_pam_schema_in_state() {
        let dir = TempDir::new().unwrap();
        let env = make_pam_env(&dir);
        let note = password_note_fragment(&env.prefix);

        // Simulated 0.1.0-19 state.json (active=true, NO pam_schema field!)
        fs::write(
            &env.record,
            r#"{"active":true,"config_owned":true,"polkit_created":false}"#,
        )
        .unwrap();

        let sudo_stock = "#%PAM-1.0\n# user comment\nauth\tsufficient\tpam_fprintd.so\nauth\tinclude\tsystem-auth\naccount\tinclude\tsystem-auth\n";
        let polkit_stock = "#%PAM-1.0\nauth\tinclude\tsystem-auth\naccount\tinclude\tsystem-auth\n";
        let login_stock = "#%PAM-1.0\nauth\tinclude\tgreetd\n-auth\toptional\tpam_gnome_keyring.so\naccount\tinclude\tgreetd\n";

        fs::write(
            env.lane_path(Lane::Sudo),
            populated_with(
                Lane::Sudo,
                sudo_stock,
                &env.template("sudo.auth").unwrap(),
                &note,
            )
            .unwrap(),
        )
        .unwrap();
        fs::write(
            env.lane_path(Lane::Polkit),
            populated_with(
                Lane::Polkit,
                polkit_stock,
                &env.template("polkit-1.auth").unwrap(),
                &note,
            )
            .unwrap(),
        )
        .unwrap();
        fs::write(
            env.lane_path(Lane::OmarchyLogin),
            populated_with(
                Lane::OmarchyLogin,
                login_stock,
                &env.template("omarchy-login.auth").unwrap(),
                &note,
            )
            .unwrap(),
        )
        .unwrap();
        fs::write(
            env.lock_path(),
            format!("{LOCK_MARK}{}", env.template("omafaze-lock").unwrap()),
        )
        .unwrap();

        let audit = inspect_pam(&env);
        assert!(audit.active);
        assert_eq!(audit.recorded_schema, None);
        assert_eq!(audit.effective_schema, Some(2));
        assert!(!audit.migration_required);
        assert!(!audit.conflict);
    }

    #[test]
    fn detects_v1_missing_password_note_and_upstream_overwrite() {
        let dir = TempDir::new().unwrap();
        let env = make_pam_env(&dir);
        let note = password_note_fragment(&env.prefix);

        fs::write(
            &env.record,
            r#"{"active":true,"config_owned":true,"polkit_created":false,"pam_schema":1}"#,
        )
        .unwrap();

        // Sudo at schema v1 (face block only, no password-note block) with custom line
        let sudo_v1 = format!(
            "#%PAM-1.0\nauth sufficient pam_u2f.so\n{BEGIN}{}{END}auth include system-auth\n",
            env.template("sudo.auth").unwrap()
        );
        fs::write(env.lane_path(Lane::Sudo), sudo_v1).unwrap();

        // Polkit up to date (v2)
        fs::write(
            env.lane_path(Lane::Polkit),
            populated_with(
                Lane::Polkit,
                "auth include system-auth\n",
                &env.template("polkit-1.auth").unwrap(),
                &note,
            )
            .unwrap(),
        )
        .unwrap();

        // omarchy-login overwritten by upstream Omarchy update (missing Omafaze block)
        fs::write(
            env.lane_path(Lane::OmarchyLogin),
            "auth include greetd\naccount include greetd\n",
        )
        .unwrap();
        fs::write(
            env.lock_path(),
            format!("{LOCK_MARK}{}", env.template("omafaze-lock").unwrap()),
        )
        .unwrap();

        let audit = inspect_pam(&env);
        assert!(audit.migration_required);
        assert!(!audit.conflict);
        assert_eq!(audit.effective_schema, Some(1));
        let desc = audit.mismatch_descriptions();
        assert!(desc.iter().any(|s| s.contains("sudo") && s.contains("v1") && s.contains("password-note")));
        assert!(desc.iter().any(|s| s.contains("omarchy-login") && s.contains("none")));
    }

    #[test]
    fn refuses_unmanaged_conflicts_and_preserves_custom_lines_on_migration() {
        let dir = TempDir::new().unwrap();
        let env = make_pam_env(&dir);
        let note = password_note_fragment(&env.prefix);

        let sudo_v1 = format!(
            "# custom top comment\r\nauth sufficient pam_fprintd.so\r\n{BEGIN}{}{END}auth\tinclude\tsystem-auth # fallback\r\n",
            env.template("sudo.auth").unwrap()
        );
        let migrated = populated_with(
            Lane::Sudo,
            &sudo_v1,
            &env.template("sudo.auth").unwrap(),
            &note,
        )
        .unwrap();
        assert!(migrated.starts_with("# custom top comment\r\nauth sufficient pam_fprintd.so\r\n"));
        assert!(migrated.contains("# fallback\r\n"));
        assert!(migrated.contains(NOTE_BEGIN));

        // Broken unmanaged face line outside BEGIN/END must trigger conflict
        fs::write(
            env.lane_path(Lane::Sudo),
            "auth sufficient /usr/lib/omafaze/pam_omafaze.so\nauth include system-auth\n",
        )
        .unwrap();
        fs::write(
            &env.record,
            r#"{"active":true,"config_owned":true,"polkit_created":false}"#,
        )
        .unwrap();
        let audit = inspect_pam(&env);
        assert!(audit.conflict);
    }

    #[test]
    fn missing_state_file_is_distinguished_from_permission_denied() {
        let dir = TempDir::new().unwrap();
        let env = make_pam_env(&dir);
        fs::write(&env.config, "lock=on\nlogin=off\nsudo=on\npolkit=on\n").unwrap();

        // Pre-setup missing state.json must stay healthy without permission errors.
        assert!(!env.record.exists());
        let missing = inspect_pam(&env);
        assert!(missing.state_readable);
        assert!(!missing.state_permission_denied);
        assert_eq!(missing.state_error, None);
        assert!(!missing.active);

        if !rustix::process::geteuid().is_root() {
            use std::os::unix::fs::PermissionsExt;
            let note = password_note_fragment(&env.prefix);
            fs::write(
                env.lane_path(Lane::Sudo),
                populated_with(
                    Lane::Sudo,
                    "auth include system-auth\n",
                    &env.template("sudo.auth").unwrap(),
                    &note,
                )
                .unwrap(),
            )
            .unwrap();
            fs::write(
                env.lane_path(Lane::Polkit),
                populated_with(
                    Lane::Polkit,
                    "auth include system-auth\n",
                    &env.template("polkit-1.auth").unwrap(),
                    &note,
                )
                .unwrap(),
            )
            .unwrap();
            fs::write(
                env.lock_path(),
                format!("{LOCK_MARK}{}", env.template("omafaze-lock").unwrap()),
            )
            .unwrap();
            fs::write(
                &env.record,
                r#"{"active":true,"config_owned":true,"polkit_created":false,"pam_schema":2}"#,
            )
            .unwrap();
            fs::set_permissions(&env.record, fs::Permissions::from_mode(0o000)).unwrap();

            let denied = inspect_pam(&env);
            let _ = fs::set_permissions(&env.record, fs::Permissions::from_mode(0o644));
            assert!(!denied.state_readable);
            assert!(denied.state_permission_denied);
            assert!(denied.state_error.is_some());
            assert!(denied.active, "PAM fallback detection should still infer active");
            assert_eq!(denied.effective_schema, Some(CURRENT_PAM_SCHEMA));
        }
    }
}
