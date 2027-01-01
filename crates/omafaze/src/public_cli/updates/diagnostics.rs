//! Compatibility diagnostics. Normal and quiet runs are read-only.

use std::fs::{self, File};
use std::io;
use std::path::{Component, Path};

use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::{
    CliResult, Layout, PLUGIN_ID, Registry, fallback_to_stock, plugin_live, plugin_sync_status,
    quietly, sync_at, wait_live,
};
use crate::public_cli::lifecycle::pam::{
    PamAudit, PamEnv, face_auth, inspect_pam, password_follows_face, password_follows_login,
};
use crate::public_cli::{
    CONFIG, appearances, autologin, captured, config_get, engine, greetd_in_use, greetd_set_up,
    id_name, locked_out, login_supported, native_engine, on, prefix, sddm_in_use, sddm_set_up,
    service_active, text, tsv,
};

#[derive(Default)]
struct Report {
    quiet: bool,
    failed: u32,
    warnings: u32,
    #[cfg(test)]
    messages: Vec<String>,
}

impl Report {
    fn check(&mut self, success: bool, good: &str, fail: &str) {
        if success {
            self.ok(good);
        } else {
            self.bad(fail);
        }
    }

    fn ok(&mut self, message: &str) {
        #[cfg(test)]
        self.messages.push(format!("ok: {message}"));
        if !self.quiet {
            println!("  \x1b[32mok\x1b[0m    {message}");
        }
    }

    fn warn(&mut self, message: &str) {
        #[cfg(test)]
        self.messages.push(format!("warn: {message}"));
        println!("  \x1b[33mwarn\x1b[0m  {message}");
        self.warnings += 1;
    }

    fn bad(&mut self, message: &str) {
        #[cfg(test)]
        self.messages.push(format!("bad: {message}"));
        println!("  \x1b[31mFAIL\x1b[0m  {message}");
        self.failed += 1;
    }

    fn summary(&self, after_update: bool) -> bool {
        if !self.quiet {
            println!();
            if self.failed > 0 {
                println!("{} problem(s), {} warning(s)", self.failed, self.warnings);
            } else if self.warnings > 0 {
                println!("All good, {} warning(s)", self.warnings);
            } else {
                println!("All good");
            }
        }
        if after_update && self.failed > 0 {
            quietly(
                "notify-send",
                &[
                    "-u",
                    "critical",
                    "Omafaze",
                    &format!(
                        "{} problem(s) after the update. Run: omafaze doctor",
                        self.failed
                    ),
                ],
            );
        }
        self.failed == 0
    }
}

pub(in crate::public_cli) fn doctor(mode: &str) -> CliResult {
    let after_update = mode == "--after-update";
    if after_update && rustix::process::geteuid().is_root() {
        return Err("run doctor --after-update as your user, not root".into());
    }
    let layout = Layout::current()?;
    let mut report = Report {
        quiet: mode == "--quiet",
        ..Report::default()
    };
    if !report.quiet {
        println!("Omafaze doctor");
    }
    let user = id_name()?;
    let config = fs::read_to_string(CONFIG).unwrap_or_default();
    let executable = engine();
    let native = native_engine(&executable);
    let lib = prefix().join("lib/omafaze");
    let packaged = prefix() == Path::new("/usr");

    engine_health(&mut report, &executable, &lib, packaged, native);
    report.check(
        if native {
            quietly(&executable.to_string_lossy(), &["check-models"])
        } else {
            verified_models(&prefix().join("share/omafaze/models"))
        },
        "model files verified",
        "model checksums do not match",
    );
    report.check(
        service_active(),
        "omafaze.socket listening",
        "omafaze.socket not active: sudo systemctl enable --now omafaze.socket",
    );
    report.check(
        Path::new("/run/omafaze").is_dir(),
        "/run/omafaze present",
        "/run/omafaze missing: sudo systemd-tmpfiles --create omafaze.conf",
    );
    if native {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        report.check(
            fs::symlink_metadata("/run/omafaze-scan.sock").is_ok_and(|meta| {
                meta.file_type().is_socket() && meta.uid() == 0 && meta.mode() & 0o777 == 0o600
            }),
            "private scanner socket present",
            "private scanner socket missing or not root-only: omafaze setup",
        );
    }
    camera_health(&mut report, &executable, &config, mode.is_empty(), native);
    pam_health(&mut report, &config);

    let count = appearances(&executable, &user).len();
    login_health(&mut report, &config, count);
    if count > 0 {
        report.ok(&format!("{count} appearance(s) enrolled for {user}"));
    } else {
        report.warn(if native {
            "no Rust enrollment: omafaze enroll (legacy appearances are not imported)"
        } else {
            "no face enrolled: omafaze enroll"
        });
    }
    if locked_out(&executable, native, &user) {
        report.warn("paused for 5 minutes after too many failed scans");
    }

    desktop_health(&mut report, &layout, after_update);
    if !packaged && !native {
        if Path::new("/etc/pacman.d/hooks/omafaze.hook").is_file() {
            report.ok("rebuild hook for OpenCV upgrades");
        } else {
            report.warn("pacman rebuild hook missing");
        }
        if captured(Path::new("pacman"), &["-Qi", "opencv"]).is_some_and(|info| {
            info.lines().any(|line| {
                line.split_once(':').is_some_and(|(key, value)| {
                    key.trim_end() == "Install Reason"
                        && value.trim_start().starts_with("Explicitly")
                })
            })
        }) {
            report.ok("opencv kept as an explicit package");
        } else {
            report.warn("opencv is only a dependency; an orphan cleanup could remove it: sudo pacman -D --asexplicit opencv");
        }
    }
    Ok(report.summary(after_update))
}

