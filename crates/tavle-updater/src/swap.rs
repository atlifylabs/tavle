use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// Describes how the currently running Tavle binaries are installed on disk.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum InstallLayout {
    /// macOS `.app` bundle (e.g. `/Applications/Tavle.app`)
    MacOsAppBundle { app_dir: PathBuf },
    /// Standalone binaries in a directory (e.g. `~/.local/bin`, `/usr/local/bin`, `%LOCALAPPDATA%\Programs\Tavle\bin`)
    BinDir { bin_dir: PathBuf },
}

impl InstallLayout {
    /// Detect the install layout from the current executable path (following symlinks on Unix,
    /// and stripping Linux `/proc/self/exe` `" (deleted)"` suffixes if already swapped).
    pub fn detect(current_exe: &Path) -> Result<Self> {
        let cleaned = sanitize_exe_path(current_exe);
        let resolved = std::fs::canonicalize(&cleaned).unwrap_or(cleaned);
        if let Some(app_dir) = detect_macos_app_bundle(&resolved) {
            return Ok(Self::MacOsAppBundle { app_dir });
        }
        let bin_dir = resolved.parent().map(Path::to_path_buf).ok_or_else(|| {
            anyhow::anyhow!(
                "cannot determine parent directory of {}",
                resolved.display()
            )
        })?;
        Ok(Self::BinDir { bin_dir })
    }

    /// Return the canonical live executable path for `binary_name` (e.g. `"tavle"`, `"tavle-ui"`,
    /// `"tavle-daemon"`) inside this layout.
    ///
    /// Always use this instead of `std::env::current_exe()` after an in-place binary swap: on Linux,
    /// `/proc/self/exe` resolves to `<path>.old` or `<path> (deleted)` once the running inode has
    /// been renamed or unlinked, which causes `exec()` / `spawn()` to launch the old binary or fail
    /// with `ENOENT`.
    pub fn binary_path(&self, binary_name: &str) -> PathBuf {
        let file_name = if binary_name.ends_with(std::env::consts::EXE_SUFFIX) {
            binary_name.to_string()
        } else {
            format!("{binary_name}{}", std::env::consts::EXE_SUFFIX)
        };
        match self {
            Self::MacOsAppBundle { app_dir } => {
                app_dir.join("Contents").join("MacOS").join(file_name)
            }
            Self::BinDir { bin_dir } => bin_dir.join(file_name),
        }
    }

    /// Preferred asset key in `manifest.json` for this OS, architecture, and layout.
    pub fn preferred_asset_key(&self) -> Option<&'static str> {
        match (std::env::consts::OS, std::env::consts::ARCH, self) {
            ("macos", "aarch64", Self::MacOsAppBundle { .. }) => Some("macos-arm64-dmg"),
            ("macos", "aarch64", Self::BinDir { .. }) => Some("macos-arm64-tar"),
            ("linux", "x86_64", _) => Some("linux-x86_64"),
            ("windows", "x86_64", _) => Some("windows-x86_64"),
            _ => None,
        }
    }
}

/// Strip Linux `/proc/self/exe` `" (deleted)"` suffixes and `.old`/`.prev` backup suffixes so
/// path detection and fallback relaunches always target the live executable path.
pub fn sanitize_exe_path(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    let without_deleted = raw.strip_suffix(" (deleted)").unwrap_or(&raw);
    let cleaned = without_deleted
        .strip_suffix(".old")
        .or_else(|| without_deleted.strip_suffix(".prev"))
        .unwrap_or(without_deleted);
    PathBuf::from(cleaned)
}

