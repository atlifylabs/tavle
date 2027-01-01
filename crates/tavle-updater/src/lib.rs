pub mod manifest;
pub mod swap;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub use manifest::{
    DEFAULT_MANIFEST_URL, DEFAULT_RELEASE_SIGNING_PUBKEY_HEX, MANIFEST_SIGNING_DOMAIN,
    ReleaseAsset, ReleaseManifest, SemVer, is_eligible_for_rollout, is_newer_version,
    rollout_bucket, sign_manifest_bytes, verify_manifest_signature,
};
pub use swap::{
    ApplyOutcome, InstallLayout, apply_staged_payload, cleanup_old_backups,
    detect_macos_app_bundle, find_binary_in_dir, sanitize_exe_path,
};

/// Returns true when background automatic updates are disabled via `TAVLE_NO_AUTO_UPDATE=1`.
pub fn auto_update_disabled() -> bool {
    std::env::var("TAVLE_NO_AUTO_UPDATE")
        .or_else(|_| std::env::var("ATLIFY_BOARD_NO_AUTO_UPDATE"))
        .ok()
        .map(|v| {
            let low = v.trim().to_ascii_lowercase();
            matches!(low.as_str(), "1" | "true" | "yes" | "on")
        })
        .unwrap_or(false)
}

#[derive(Debug, Clone)]
pub struct UpdateConfig {
    pub current_version: String,
    pub channel: String,
    pub manifest_url: String,
    pub pubkey_hex: String,
    pub storage_dir: PathBuf,
    pub node_seed: String,
}

impl UpdateConfig {
    pub fn from_env(storage_dir: impl Into<PathBuf>, node_seed: impl Into<String>) -> Self {
        Self {
            current_version: env!("CARGO_PKG_VERSION").to_string(),
            channel: std::env::var("TAVLE_UPDATE_CHANNEL")
                .or_else(|_| std::env::var("ATLIFY_BOARD_UPDATE_CHANNEL"))
                .unwrap_or_else(|_| "stable".into()),
            manifest_url: std::env::var("TAVLE_UPDATE_URL")
                .or_else(|_| std::env::var("ATLIFY_BOARD_UPDATE_URL"))
                .unwrap_or_else(|_| DEFAULT_MANIFEST_URL.into()),
            pubkey_hex: std::env::var("TAVLE_UPDATE_PUBKEY")
                .or_else(|_| std::env::var("ATLIFY_BOARD_UPDATE_PUBKEY"))
                .unwrap_or_else(|_| DEFAULT_RELEASE_SIGNING_PUBKEY_HEX.into()),
            storage_dir: storage_dir.into(),
            node_seed: node_seed.into(),
        }
    }

    pub fn updates_dir(&self) -> PathBuf {
        self.storage_dir.join("updates")
    }

    pub fn state_path(&self) -> PathBuf {
        self.updates_dir().join("state.json")
    }