fn engine_health(report: &mut Report, engine: &Path, lib: &Path, packaged: bool, native: bool) {
    use rustix::fs::{Access, AtFlags, CWD, accessat};
    let executable = |path| accessat(CWD, path, Access::EXEC_OK, AtFlags::EACCESS).is_ok();
    let hint = if packaged {
        "reinstall the omafaze package"
    } else {
        "re-run install.sh"
    };
    report.check(
        executable(engine) && executable(&lib.join("omafaze-pam")),
        "binaries installed",
        &format!("binaries missing in {} ({hint})", lib.display()),
    );
    if native {
        report.check(
            quietly(&engine.to_string_lossy(), &["selftest"]),
            "engine self-test (models + ONNX Runtime)",
            "engine self-test failed: check onnxruntime-cpu and the installed model files",
        );
        return;
    }
    let rebuild = if packaged {
        "rebuild the omafaze package against the new OpenCV".to_string()
    } else {
        format!("sudo {}/rebuild", lib.display())
    };
    if captured(Path::new("ldd"), &[&engine.to_string_lossy()])
        .is_some_and(|output| output.contains("not found"))
    {
        report.bad(&format!(
            "engine cannot find its OpenCV libraries: {rebuild}"
        ));
    } else {
        report.check(
            quietly(&engine.to_string_lossy(), &["selftest"]),
            "engine self-test (models + OpenCV)",
            &format!("engine self-test failed: {rebuild}"),
        );
    }
}

fn relative(path: &str) -> bool {
    !path.is_empty()
        && Path::new(path)
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
}

fn file_hash(path: &Path) -> io::Result<String> {
    let mut digest = Sha256::new();
    io::copy(&mut File::open(path)?, &mut digest)?;
    Ok(format!("{:x}", digest.finalize()))
}

fn verified_models(directory: &Path) -> bool {
    let Ok(manifest) = fs::read_to_string(directory.join("SHA256SUMS")) else {
        return false;
    };
    let mut read = false;
    for line in manifest
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
    {
        let Some((expected, file)) = line.split_once(|char: char| char.is_ascii_whitespace())
        else {
            return false;
        };
        let file = file
            .trim_start()
            .strip_prefix('*')
            .unwrap_or_else(|| file.trim_start());
        if expected.len() != 64
            || !relative(file)
            || !file_hash(&directory.join(file))
                .is_ok_and(|hash| hash.eq_ignore_ascii_case(expected))
        {
            return false;
        }
        read = true;
    }
    read
}

