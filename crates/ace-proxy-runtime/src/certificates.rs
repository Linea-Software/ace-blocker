//! MITM root CA generation and OS / Firefox trust-store installation.

use std::path::Path;

use eyre::{Context, Result};
#[cfg(target_os = "linux")]
use tracing::debug;
use tracing::{info, warn};

// ---------------------------------------------------------------------------
// Certificate management (used by startup and the install-cert binary)
// ---------------------------------------------------------------------------

/// Ensure both Ace TLS certificates exist and are trusted before networking starts.
pub fn prepare_certificates<F>(cert_dir: &Path, secure_cert_dir: F) -> Result<()>
where
    F: FnOnce(&Path) -> Result<()>,
{
    install_certificate(cert_dir, secure_cert_dir).wrap_err("preparing MITM root certificate")?;
    Ok(())
}

/// Generate a root CA and install it into the system trust store.
///
/// Uses mitm-proxy's `CertAuthority` to generate and manage the root CA.
pub fn install_certificate<F>(cert_dir: &Path, secure_cert_dir: F) -> Result<()>
where
    F: FnOnce(&Path) -> Result<()>,
{
    if !cert_dir.exists() {
        std::fs::create_dir_all(cert_dir)?;
    }

    secure_cert_dir(cert_dir)?;

    let cert_path = cert_dir.join("mitm_ca.pem");
    let key_path = cert_dir.join("mitm_ca.key");

    info!("Ensuring MITM Root CA certificate is generated and trusted...");

    // mitm-proxy's CertAuthority::load_or_generate handles creation + persistence.
    mitm_proxy::CertAuthority::load_or_generate(&cert_path, &key_path)?;
    #[cfg(target_os = "linux")]
    mitm_proxy::CertAuthority::install_to_chromium_trust_store(&cert_path);
    install_cert_to_system_trust_store(&cert_path);

    info!("MITM Root CA certificate is ready.");

    Ok(())
}

#[cfg(target_os = "linux")]
const FIREFOX_POLICY_PATH: &str = "/etc/firefox/policies/policies.json";

// Service startup runs with UMask=0077. Only newly created public policy
// directories are made traversable; existing administrator permissions are
// never changed, and the engine's private certificate directory stays private.
#[cfg(target_os = "linux")]
pub(super) fn ensure_public_policy_directory(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    if path.is_dir() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        ensure_public_policy_directory(parent)?;
    }
    std::fs::create_dir(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
    Ok(())
}

#[cfg(target_os = "linux")]
pub(super) fn write_public_policy_file(path: &Path, contents: &[u8], mode: u32) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| eyre::eyre!("invalid policy file name"))?;
    let temporary_path =
        path.with_file_name(format!(".{file_name}.ace-{}.tmp", uuid::Uuid::new_v4()));
    // Exclusive creation prevents following a pre-existing temporary symlink.
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary_path)?;
    let result = (|| -> Result<()> {
        file.write_all(contents)?;
        file.set_permissions(std::fs::Permissions::from_mode(mode))?;
        std::fs::rename(&temporary_path, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary_path);
    }
    result
}

#[cfg(target_os = "linux")]
pub fn publish_firefox_certificate(policy_path: &Path, cert_path: &Path) -> Result<bool> {
    let parent = policy_path
        .parent()
        .ok_or_else(|| eyre::eyre!("Firefox policy path has no parent directory"))?;
    ensure_public_policy_directory(parent)?;
    // Firefox (including the Ubuntu snap) can read this public policy directory.
    // Never grant browsers access to the private CA directory or signing key.
    let public_cert = parent.join("ace-blocker-ca.crt");
    let certificate = std::fs::read(cert_path)?;
    write_public_policy_file(&public_cert, &certificate, 0o644)?;
    ensure_firefox_certificate_policy(policy_path, &public_cert)
}

#[cfg(target_os = "linux")]
pub fn ensure_firefox_certificate_policy(policy_path: &Path, cert_path: &Path) -> Result<bool> {
    if !cert_path.is_absolute() {
        return Err(eyre::eyre!(
            "Firefox certificate policy requires an absolute path: {}",
            cert_path.display()
        ));
    }

    let mut document = match std::fs::read_to_string(policy_path) {
        Ok(contents) => {
            serde_json::from_str::<serde_json::Value>(&contents).wrap_err_with(|| {
                format!("parsing existing Firefox policy {}", policy_path.display())
            })?
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            serde_json::json!({ "policies": {} })
        }
        Err(error) => {
            return Err(error)
                .wrap_err_with(|| format!("reading Firefox policy {}", policy_path.display()));
        }
    };

    let root = document
        .as_object_mut()
        .ok_or_else(|| eyre::eyre!("Firefox policy root must be a JSON object"))?;
    let policies = root
        .entry("policies")
        .or_insert_with(|| serde_json::json!({}))
        .as_object_mut()
        .ok_or_else(|| eyre::eyre!("Firefox policy 'policies' value must be a JSON object"))?;
    let certificates = policies
        .entry("Certificates")
        .or_insert_with(|| serde_json::json!({}))
        .as_object_mut()
        .ok_or_else(|| eyre::eyre!("Firefox 'Certificates' policy must be a JSON object"))?;
    let install = certificates
        .entry("Install")
        .or_insert_with(|| serde_json::json!([]))
        .as_array_mut()
        .ok_or_else(|| eyre::eyre!("Firefox 'Certificates.Install' policy must be an array"))?;

    let cert_path = cert_path
        .to_str()
        .ok_or_else(|| eyre::eyre!("certificate path is not valid UTF-8"))?;
    if install
        .iter()
        .any(|entry| entry.as_str() == Some(cert_path))
    {
        return Ok(false);
    }
    install.push(serde_json::Value::String(cert_path.to_owned()));

    let parent = policy_path
        .parent()
        .ok_or_else(|| eyre::eyre!("Firefox policy path has no parent directory"))?;
    ensure_public_policy_directory(parent)
        .wrap_err_with(|| format!("creating Firefox policy directory {}", parent.display()))?;

    use std::os::unix::fs::PermissionsExt;
    let mode = match std::fs::metadata(policy_path) {
        Ok(metadata) => metadata.permissions().mode() & 0o777,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0o644,
        Err(error) => return Err(error.into()),
    };
    let encoded = format!("{}\n", serde_json::to_string_pretty(&document)?);
    write_public_policy_file(policy_path, encoded.as_bytes(), mode)
        .wrap_err_with(|| format!("writing Firefox policy {}", policy_path.display()))?;

    Ok(true)
}

