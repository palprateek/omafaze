//! Root-only CLI operations. Enrollment and gallery edits are delegated to
//! the installed backend using the same command contract.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Command, ExitCode, ExitStatus};

use super::{
    CONFIG, PLACES, appearances, engine, greetd_in_use, login_supported, on, prefix, sddm_drop_ins,
    status_user,
};

pub(super) const LOGIN_DROP_IN: &str = "/etc/sddm.conf.d/20-omafaze.conf";

pub(super) fn run(command: &str, args: &[OsString]) -> ExitCode {
    match apply(command, args) {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("omafaze: {error}");
            ExitCode::FAILURE
        }
    }
}

fn apply(command: &str, args: &[OsString]) -> Result<u8, String> {
    let command = if command == "add" { "enroll" } else { command };
    if !rustix::process::geteuid().is_root() {
        return Err(elevate(command, &args[1..]));
    }
    // `dispatch` validates the entire argument list before reaching the
    // root/elevation boundary (including when the command is re-executed).
    match command {
        "set" => {
            let key = args[1].to_string_lossy();
            let value = args[2].to_string_lossy();
            write_setting(&key, &value)?;
            if matches!(key.as_ref(), "device" | "rgb_fallback") {
                super::lifecycle::root::sync_camera_access()?;
            }
            println!("{key}={value}");
        }
        "apply" => {
            let expected_rev = args[1].to_string_lossy();
            let mut pairs = Vec::with_capacity(args.len() - 2);
            for raw in &args[2..] {
                let s = raw.to_string_lossy();
                let (k, v) = s
                    .split_once('=')
                    .ok_or_else(|| format!("expected key=value, got '{s}'"))?;
                pairs.push((k.to_owned(), v.to_owned()));
            }
            apply_settings(&expected_rev, &pairs)?;
            if pairs
                .iter()
                .any(|(k, _)| matches!(k.as_str(), "device" | "rgb_fallback"))
            {
                super::lifecycle::root::sync_camera_access()?;
            }
            for (k, v) in pairs {
                println!("{k}={v}");
            }
        }
        "enable" | "disable" => toggle(command == "enable", &args[1..])?,
        "enroll" => {
            let code = engine_call("enroll", &status_user()?, &args[1..])?;
            if code != 0 {
                return Ok(code);
            }
            let config = fs::read_to_string(CONFIG).unwrap_or_default();
            if login_supported() && on(&config, "login") {
                if greetd_in_use() {
                    super::lifecycle::root::set_greetd_login(true)?;
                } else if !Path::new(LOGIN_DROP_IN).is_file() {
                    select_theme()?;
                }
            }
        }
        "rename" => {
            let name = args[2..].join(OsStr::new(" "));
            return engine_call("rename", &status_user()?, &[args[1].clone(), name]);
        }
        "remove" => return engine_call("remove", &status_user()?, &args[1..2]),
        _ => return Err("unknown administrative operation".into()),
    }
    Ok(0)
}

fn elevate(command: &str, args: &[OsString]) -> String {
    match elevated(command, args) {
        Ok(mut invocation) => format!("cannot request authorization: {}", invocation.exec()),
        Err(error) => error,
    }
}

pub(super) fn elevated(command: &str, args: &[OsString]) -> Result<Command, String> {
    let installed = prefix().join("bin/omafaze");
    if !std::env::current_exe().is_ok_and(|path| path == installed) {
        return Err(
            "refusing to elevate a development build; run the installed omafaze command".into(),
        );
    }
    let terminal = io::stdin().is_terminal();
    let mut invocation = Command::new(if terminal {
        "/usr/bin/sudo"
    } else {
        "/usr/bin/pkexec"
    });
    if terminal {
        invocation.arg("--");
    }
    invocation.arg(installed).arg(command).args(args);
    Ok(invocation)
}

fn engine_call(command: &str, user: &str, args: &[OsString]) -> Result<u8, String> {
    Command::new(engine())
        .arg(command)
        .arg(user)
        .args(args)
        .status()
        .map(exit_status)
        .map_err(|error| format!("cannot run Omafaze engine: {error}"))
}

fn exit_status(status: ExitStatus) -> u8 {
    status
        .code()
        .or_else(|| status.signal().map(|n| 128 + n))
        .unwrap_or(1) as u8
}