fn camera_health(
    report: &mut Report,
    engine: &Path,
    config: &str,
    measure_light: bool,
    native: bool,
) {
    let Some(probe) = captured(engine, &["probe"]) else {
        report.bad("no IR camera found (omafaze cameras lists what is there)");
        return;
    };
    let camera = probe.split('\t').take(2).collect::<Vec<_>>().join(" ");
    let kind = tsv(&probe, 4);
    if native && !quietly(&engine.to_string_lossy(), &["check-camera"]) {
        report.bad(&format!(
            "camera selected but not usable by the Rust scanner: {camera}"
        ));
        return;
    }
    if kind == "webcam" {
        report.ok(&format!(
            "regular webcam: {camera} (no IR camera found; anti-spoofing on every scan)"
        ));
        if config_get(config, "device", "auto") != "auto"
            && captured(engine, &["cameras"]).is_some_and(|c| c.contains("IR candidate"))
        {
            report.warn("the webcam is chosen with device=, but this laptop has an IR camera (stronger): omafaze set device auto");
        }
    } else {
        report.ok(&format!("IR camera: {camera} ({})", tsv(&probe, 3)));
    }
    if measure_light && kind == "ir" {
        let light = std::process::Command::new(engine)
            .arg("emitter")
            .output()
            .as_ref()
            .map(text)
            .unwrap_or_default();
        if light.contains("\"pulsing\"") {
            report.ok("IR light comes on (pulsing verified)");
        } else if light.contains("\"steady-ambient\"") || light.contains("\"steady\"") {
            report.warn("IR light steady brightness only (daylight can mask an off emitter; run omafaze emitter in a dimmer room)");
        } else if light.contains("\"dark\"") {
            report.warn("IR light stays off: omafaze emitter (says how to switch it on)");
        } else {
            report.warn("IR light not checked (camera busy)");
        }
    }
    let backend = tsv(&probe, 5);
    let dropin = Path::new("/etc/systemd/system/omafaze-scan@.service.d/50-camera.conf");
    match backend {
        "media" | "libcamera" => {
            report.check(
                dropin.is_file(),
                &format!("scanner media access drop-in configured ({backend})"),
                "scanner media access drop-in missing: omafaze setup",
            );
        }
        _ => {
            if dropin.is_file() {
                report.warn("extra scanner media drop-in present though camera uses V4L2 only: omafaze setup");
            }
        }
    }
    if Path::new("/usr/lib/omafaze/libomafaze_libcamera.so").is_file() && backend == "libcamera" {
        report.ok("optional libcamera add-on loaded");
    }
}

fn pam_health(report: &mut Report, config: &str) {
    let sudo = fs::read_to_string("/etc/pam.d/sudo").unwrap_or_default();
    let polkit = fs::read_to_string("/etc/pam.d/polkit-1").unwrap_or_default();
    report.check(
        sudo.lines().any(face_auth),
        "PAM: sudo",
        "PAM: sudo line missing: omafaze setup",
    );
    report.check(
        polkit.lines().any(face_auth),
        "PAM: polkit",
        "PAM: polkit line missing: omafaze setup",
    );
    let omarchy = fs::read_to_string("/etc/pam.d/omarchy-login").unwrap_or_default();
    if greetd_in_use() {
        if on(config, "login") {
            report.check(
                omarchy.lines().any(face_auth),
                "PAM: login (greetd)",
                "PAM: login line missing: omafaze setup",
            );
        } else {
            report.ok("PAM: login (greetd) off");
        }
        if sddm_set_up() || Path::new("/etc/sddm.conf.d/20-omafaze.conf").is_file() {
            report.warn(
                "login screen: stale SDDM face login from Omarchy 4.5 is unused; omafaze setup removes it",
            );
        }
    } else if login_supported() {
        report.ok("PAM: login (sddm)");
    } else if sddm_in_use()
        && on(config, "login")
        && Path::new("/usr/share/sddm/themes/omafaze/Main.qml").is_file()
    {
        report.bad("PAM: sddm line missing");
    }
    report.check(
        Path::new("/etc/pam.d/omafaze-lock").is_file(),
        "PAM: lock screen",
        "PAM: /etc/pam.d/omafaze-lock missing: omafaze setup",
    );
    report.check(
        password_follows_face(&sudo) && password_follows_face(&polkit),
        "password fallback intact (sudo, polkit)",
        "password lines missing from sudo/polkit PAM",
    );
    if greetd_in_use() && omarchy.lines().any(face_auth) {
        report.check(
            password_follows_login(&omarchy),
            "password fallback intact (greetd login)",
            "password fallback missing from greetd's PAM stack",
        );
    }
    let env = PamEnv::live();
    let audit = inspect_pam(&env);
    pam_health_from_audit(report, &env, &audit);
}