    pub fn staged_meta_path(&self) -> PathBuf {
        self.updates_dir().join("staged.json")
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpdaterState {
    #[serde(default)]
    pub last_checked_at: Option<String>,
    #[serde(default)]
    pub last_applied_version: Option<String>,
    #[serde(default)]
    pub failed_versions: BTreeSet<String>,
}

impl UpdaterState {
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let raw = serde_json::to_string_pretty(self)?;
        std::fs::write(path, raw)?;
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StagedUpdate {
    pub version: String,
    pub tag: String,
    pub channel: String,
    pub asset_key: String,
    pub sha256: String,
    pub staged_root: PathBuf,
    pub layout: InstallLayout,
    pub staged_at: String,
}

impl StagedUpdate {
    pub fn load(path: &Path) -> Option<Self> {
        let raw = std::fs::read_to_string(path).ok()?;
        let staged: Self = serde_json::from_str(&raw).ok()?;
        if staged.staged_root.is_dir() {
            Some(staged)
        } else {
            None
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, serde_json::to_string_pretty(self)?)?;
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateCheck {
    pub current_version: String,
    pub latest_version: String,
    pub tag: String,
    pub channel: String,
    pub update_available: bool,
    pub rollout_eligible: bool,
    pub rollout_percent: u8,
    pub skipped_reason: Option<String>,
    pub asset_key: Option<String>,
    pub manifest: ReleaseManifest,
}

fn http_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(format!("tavle-updater/{}", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(120))
        .build()
        .context("build updater HTTP client")
}

/// Fetch `manifest.json` + `manifest.json.sig`, verify the Ed25519 signature BEFORE parsing,
/// and evaluate version, channel, failed-version quarantine, and rollout eligibility.
pub async fn check_for_update(cfg: &UpdateConfig) -> Result<UpdateCheck> {
    let client = http_client()?;
    let manifest_bytes = client
        .get(&cfg.manifest_url)
        .send()
        .await
        .with_context(|| format!("fetch {}", cfg.manifest_url))?
        .error_for_status()
        .with_context(|| format!("HTTP error fetching {}", cfg.manifest_url))?
        .bytes()
        .await?;

    let sig_url = format!("{}.sig", cfg.manifest_url);
    let sig_hex = client
        .get(&sig_url)
        .send()
        .await
        .with_context(|| format!("fetch {}", sig_url))?
        .error_for_status()
        .with_context(|| format!("HTTP error fetching {}", sig_url))?
        .text()
        .await?;

    verify_manifest_signature(&manifest_bytes, &sig_hex, &cfg.pubkey_hex)?;

    let manifest: ReleaseManifest =
        serde_json::from_slice(&manifest_bytes).context("parse verified manifest.json")?;

    let mut state = UpdaterState::load(&cfg.state_path());
    state.last_checked_at = Some(chrono::Utc::now().to_rfc3339());
    let _ = state.save(&cfg.state_path());

    let newer = is_newer_version(&cfg.current_version, &manifest.version)?;
    let rollout_eligible =
        is_eligible_for_rollout(&cfg.node_seed, &manifest.version, manifest.rollout_percent);

    let layout = std::env::current_exe()
        .ok()
        .and_then(|p| InstallLayout::detect(&p).ok());
    let asset_key = layout
        .as_ref()
        .and_then(|l| l.preferred_asset_key())
        .map(str::to_string);

    let mut skipped_reason = None;
    if !newer {
        skipped_reason = Some("already up to date".into());
    } else if manifest.channel != cfg.channel && cfg.channel == "stable" {
        skipped_reason = Some(format!(
            "manifest channel '{}' does not match configured channel '{}'",
            manifest.channel, cfg.channel
        ));
    } else if state.failed_versions.contains(&manifest.version) {
        skipped_reason = Some(format!(
            "version {} previously failed health check and is quarantined",
            manifest.version
        ));
    } else if !rollout_eligible {
        skipped_reason = Some(format!(
            "not in {}% rollout cohort yet",
            manifest.rollout_percent
        ));
    } else if asset_key
        .as_deref()
        .is_none_or(|k| !manifest.assets.contains_key(k))
    {
        skipped_reason = Some("no prebuilt asset for this platform/layout".into());
    }

    let update_available = skipped_reason.is_none();

    Ok(UpdateCheck {
        current_version: cfg.current_version.clone(),
        latest_version: manifest.version.clone(),
        tag: manifest.tag.clone(),
        channel: manifest.channel.clone(),
        update_available,
        rollout_eligible,
        rollout_percent: manifest.rollout_percent,
        skipped_reason,
        asset_key,
        manifest,
    })
}

/// Download, SHA-256 verify, extract, and self-check an update into `<storage>/updates/staged-<ver>/`
/// without disturbing any running Tavle process.
pub async fn stage_update(
    cfg: &UpdateConfig,
    manifest: &ReleaseManifest,
    current_exe: &Path,
) -> Result<StagedUpdate> {
    let layout = InstallLayout::detect(current_exe)?;
    let asset_key = layout
        .preferred_asset_key()
        .ok_or_else(|| anyhow::anyhow!("unsupported platform for automatic update"))?;
    let asset = manifest
        .assets
        .get(asset_key)
        .ok_or_else(|| anyhow::anyhow!("manifest missing asset for '{asset_key}'"))?;

    // Reuse an already verified staged payload for the exact same version + sha256
    if let Some(existing) = StagedUpdate::load(&cfg.staged_meta_path())
        && existing.version == manifest.version
        && existing.sha256.eq_ignore_ascii_case(&asset.sha256)
        && existing.layout == layout
    {
        return Ok(existing);
    }

    let updates_dir = cfg.updates_dir();
    std::fs::create_dir_all(&updates_dir)?;
    let staging_dir = updates_dir.join(format!("staged-{}", manifest.version));
    let _ = std::fs::remove_dir_all(&staging_dir);
    std::fs::create_dir_all(&staging_dir)?;

    let archive_path = staging_dir.join(&asset.name);
    let client = http_client()?;
    let bytes = client
        .get(&asset.url)
        .send()
        .await
        .with_context(|| format!("download {}", asset.url))?
        .error_for_status()
        .with_context(|| format!("HTTP error downloading {}", asset.url))?
        .bytes()
        .await?;

    let actual_sha256 = hex::encode(Sha256::digest(&bytes));
    if !actual_sha256.eq_ignore_ascii_case(&asset.sha256) {
        let _ = std::fs::remove_dir_all(&staging_dir);
        bail!(
            "SHA-256 mismatch for {}: expected {}, got {}",
            asset.name,
            asset.sha256,
            actual_sha256
        );
    }
    std::fs::write(&archive_path, &bytes)?;

    let payload_dir = staging_dir.join("payload");
    std::fs::create_dir_all(&payload_dir)?;

    match asset.kind.as_str() {
        "tar.gz" => {
            let status = Command::new("tar")
                .arg("-xzf")
                .arg(&archive_path)
                .arg("-C")
                .arg(&payload_dir)
                .status()
                .context("run tar to extract update")?;
            if !status.success() {
                bail!("tar extraction failed with {status}");
            }
        }
        "zip" => {
            #[cfg(windows)]
            {
                let status = Command::new("powershell")
                    .args([
                        "-NoProfile",
                        "-NonInteractive",
                        "-Command",
                        &format!(
                            "Expand-Archive -Path '{}' -DestinationPath '{}' -Force",
                            archive_path.display().to_string().replace('\'', "''"),
                            payload_dir.display().to_string().replace('\'', "''"),
                        ),
                    ])
                    .status()
                    .context("run PowerShell Expand-Archive")?;
                if !status.success() {
                    bail!("Expand-Archive failed with {status}");
                }
            }
            #[cfg(not(windows))]
            {
                let status = Command::new("unzip")
                    .arg("-oq")
                    .arg(&archive_path)
                    .arg("-d")
                    .arg(&payload_dir)
                    .status()
                    .context("run unzip to extract update")?;
                if !status.success() {
                    bail!("unzip failed with {status}");
                }
            }
        }
        "macos-dmg" => {
            extract_macos_dmg(&archive_path, &payload_dir)?;
        }
        other => bail!("unsupported asset kind '{other}'"),
    }

    // Remove raw archive once extracted to keep disk usage small
    let _ = std::fs::remove_file(&archive_path);

    // Pre-swap self-check: verify staged CLI binary executes and reports the expected version!
    let cli_name = format!("tavle{}", std::env::consts::EXE_SUFFIX);
    let staged_cli = find_binary_in_dir(&payload_dir, &cli_name).ok_or_else(|| {
        anyhow::anyhow!(
            "staged update missing {cli_name} in {}",
            payload_dir.display()
        )
    })?;
    let check_out = Command::new(&staged_cli)
        .arg("--version")
        .output()
        .with_context(|| format!("self-check {}", staged_cli.display()))?;
    if !check_out.status.success() {
        bail!("staged binary self-check failed ({})", check_out.status);
    }
    let ver_stdout = String::from_utf8_lossy(&check_out.stdout);
    if !ver_stdout.contains(&manifest.version) {
        bail!(
            "staged binary version mismatch: expected '{}', got '{}'",
            manifest.version,
            ver_stdout.trim()
        );
    }

    let staged = StagedUpdate {
        version: manifest.version.clone(),
        tag: manifest.tag.clone(),
        channel: manifest.channel.clone(),
        asset_key: asset_key.to_string(),
        sha256: actual_sha256,
        staged_root: payload_dir,
        layout,
        staged_at: chrono::Utc::now().to_rfc3339(),
    };
    staged.save(&cfg.staged_meta_path())?;
    Ok(staged)
}

fn extract_macos_dmg(dmg_path: &Path, payload_dir: &Path) -> Result<()> {
    let mount_dir = payload_dir.join(".dmg-mount");
    std::fs::create_dir_all(&mount_dir)?;
    let attach = Command::new("hdiutil")
        .arg("attach")
        .arg(dmg_path)
        .arg("-mountpoint")
        .arg(&mount_dir)
        .args(["-nobrowse", "-quiet"])
        .status()
        .context("mount macOS DMG")?;
    if !attach.success() {
        bail!("hdiutil attach failed with {attach}");
    }

    let copy_res = (|| -> Result<()> {
        let src_app = swap::staged_bundle(&mount_dir);
        let dst_app = payload_dir.join("Tavle.app");
        let status = Command::new("ditto")
            .arg(&src_app)
            .arg(&dst_app)
            .status()
            .context("ditto Tavle.app from DMG")?;
        if !status.success() {
            bail!("ditto from DMG failed with {status}");
        }
        let _ = Command::new("xattr")
            .args(["-dr", "com.apple.quarantine"])
            .arg(&dst_app)
            .status();
        Ok(())
    })();

    let _ = Command::new("hdiutil")
        .arg("detach")
        .arg(&mount_dir)
        .arg("-quiet")
        .status();
    let _ = std::fs::remove_dir_all(&mount_dir);
    copy_res
}

/// Check and stage an update quietly in the background (returns `Ok(Some(staged))` if ready).
pub async fn check_and_stage_background(
    cfg: &UpdateConfig,
    current_exe: &Path,
) -> Result<Option<StagedUpdate>> {
    if auto_update_disabled() {
        return Ok(None);
    }
    let check = check_for_update(cfg).await?;
    if !check.update_available {
        return Ok(None);
    }
    let staged = stage_update(cfg, &check.manifest, current_exe).await?;
    Ok(Some(staged))
}

/// Return an already-staged update if its version is strictly newer than `current_version`.
pub fn load_ready_staged_update(cfg: &UpdateConfig) -> Option<StagedUpdate> {
    let staged = StagedUpdate::load(&cfg.staged_meta_path())?;
    match is_newer_version(&cfg.current_version, &staged.version) {
        Ok(true) => Some(staged),
        _ => None,
    }
}

/// Apply a staged update atomically, clearing `staged.json` and recording `last_applied_version`.
pub fn apply_ready_staged_update(
    cfg: &UpdateConfig,
    staged: &StagedUpdate,
) -> Result<ApplyOutcome> {
    let outcome = apply_staged_payload(&staged.staged_root, &staged.version, &staged.layout)?;
    let _ = std::fs::remove_file(cfg.staged_meta_path());
    if let Some(parent) = staged.staged_root.parent() {
        let _ = std::fs::remove_dir_all(parent);
    }
    let mut state = UpdaterState::load(&cfg.state_path());
    state.last_applied_version = Some(staged.version.clone());
    let _ = state.save(&cfg.state_path());
    Ok(outcome)
}

/// Call once at startup after a binary boots cleanly: cleans up stale `.old`/`.prev` backups
/// and removes any obsolete `staged.json` whose version is already <= `current_version`.
pub fn mark_boot_healthy(cfg: &UpdateConfig, current_exe: &Path) {
    cleanup_old_backups(current_exe);
    if let Some(staged) = StagedUpdate::load(&cfg.staged_meta_path())
        && matches!(
            is_newer_version(&cfg.current_version, &staged.version),
            Ok(false)
        )
    {
        let _ = std::fs::remove_file(cfg.staged_meta_path());
        if let Some(parent) = staged.staged_root.parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use tempfile::tempdir;

    #[test]
    fn ed25519_manifest_sign_verify_and_tamper_rejection() {
        let seed = [42u8; 32];
        let seed_hex = hex::encode(seed);
        let sk = ed25519_dalek::SigningKey::from_bytes(&seed);
        let pk_hex = hex::encode(sk.verifying_key().to_bytes());

        let manifest = ReleaseManifest {
            version: "0.2.0".into(),
            tag: "v0.2.0".into(),
            channel: "stable".into(),
            rollout_percent: 100,
            min_protocol_version: 1,
            published_at: "2026-12-29T00:00:00Z".into(),
            assets: BTreeMap::new(),
        };
        let bytes = serde_json::to_vec_pretty(&manifest).unwrap();
        let sig = sign_manifest_bytes(&bytes, &seed_hex).unwrap();
        verify_manifest_signature(&bytes, &sig, &pk_hex).unwrap();

        // Any 1-byte tamper must fail verification
        let mut tampered = bytes.clone();
        tampered[5] ^= 0x01;
        assert!(verify_manifest_signature(&tampered, &sig, &pk_hex).is_err());

        // Wrong public key must fail
        let wrong_pk = hex::encode([7u8; 32]);
        assert!(verify_manifest_signature(&bytes, &sig, &wrong_pk).is_err());
    }

    #[test]
    fn semver_ordering_and_rollout_bucketing() {
        assert!(is_newer_version("0.1.1", "0.1.2").unwrap());
        assert!(is_newer_version("0.1.1", "0.2.0").unwrap());
        assert!(is_newer_version("0.1.2-rc.1", "0.1.2").unwrap());
        assert!(!is_newer_version("0.1.2", "0.1.2").unwrap());
        assert!(!is_newer_version("0.2.0", "0.1.9").unwrap());

        assert!(!is_eligible_for_rollout("node-a", "0.2.0", 0));
        assert!(is_eligible_for_rollout("node-a", "0.2.0", 100));
        let b = rollout_bucket("node-a", "0.2.0");
        assert!(b < 100);
        assert!(!is_eligible_for_rollout("node-a", "0.2.0", b));
        assert!(is_eligible_for_rollout("node-a", "0.2.0", b + 1));
    }

    #[test]
    fn atomic_bin_dir_swap_and_backup_cleanup() {
        let dir = tempdir().unwrap();
        let bin_dir = dir.path().join("bin");
        let staged_root = dir.path().join("staged");
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::create_dir_all(&staged_root).unwrap();

        let suffix = std::env::consts::EXE_SUFFIX;
        let cli_name = format!("tavle{suffix}");
        let ui_name = format!("tavle-ui{suffix}");

        let alias = format!("atlify-board{suffix}");
        std::fs::write(bin_dir.join(&alias), b"old-alias").unwrap();
        std::fs::write(staged_root.join(&alias), b"new-alias").unwrap();
        std::fs::write(bin_dir.join(&cli_name), b"old-cli-v0.1.1").unwrap();
        std::fs::write(bin_dir.join(&ui_name), b"old-ui-v0.1.1").unwrap();
        std::fs::write(staged_root.join(&cli_name), b"new-cli-v0.1.2").unwrap();
        std::fs::write(staged_root.join(&ui_name), b"new-ui-v0.1.2").unwrap();

        let layout = InstallLayout::BinDir {
            bin_dir: bin_dir.clone(),
        };
        let outcome = apply_staged_payload(&staged_root, "0.1.2", &layout).unwrap();
        assert_eq!(outcome.replaced_paths.len(), 3);
        assert_eq!(
            std::fs::read(bin_dir.join(&cli_name)).unwrap(),
            b"new-cli-v0.1.2"
        );
        assert_eq!(
            std::fs::read(bin_dir.join(&ui_name)).unwrap(),
            b"new-ui-v0.1.2"
        );
        assert_eq!(std::fs::read(bin_dir.join(&alias)).unwrap(), b"new-alias");
        assert!(bin_dir.join(format!("{cli_name}.old")).exists());

        cleanup_old_backups(&bin_dir.join(&cli_name));
        assert!(!bin_dir.join(format!("{cli_name}.old")).exists());
        assert!(!bin_dir.join(format!("{ui_name}.old")).exists());

        // Canonical relaunch path must target the newly swapped live binary, never `.old` or ` (deleted)`
        assert_eq!(outcome.layout.binary_path("tavle"), bin_dir.join(&cli_name));
        assert_eq!(
            outcome.layout.binary_path("tavle-ui"),
            bin_dir.join(&ui_name)
        );
    }

    #[test]
    fn sanitize_exe_path_and_layout_binary_path_handle_linux_deleted_suffix() {
        let deleted = PathBuf::from("/opt/atlify/bin/tavle.old (deleted)");
        assert_eq!(
            sanitize_exe_path(&deleted),
            PathBuf::from("/opt/atlify/bin/tavle")
        );
        let deleted_plain = PathBuf::from("/opt/atlify/bin/tavle (deleted)");
        assert_eq!(
            sanitize_exe_path(&deleted_plain),
            PathBuf::from("/opt/atlify/bin/tavle")
        );

        let bundle = InstallLayout::MacOsAppBundle {
            app_dir: PathBuf::from("/Applications/Tavle.app"),
        };
        assert_eq!(
            bundle.binary_path("tavle"),
            PathBuf::from(format!(
                "/Applications/Tavle.app/Contents/MacOS/tavle{}",
                std::env::consts::EXE_SUFFIX
            ))
        );
    }
}
