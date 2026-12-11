use anyhow::{Context, Result};
use axum_server::tls_rustls::RustlsConfig;
use std::fs;
use std::net::IpAddr;
use std::path::PathBuf;

fn cache_dir() -> Result<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA").context(
        "LOCALAPPDATA environment variable is not set; cannot locate TLS cache directory",
    )?;
    Ok(PathBuf::from(base).join("phone-mic"))
}

/// Loads a cached self-signed TLS config or generates a new one when missing or LAN IP changes.
pub async fn load_or_generate_tls(lan_ip: Option<IpAddr>) -> Result<RustlsConfig> {
    let dir = cache_dir()?;
    fs::create_dir_all(&dir).context("failed to create TLS cache directory")?;

    let cert_path = dir.join("cert.pem");
    let key_path = dir.join("key.pem");
    let ip_path = dir.join("ip.txt");

    let current_ip = lan_ip.map(|ip| ip.to_string()).unwrap_or_default();
    let cached_ip = fs::read_to_string(&ip_path).unwrap_or_default();

    let (cert_pem, key_pem) =
        if cert_path.exists() && key_path.exists() && cached_ip.trim() == current_ip {
            (
                fs::read_to_string(&cert_path).context("failed to read cached cert.pem")?,
                fs::read_to_string(&key_path).context("failed to read cached key.pem")?,
            )
        } else {
            let mut sans = vec!["localhost".to_string(), "127.0.0.1".to_string()];
            if !current_ip.is_empty() {
                sans.push(current_ip.clone());
            }
            let certified = rcgen::generate_simple_self_signed(sans)
                .context("failed to generate self-signed certificate")?;
            let cert_pem = certified.cert.pem();
            let key_pem = certified.key_pair.serialize_pem();

            fs::write(&cert_path, &cert_pem).context("failed to write cert.pem")?;
            fs::write(&key_path, &key_pem).context("failed to write key.pem")?;
            fs::write(&ip_path, &current_ip).context("failed to write ip.txt")?;

            (cert_pem, key_pem)
        };

    RustlsConfig::from_pem(cert_pem.into_bytes(), key_pem.into_bytes())
        .await
        .context("failed to build rustls config from PEM")
}