pub(super) fn replace_key(config: &str, key: &str, value: &str) -> String {
    let mut result = String::new();
    let mut replaced = false;
    for line in config.split_inclusive('\n') {
        if line
            .split_once('=')
            .is_some_and(|(name, _)| name.trim() == key)
        {
            result.push_str(&format!("{key}={value}"));
            if line.ends_with('\n') {
                result.push('\n');
            }
            replaced = true;
        } else {
            result.push_str(line);
        }
    }
    if !replaced {
        if !result.is_empty() && !result.ends_with('\n') {
            result.push('\n');
        }
        result.push_str(&format!("{key}={value}\n"));
    }
    result
}

fn write_setting(key: &str, value: &str) -> Result<(), String> {
    let path = Path::new(CONFIG);
    let config = match fs::read_to_string(path) {
        Ok(config) => config,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::read_to_string(prefix().join("share/omafaze/config"))
                .map_err(|error| format!("cannot read default config: {error}"))?
        }
        Err(error) => return Err(format!("cannot read {CONFIG}: {error}")),
    };
    write_atomic(path, &replace_key(&config, key, value))
        .map_err(|error| format!("cannot write {CONFIG}: {error}"))
}

/// Atomically apply multiple validated key=value settings if the current
/// config file matches `expected_rev` (prevents lost concurrent edits).
fn apply_settings(expected_rev: &str, pairs: &[(String, String)]) -> Result<(), String> {
    use rustix::fs::{FlockOperation, flock};
    let path = Path::new(CONFIG);
    let parent = path.parent().ok_or("invalid config path")?;
    ensure_config_parent(parent).map_err(|e| format!("cannot prepare {}: {e}", parent.display()))?;
    let lock = fs::File::open(parent).map_err(|e| format!("cannot lock {CONFIG}: {e}"))?;
    flock(&lock, FlockOperation::LockExclusive)
        .map_err(|e| format!("cannot lock {CONFIG}: {e}"))?;
    let config = match fs::read_to_string(path) {
        Ok(config) => config,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::read_to_string(prefix().join("share/omafaze/config"))
                .map_err(|error| format!("cannot read default config: {error}"))?
        }
        Err(error) => return Err(format!("cannot read {CONFIG}: {error}")),
    };
    let current = super::config_revision(&config);
    if current != expected_rev {
        return Err(format!(
            "config changed since it was read (expected {expected_rev}, found {current}); reload and retry"
        ));
    }
    let mut updated = config;
    for (k, v) in pairs {
        updated = replace_key(&updated, k, v);
    }
    write_atomic(path, &updated).map_err(|error| format!("cannot write {CONFIG}: {error}"))
}

fn is_managed_config_dir(dir: &Path) -> bool {
    Path::new(CONFIG).parent() == Some(dir) || Path::new(LOGIN_DROP_IN).parent() == Some(dir)
}

fn ensure_config_parent(parent: &Path) -> io::Result<()> {
    ensure_config_parent_checked(parent, is_managed_config_dir(parent))
}

fn validate_config_dir(dir: &Path, enforce_trust: bool, repair_mode: bool) -> io::Result<()> {
    let meta = fs::symlink_metadata(dir)?;
    if !meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{}: not a directory", dir.display()),
        ));
    }
    let trusted_uid = if cfg!(test) {
        rustix::process::geteuid().as_raw()
    } else {
        0
    };
    if enforce_trust {
        if meta.uid() != trusted_uid || meta.mode() & 0o1022 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("{}: not a trusted directory", dir.display()),
            ));
        }
        if repair_mode && meta.mode() & 0o777 != 0o755 {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o755))?;
        }
    }
    Ok(())
}

fn ensure_config_parent_checked(parent: &Path, managed: bool) -> io::Result<()> {
    let mut missing = Vec::new();
    let mut cur = parent;
    loop {
        match fs::symlink_metadata(cur) {
            Ok(_) => break,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                missing.push(cur.to_path_buf());
                cur = match cur.parent() {
                    Some(p) if !p.as_os_str().is_empty() => p,
                    _ => break,
                };
            }
            Err(e) => return Err(e),
        }
    }
    // Newly created ancestor/target segments must be 0755 regardless of umask,
    // without modifying pre-existing caller directories such as `/tmp`.
    for dir in missing.into_iter().rev() {
        match fs::DirBuilder::new().mode(0o755).create(&dir) {
            Ok(()) => fs::set_permissions(&dir, fs::Permissions::from_mode(0o755))?,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                validate_config_dir(&dir, true, true)?;
            }
            Err(e) => return Err(e),
        }
    }
    validate_config_dir(parent, managed, managed)
}