#[cfg(target_os = "linux")]
fn install_cert_to_firefox_trust_store(cert_path: &Path) {
    match publish_firefox_certificate(Path::new(FIREFOX_POLICY_PATH), cert_path) {
        Ok(true) => info!(
            "Firefox certificate policy updated for {}; restart Firefox to apply it",
            cert_path.display()
        ),
        Ok(false) => debug!(
            "Firefox certificate policy already contains {}",
            cert_path.display()
        ),
        Err(error) => warn!(
            "failed to install {} into Firefox enterprise certificate policy: {error:#}",
            cert_path.display()
        ),
    }
}

#[cfg(target_os = "linux")]
fn refresh_linux_trust_bundles() {
    match std::process::Command::new("update-ca-trust")
        .arg("extract")
        .output()
    {
        Ok(output) if output.status.success() => return,
        Ok(output) => warn!(
            "update-ca-trust extract failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => warn!("failed to run update-ca-trust: {error}"),
    }

    match std::process::Command::new("trust")
        .arg("extract-compat")
        .output()
    {
        Ok(output) if output.status.success() => {}
        Ok(output) => warn!(
            "p11-kit trust extract-compat failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ),
        Err(error) => debug!("p11-kit trust extract-compat unavailable: {error}"),
    }
}

#[cfg(target_os = "linux")]
fn install_linux_system_trust(cert_path: &Path) {
    match std::process::Command::new("trust")
        .args(["anchor", "--store"])
        .arg(cert_path)
        .output()
    {
        Ok(output) if output.status.success() => {
            refresh_linux_trust_bundles();
            info!("certificate installed via p11-kit trust");
            return;
        }
        Ok(output) => warn!(
            "p11-kit trust could not install the certificate: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => warn!("failed to run p11-kit trust: {error}"),
    }

    // Debian/Ubuntu (and friends) consume local anchors from this directory.
    const CA_DIR: &str = "/usr/local/share/ca-certificates";
    let stem = cert_path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("ace-engine-ca");
    let target = Path::new(CA_DIR).join(format!("{stem}.crt"));

    if let Err(error) = std::fs::create_dir_all(CA_DIR) {
        warn!("failed to create {CA_DIR}: {error}");
        return;
    }
    if let Err(error) = std::fs::read(cert_path)
        .map_err(eyre::Report::from)
        .and_then(|bytes| write_public_policy_file(&target, &bytes, 0o644))
    {
        warn!("failed to copy certificate into {CA_DIR}: {error} (run elevated?)");
        return;
    }

    match std::process::Command::new("update-ca-certificates").output() {
        Ok(output) if output.status.success() => {
            info!("certificate installed via update-ca-certificates");
        }
        Ok(output) => warn!(
            "update-ca-certificates failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ),
        Err(error) => warn!(
            "automatic Linux CA installation failed; neither p11-kit trust nor \
             update-ca-certificates succeeded: {error}"
        ),
    }
}

/// Install a PEM certificate into the OS trust store.
///
/// Best-effort on every platform: a failure is logged, never fatal — a
/// certificate the machine merely does not trust is preferable to the engine
/// refusing to start.
///
/// * **Windows** — `certutil -addstore -f Root` (unchanged).
/// * **Linux** — prefer p11-kit's system trust store (Arch/Fedora family),
///   falling back to `update-ca-certificates` (Debian family), and also register
///   the certificate through Firefox's enterprise `Certificates.Install` policy.
/// * **macOS** — `security add-trusted-cert` into the System keychain.
fn install_cert_to_system_trust_store(cert_path: &Path) {
    #[cfg(target_os = "windows")]
    {
        let output = std::process::Command::new("certutil")
            .args([
                "-addstore",
                "-f",
                "Root",
                cert_path.to_str().unwrap_or_default(),
            ])
            .output();
        match output {
            Ok(out) if out.status.success() => {
                info!("certificate installed to the machine Root store");
            }
            Ok(out) => {
                warn!(
                    "certutil failed to install the certificate: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
            Err(error) => warn!("failed to run certutil: {error}"),
        }
    }

    #[cfg(target_os = "linux")]
    {
        install_linux_system_trust(cert_path);
        install_cert_to_firefox_trust_store(cert_path);
    }

    #[cfg(target_os = "macos")]
    {
        let output = std::process::Command::new("security")
            .args([
                "add-trusted-cert",
                "-d",
                "-r",
                "trustRoot",
                "-k",
                "/Library/Keychains/System.keychain",
                cert_path.to_str().unwrap_or_default(),
            ])
            .output();
        match output {
            Ok(out) if out.status.success() => {
                info!("certificate installed to the System keychain");
            }
            Ok(out) => {
                warn!(
                    "security add-trusted-cert failed: {} (run elevated?)",
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
            Err(error) => warn!("failed to run security: {error}"),
        }
    }
}