fn pam_health_from_audit(report: &mut Report, env: &PamEnv, audit: &PamAudit) {
    if let Some(err) = &audit.state_error {
        let hint = if audit.state_permission_denied {
            "sudo systemd-tmpfiles --create /usr/lib/tmpfiles.d/omafaze.conf (or run: omafaze migrate-pam)"
        } else {
            "check permissions/integrity of /var/lib/omafaze/rust-install/state.json or run: omafaze setup"
        };
        let label = if audit.state_permission_denied {
            "permission denied reading setup state"
        } else {
            "cannot read setup state"
        };
        report.bad(&format!(
            "{label} ({err}); PAM state inspection incomplete (checked {} fallback) — run: {hint}",
            env.pam_dir.display()
        ));
    }
    if audit.conflict {
        for mismatch in audit.mismatch_descriptions() {
            report.bad(&format!("PAM {mismatch}"));
        }
    } else if audit.migration_required {
        for mismatch in audit.mismatch_descriptions() {
            report.bad(&format!("PAM schema mismatch: {mismatch}"));
        }
        report.warn("run `omafaze migrate-pam` to review and apply PAM migration");
    } else if audit.active {
        if audit.state_readable {
            report.ok(&format!(
                "PAM schema v{} matches package",
                audit.effective_schema.unwrap_or(audit.required_schema)
            ));
        } else {
            report.warn(&format!(
                "PAM files appear to match schema v{} (fallback inspection only; setup state unreadable)",
                audit.effective_schema.unwrap_or(audit.required_schema)
            ));
        }
    }
}

fn login_health(report: &mut Report, config: &str, count: usize) {
    if greetd_in_use() {
        if autologin() {
            report.ok(
                "login screen skipped by greetd autologin (Omafaze is ready if you turn it off)",
            );
        }
        if on(config, "login") {
            report.check(
                greetd_set_up(),
                "login screen uses Omafaze face sign-in (greetd)",
                "login is on but greetd face sign-in is not installed: omafaze setup",
            );
        } else if greetd_set_up() {
            report.warn("login screen still has Omafaze face sign-in while login=off: omafaze disable login");
        } else {
            report.ok("login screen uses Omarchy's stock greetd greeter (Omafaze login off)");
        }
        return;
    }
    if !login_supported() {
        return;
    }
    if autologin() {
        report.ok("login screen skipped by SDDM autologin (Omafaze is ready if you turn it off)");
    }
    if on(config, "login") {
        if Path::new("/etc/sddm.conf.d/20-omafaze.conf").is_file() {
            report.ok("login screen uses the Omafaze theme");
        } else if count == 0 {
            report.ok("login screen switches to the Omafaze theme after you enroll");
        } else {
            report.bad("login is on but the theme is not selected: omafaze enable login");
        }
    }
    let stock = Path::new("/usr/share/sddm/themes/omarchy/Main.qml");
    if stock.is_file()
        && let Ok(expected) = fs::read_to_string("/var/lib/omafaze/sddm-upstream.sha256")
    {
        if file_hash(stock).is_ok_and(|sha| sha == expected.trim_end()) {
            report.ok("Omarchy login theme unchanged since setup");
        } else {
            report.warn("Omarchy updated its login theme; the Omafaze theme still works but may look older until Omafaze is updated");
        }
    }
}