/// If `exe_path` is inside `<...>/Something.app/Contents/MacOS/<bin>`, return `<...>/Something.app`.
pub fn detect_macos_app_bundle(exe_path: &Path) -> Option<PathBuf> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let macos_dir = exe_path.parent()?;
    if macos_dir.file_name()?.to_str()? != "MacOS" {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name()?.to_str()? != "Contents" {
        return None;
    }
    let app_dir = contents_dir.parent()?;
    if app_dir.extension()?.to_str()? != "app" {
        return None;
    }
    Some(app_dir.to_path_buf())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApplyOutcome {
    pub version: String,
    pub layout: InstallLayout,
    pub replaced_paths: Vec<PathBuf>,
    pub backup_paths: Vec<PathBuf>,
}

/// Atomically swap staged binaries (or macOS `Tavle.app`) into the live install location,
/// leaving `.prev` / `.old` backups so startup rollback can recover if the new version fails.
pub fn apply_staged_payload(
    staged_root: &Path,
    version: &str,
    layout: &InstallLayout,
) -> Result<ApplyOutcome> {
    match layout {
        InstallLayout::MacOsAppBundle { app_dir } => {
            apply_macos_app_bundle(staged_root, version, app_dir)
        }
        InstallLayout::BinDir { bin_dir } => apply_bin_dir(staged_root, version, bin_dir),
    }
}

fn apply_macos_app_bundle(
    staged_root: &Path,
    version: &str,
    app_dir: &Path,
) -> Result<ApplyOutcome> {
    let staged_app = staged_bundle(staged_root);
    if !staged_app.is_dir() {
        bail!(
            "staged macOS app bundle not found at {}",
            staged_app.display()
        );
    }

    let parent = app_dir
        .parent()
        .ok_or_else(|| anyhow::anyhow!("invalid macOS app path {}", app_dir.display()))?;
    let app_name = app_dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("Tavle.app");
    let new_app = parent.join(format!("{app_name}.new"));
    let prev_app = parent.join(format!("{app_name}.prev"));

    let _ = std::fs::remove_dir_all(&new_app);
    let _ = std::fs::remove_dir_all(&prev_app);

    let status = Command::new("ditto")
        .arg(&staged_app)
        .arg(&new_app)
        .status()
        .context("run ditto to stage Tavle.app.new")?;
    if !status.success() {
        bail!("ditto failed with {status}");
    }

    // Clear quarantine & verify signature before swapping live bundle
    let _ = Command::new("xattr")
        .args(["-dr", "com.apple.quarantine"])
        .arg(&new_app)
        .status();

    let verify = Command::new("codesign")
        .args(["--verify", "--deep", "--strict"])
        .arg(&new_app)
        .status()
        .context("verify codesign of staged Tavle.app")?;
    if !verify.success() {
        let _ = std::fs::remove_dir_all(&new_app);
        bail!("codesign verification failed for staged Tavle.app");
    }

    if app_dir.exists() {
        std::fs::rename(app_dir, &prev_app)
            .with_context(|| format!("backup {} -> {}", app_dir.display(), prev_app.display()))?;
    }
    if let Err(err) = std::fs::rename(&new_app, app_dir) {
        // Immediate rollback on rename failure
        if prev_app.exists() {
            let _ = std::fs::rename(&prev_app, app_dir);
        }
        return Err(err)
            .with_context(|| format!("swap {} -> {}", new_app.display(), app_dir.display()));
    }

    Ok(ApplyOutcome {
        version: version.to_string(),
        layout: InstallLayout::MacOsAppBundle {
            app_dir: app_dir.to_path_buf(),
        },
        replaced_paths: vec![app_dir.to_path_buf()],
        backup_paths: vec![prev_app],
    })
}

fn apply_bin_dir(staged_root: &Path, version: &str, bin_dir: &Path) -> Result<ApplyOutcome> {
    let suffix = std::env::consts::EXE_SUFFIX;
    let bin_names = [
        format!("tavle{suffix}"),
        format!("atlify-board{suffix}"),
        format!("tavle-ui{suffix}"),
        format!("tavle-daemon{suffix}"),
    ];

    let mut replaced = Vec::new();
    let mut backups = Vec::new();

    for name in &bin_names {
        let src = find_binary_in_dir(staged_root, name);
        let Some(src) = src else {
            continue;
        };
        let dst = bin_dir.join(name);
        // Install the Tavle CLI and refresh any already installed aliases or companions.
        if !dst.exists() && name != &bin_names[0] {
            continue;
        }

        let backup = bin_dir.join(format!("{name}.old"));
        let tmp_new = bin_dir.join(format!("{name}.new"));
        let _ = std::fs::remove_file(&tmp_new);
        let _ = std::fs::remove_file(&backup);

        std::fs::copy(&src, &tmp_new)
            .with_context(|| format!("copy {} -> {}", src.display(), tmp_new.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp_new, std::fs::Permissions::from_mode(0o755))?;
        }

        if dst.exists() {
            // On Windows, renaming a running executable to `.old` succeeds (deleting it does not).
            // On Unix, renaming also keeps an atomic rollback copy ready.
            std::fs::rename(&dst, &backup)
                .with_context(|| format!("backup {} -> {}", dst.display(), backup.display()))?;
        }

        if let Err(err) = std::fs::rename(&tmp_new, &dst) {
            if backup.exists() {
                let _ = std::fs::rename(&backup, &dst);
            }
            let _ = std::fs::remove_file(&tmp_new);
            return Err(err)
                .with_context(|| format!("swap {} -> {}", tmp_new.display(), dst.display()));
        }

        replaced.push(dst);
        if backup.exists() {
            backups.push(backup);
        }
    }

    if replaced.is_empty() {
        bail!(
            "no matching Tavle binaries found in staged directory {}",
            staged_root.display()
        );
    }

    Ok(ApplyOutcome {
        version: version.to_string(),
        layout: InstallLayout::BinDir {
            bin_dir: bin_dir.to_path_buf(),
        },
        replaced_paths: replaced,
        backup_paths: backups,
    })
}

/// Remove stale `.old` / `.prev` backup binaries after a successful boot.
pub fn cleanup_old_backups(current_exe: &Path) {
    let Ok(layout) = InstallLayout::detect(current_exe) else {
        return;
    };
    match layout {
        InstallLayout::MacOsAppBundle { app_dir } => {
            if let (Some(parent), Some(name)) = (
                app_dir.parent(),
                app_dir.file_name().and_then(|s| s.to_str()),
            ) {
                let prev = parent.join(format!("{name}.prev"));
                if prev.exists() {
                    let _ = std::fs::remove_dir_all(&prev);
                }
                let new_tmp = parent.join(format!("{name}.new"));
                if new_tmp.exists() {
                    let _ = std::fs::remove_dir_all(&new_tmp);
                }
            }
        }
        InstallLayout::BinDir { bin_dir } => {
            let suffix = std::env::consts::EXE_SUFFIX;
            for base in ["tavle", "atlify-board", "tavle-ui", "tavle-daemon"] {
                let old = bin_dir.join(format!("{base}{suffix}.old"));
                if old.exists() {
                    let _ = std::fs::remove_file(&old);
                }
                let new_tmp = bin_dir.join(format!("{base}{suffix}.new"));
                if new_tmp.exists() {
                    let _ = std::fs::remove_file(&new_tmp);
                }
            }
        }
    }
}

pub(crate) fn staged_bundle(root: &Path) -> PathBuf {
    let current = root.join("Tavle.app");
    let previous = root.join("atlify-board.app");
    if !current.is_dir() && previous.is_dir() {
        previous
    } else {
        current
    }
}

/// Locate a binary either directly in `root` or one directory deeper (extracted tarball/zip folder).
pub fn find_binary_in_dir(root: &Path, filename: &str) -> Option<PathBuf> {
    let direct = root.join(filename);
    if direct.is_file() {
        return Some(direct);
    }
    let macos_bin = staged_bundle(root).join("Contents/MacOS").join(filename);
    if macos_bin.is_file() {
        return Some(macos_bin);
    }
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                let nested = p.join(filename);
                if nested.is_file() {
                    return Some(nested);
                }
            }
        }
    }
    None
}