pub(super) fn write_atomic(path: &Path, text: &str) -> io::Result<()> {
    write_atomic_checked(
        path,
        text,
        path.parent().is_some_and(is_managed_config_dir),
    )
}

fn write_atomic_checked(path: &Path, text: &str, managed: bool) -> io::Result<()> {
    let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    ensure_config_parent_checked(parent, managed)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(text.as_bytes())?;
    if rustix::process::geteuid().is_root() {
        rustix::fs::fchown(
            file.as_file(),
            Some(rustix::process::Uid::ROOT),
            Some(rustix::process::Gid::ROOT),
        )?;
    }
    file.as_file()
        .set_permissions(fs::Permissions::from_mode(0o644))?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|error| error.error)?;
    Ok(())
}

fn toggle(enable: bool, args: &[OsString]) -> Result<(), String> {
    let value = if enable { "on" } else { "off" };
    for arg in args {
        let place = arg.to_string_lossy();
        let one = [place.as_ref()];
        let places = if place == "all" {
            PLACES.as_slice()
        } else {
            &one
        };
        for &place in places {
            if place == "login" && enable && !login_supported() {
                println!("Omafaze for login: not available (no supported login manager)");
                continue;
            }
            if place == "login" && greetd_in_use() {
                if !enable {
                    // Turn the setting off before removing the integration so
                    // greetd's boot-time repair leaves it alone.
                    write_setting(place, value)?;
                }
                super::lifecycle::root::set_greetd_login(enable)?;
                if enable {
                    write_setting(place, value)?;
                    if appearances(&engine(), &status_user()?).is_empty() {
                        println!("  (the login screen starts scanning after: omafaze enroll)");
                    }
                }
                println!("Omafaze for {place}: {value}");
                continue;
            }
            write_setting(place, value)?;
            if place == "login" {
                if enable {
                    if appearances(&engine(), &status_user()?).is_empty() {
                        println!("  (the login screen switches to Omafaze after: omafaze enroll)");
                    } else {
                        select_theme()?;
                    }
                } else if let Err(error) = fs::remove_file(LOGIN_DROP_IN)
                    && error.kind() != io::ErrorKind::NotFound
                {
                    return Err(format!("cannot remove the Omafaze login override: {error}"));
                }
            }
            println!("Omafaze for {place}: {value}");
        }
    }
    Ok(())
}

pub(super) fn select_theme() -> Result<(), String> {
    let Some(text) = theme_configuration()? else {
        return Ok(());
    };
    write_atomic(Path::new(LOGIN_DROP_IN), &text)
        .map_err(|error| format!("cannot select the Omafaze login theme: {error}"))
}