fn desktop_health(report: &mut Report, layout: &Layout, after_update: bool) {
    report.check(
        layout.installed.join("manifest.json").is_file(),
        "shell plugin installed",
        "shell plugin missing: omafaze setup",
    );
    let state = Registry::read(layout);
    report.check(
        state.as_ref().and_then(|r| r.enabled(PLUGIN_ID)) == Some(true),
        "Omafaze plugin enabled",
        "Omafaze plugin is disabled: omafaze setup",
    );
    report.check(
        state.as_ref().is_some_and(|r| r.handed_over()),
        "stock lock + polkit plugins handed over",
        "omarchy.lock / omarchy.polkit still enabled next to Omafaze: omafaze setup",
    );
    let running = if after_update {
        wait_live()
    } else {
        plugin_live()
    };
    if running {
        report.ok("lock screen + polkit dialog live in the shell");
    } else {
        report.bad("Omafaze plugin not answering in the shell: omarchy restart shell");
        if after_update {
            fallback_to_stock(layout);
        }
    }

    let sync = plugin_sync_status(layout);
    if sync.pending
        && !after_update
        && let Some(reason) = &sync.deferred_reason
    {
        let installed = sync.installed_version.as_deref().unwrap_or("unknown");
        let pkg = sync.package_version.as_deref().unwrap_or("unknown");
        report.warn(&format!(
            "shell plugin update pending ({installed} -> {pkg}, deferred: {reason}) — run: omafaze update"
        ));
    }

    let metadata = layout.installed.join("upstream.json");
    if metadata.is_file() {
        match drift(&metadata) {
            Ok(names) if names.is_empty() => {
                if sync.bar_stale && !after_update {
                    report.warn("optional bar widget differs from package — run: omafaze update");
                } else {
                    report.ok("built from the current Omarchy lock screen and polkit dialog");
                }
            }
            Ok(names) if after_update => {
                println!(
                    "  changed since the plugin was built: {} — rebuilding it",
                    names.join(" ")
                );
                match sync_at(layout) {
                    Ok(true) => report.ok("plugin rebuilt"),
                    Ok(false) => report.bad("plugin rebuild failed, kept the working copy"),
                    Err(err) => {
                        eprintln!("omafaze: {err}");
                        report.bad("plugin rebuild failed, kept the working copy");
                    }
                }
            }
            Ok(names) => report.warn(&format!(
                "changed since the plugin was built: {} — run: omafaze sync",
                names.join(" ")
            )),
            Err(error) => report.bad(&format!("cannot read plugin build metadata: {error}")),
        }
    }
}

#[derive(Deserialize)]
struct BuildMetadata {
    upstream: std::path::PathBuf,
    sha256: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    source: std::path::PathBuf,
    #[serde(default)]
    own: std::collections::BTreeMap<String, String>,
}