pub(super) fn theme_configuration() -> Result<Option<String>, String> {
    if !Path::new("/usr/share/sddm/themes/omafaze/Main.qml").is_file() {
        return Ok(None);
    }
    let mut files = sddm_drop_ins();
    files.push("/etc/sddm.conf".into());
    let mut other = String::new();
    for path in files {
        if path == Path::new(LOGIN_DROP_IN) || !path.is_file() {
            continue;
        }
        let text = fs::read_to_string(&path)
            .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
        for (key, value) in text.lines().filter_map(|line| line.split_once('=')) {
            if key.trim() == "GreeterEnvironment" {
                other = value.trim_start().into();
            }
        }
    }
    let own = "QML_XHR_ALLOW_FILE_READ=1";
    let environment = if other.is_empty() || other.contains("QML_XHR_ALLOW_FILE_READ") {
        own.to_string()
    } else {
        format!("{other},{own}")
    };
    Ok(Some(format!(
        "# Omafaze login theme (omafaze disable login reverts to Omarchy's theme)\n\
         [General]\nGreeterEnvironment={environment}\n\n[Theme]\nCurrent=omafaze\n"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_every_assignment_and_does_not_rewrite_unrelated_lines() {
        let input = "# comment\nlock = on # comment\nunknown=value\n lock=off\n";
        assert_eq!(
            replace_key(input, "lock", "off"),
            "# comment\nlock=off\nunknown=value\nlock=off\n"
        );
        assert_eq!(
            replace_key("lock=off", "login", "on"),
            "lock=off\nlogin=on\n"
        );
    }

    #[test]
    fn write_atomic_creates_public_dirs_without_touching_tmp_and_enforces_managed_trust() {
        let tmp = std::env::temp_dir();
        let tmp_before = fs::symlink_metadata(&tmp).unwrap().mode() & 0o7777;
        let root = tmp.join(format!("omafaze-mutate-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);

        let nested = root.join("sub/config");
        write_atomic(&nested, "lock=on\n").unwrap();
        assert_eq!(fs::symlink_metadata(&tmp).unwrap().mode() & 0o7777, tmp_before);
        assert_eq!(fs::metadata(root.join("sub")).unwrap().mode() & 0o777, 0o755);
        assert_eq!(fs::metadata(&nested).unwrap().mode() & 0o777, 0o644);

        // Pre-existing managed config dir with restrictive 0700 is repaired cleanly.
        let managed = root.join("etc-omafaze");
        fs::create_dir_all(&managed).unwrap();
        fs::set_permissions(&managed, fs::Permissions::from_mode(0o700)).unwrap();
        write_atomic_checked(&managed.join("config"), "sudo=on\n", true).unwrap();
        assert_eq!(fs::metadata(&managed).unwrap().mode() & 0o777, 0o755);
        assert_eq!(fs::metadata(managed.join("config")).unwrap().mode() & 0o777, 0o644);

        // Untrusted group-writable managed dir must fail closed without chmod.
        let untrusted = root.join("untrusted-etc");
        fs::create_dir_all(&untrusted).unwrap();
        fs::set_permissions(&untrusted, fs::Permissions::from_mode(0o775)).unwrap();
        assert!(write_atomic_checked(&untrusted.join("config"), "sudo=on\n", true).is_err());
        assert_eq!(fs::metadata(&untrusted).unwrap().mode() & 0o777, 0o775);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn validate_config_dir_rejects_symlinks_and_repairs_restrictive_mode() {
        let root = std::env::temp_dir().join(format!("omafaze-mutate-race-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        let target = root.join("real");
        fs::create_dir_all(&target).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o700)).unwrap();

        let sym = root.join("sym-dir");
        std::os::unix::fs::symlink(&target, &sym).unwrap();
        assert!(validate_config_dir(&sym, true, true).is_err());
        assert_eq!(fs::symlink_metadata(&target).unwrap().mode() & 0o777, 0o700);

        validate_config_dir(&target, true, true).unwrap();
        assert_eq!(fs::symlink_metadata(&target).unwrap().mode() & 0o777, 0o755);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn write_atomic_umask_0077_child_creates_0755_dirs_and_0644_file() {
        if let (Some(unmanaged_os), Some(managed_os)) = (
            std::env::var_os("OMAFAZE_MUTATE_UMASK_UNMANAGED"),
            std::env::var_os("OMAFAZE_MUTATE_UMASK_MANAGED"),
        ) {
            rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o077));
            write_atomic_checked(&Path::new(&unmanaged_os).join("a/b/config"), "lock=on\n", false)
                .unwrap();
            write_atomic_checked(&Path::new(&managed_os).join("etc/omafaze/config"), "sudo=on\n", true)
                .unwrap();
            return;
        }

        let tmp = std::env::temp_dir();
        let tmp_before = fs::symlink_metadata(&tmp).unwrap().mode() & 0o7777;
        let root = tmp.join(format!("omafaze-mutate-umask-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let unmanaged = root.join("unmanaged");
        let managed = root.join("managed");

        let _fork_guard = crate::public_cli::TEST_SUBPROCESS_LOCK.write().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("public_cli::mutate::tests::write_atomic_umask_0077_child_creates_0755_dirs_and_0644_file")
            .env("OMAFAZE_MUTATE_UMASK_UNMANAGED", &unmanaged)
            .env("OMAFAZE_MUTATE_UMASK_MANAGED", &managed)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "umask child failed: {}\n{}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(fs::symlink_metadata(&tmp).unwrap().mode() & 0o7777, tmp_before);

        for dir in [
            unmanaged.clone(),
            unmanaged.join("a"),
            unmanaged.join("a/b"),
            managed.clone(),
            managed.join("etc"),
            managed.join("etc/omafaze"),
        ] {
            assert_eq!(fs::metadata(&dir).unwrap().mode() & 0o777, 0o755, "{}", dir.display());
        }
        for file in [
            unmanaged.join("a/b/config"),
            managed.join("etc/omafaze/config"),
        ] {
            assert_eq!(fs::metadata(&file).unwrap().mode() & 0o777, 0o644, "{}", file.display());
        }

        let _ = fs::remove_dir_all(&root);
    }
}