pub(super) fn drift(path: &Path) -> io::Result<Vec<String>> {
    let metadata: BuildMetadata = serde_json::from_slice(&fs::read(path)?)?;
    let mut names = Vec::new();
    for (base, files) in [
        (&metadata.upstream, metadata.sha256),
        (&metadata.source, metadata.own),
    ] {
        for (name, expected) in files {
            if !relative(&name) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid path in build metadata",
                ));
            }
            if !file_hash(&base.join(&name)).is_ok_and(|sha| sha == expected) {
                names.push(name);
            }
        }
    }
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::public_cli::lifecycle::pam::{Lane, password_note_fragment, populated_with};
    use std::os::unix::fs::PermissionsExt;
    use tempfile::TempDir;

    fn diag_pam_env(dir: &TempDir) -> PamEnv {
        let prefix = dir.path().join("usr");
        let templates = prefix.join("share/omafaze/pam");
        let pam_dir = dir.path().join("etc/pam.d");
        let vendor_polkit = dir.path().join("usr/lib/pam.d/polkit-1");
        let state_dir = dir.path().join("var/lib/omafaze/rust-install");
        let config = dir.path().join("etc/omafaze/config");
        fs::create_dir_all(&templates).unwrap();
        fs::create_dir_all(&pam_dir).unwrap();
        fs::create_dir_all(vendor_polkit.parent().unwrap()).unwrap();
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        fs::write(
            templates.join("sudo.auth"),
            "auth sufficient pam_exec.so quiet /usr/lib/omafaze/omafaze-pam\n",
        )
        .unwrap();
        fs::write(
            templates.join("polkit-1.auth"),
            "auth sufficient pam_exec.so quiet /usr/lib/omafaze/omafaze-pam\n",
        )
        .unwrap();
        fs::write(
            templates.join("omafaze-lock"),
            "#%PAM-1.0\nauth sufficient pam_exec.so quiet /usr/lib/omafaze/omafaze-pam\nauth required pam_deny.so\naccount include system-local-login\n",
        )
        .unwrap();
        fs::write(&vendor_polkit, "auth include system-auth\n").unwrap();
        fs::write(&config, "lock=on\nlogin=off\nsudo=on\npolkit=on\n").unwrap();
        PamEnv {
            prefix,
            pam_dir,
            vendor_polkit,
            config,
            record: state_dir.join("state.json"),
            templates,
            greetd_in_use: false,
            sddm_in_use: false,
        }
    }

    #[test]
    fn requires_an_actual_password_line_after_the_face_module() {
        let face = "auth sufficient /usr/lib/omafaze/pam_omafaze.so\n";
        let password = "auth include system-auth\n";
        assert!(password_follows_face(&format!("{face}{password}")));
        assert!(!password_follows_face(&format!("{password}{face}")));
        assert!(!password_follows_face(&format!(
            "{face}{password}{password}"
        )));
        assert!(!password_follows_face(&format!("# {face}{password}")));
    }

    #[test]
    fn missing_state_file_produces_no_false_permission_warning_in_doctor() {
        let dir = TempDir::new().unwrap();
        let env = diag_pam_env(&dir);
        let audit = inspect_pam(&env);
        let mut report = Report {
            quiet: true,
            ..Report::default()
        };
        pam_health_from_audit(&mut report, &env, &audit);
        assert_eq!(report.failed, 0);
        assert_eq!(report.warnings, 0);
    }

    #[test]
    fn permission_denied_reading_state_is_surfaced_by_doctor() {
        let dir = TempDir::new().unwrap();
        let env = diag_pam_env(&dir);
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
            format!("# Managed by Omafaze v1\n{}", env.template("omafaze-lock").unwrap()),
        )
        .unwrap();

        if !rustix::process::geteuid().is_root() {
            fs::write(
                &env.record,
                r#"{"active":true,"config_owned":true,"polkit_created":false,"pam_schema":2}"#,
            )
            .unwrap();
            let parent = env.record.parent().unwrap();
            fs::set_permissions(parent, fs::Permissions::from_mode(0o000)).unwrap();
            let audit = inspect_pam(&env);
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o755));

            let mut report = Report {
                quiet: true,
                ..Report::default()
            };
            pam_health_from_audit(&mut report, &env, &audit);
            assert!(report.failed >= 1, "expected doctor to fail on EACCES");
            assert!(
                report.warnings >= 1,
                "expected fallback schema note instead of healthy ok"
            );
            assert!(
                report
                    .messages
                    .iter()
                    .any(|m| m.starts_with("bad: permission denied")
                        && m.contains("incomplete")
                        && m.contains("systemd-tmpfiles --create /usr/lib/tmpfiles.d/omafaze.conf")),
                "{:?}",
                report.messages
            );
            assert!(
                !report.messages.iter().any(|m| m.contains("matches package")),
                "{:?}",
                report.messages
            );
        }

        // Also cover explicit synthetic audit deterministically under any UID.
        let mut synthetic = inspect_pam(&env);
        synthetic.active = true;
        synthetic.state_readable = false;
        synthetic.state_permission_denied = true;
        synthetic.state_error = Some(format!("{}: Permission denied", env.record.display()));
        let mut report = Report {
            quiet: true,
            ..Report::default()
        };
        pam_health_from_audit(&mut report, &env, &synthetic);
        assert_eq!(report.failed, 1);
        assert_eq!(report.warnings, 1);
        assert!(report
            .messages
            .iter()
            .any(|m| m.starts_with("bad: permission denied")
                && m.contains("incomplete")
                && m.contains("systemd-tmpfiles --create /usr/lib/tmpfiles.d/omafaze.conf")));
        assert!(!report.messages.iter().any(|m| m.contains("matches package")));
    }
}
