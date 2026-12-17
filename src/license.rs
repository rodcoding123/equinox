use anyhow::{Context, Result, anyhow};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Utc};
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::path::PathBuf;

use crate::config::EquinoxConfig;

/// Official Outfight Studio Ed25519 verifying key (32 bytes, base64url no-pad).
pub const OFFICIAL_PUBLIC_KEY_B64URL: &str = "i4ow4R3Q188rskUhCG8jp5FYMmrABRgbgFvXHySWJvQ";
/// First 16 hex chars of SHA-256(raw 32-byte official Ed25519 verifying key).
pub const OFFICIAL_PUBLIC_KEY_SHA256_PREFIX: &str = "844033d16afb817b";
pub const LICENSE_PREFIX: &str = "EQX1";
const MAX_LICENSE_KEY_BYTES: usize = 4096;
const MIN_ISSUED_AT_UNIX: i64 = 1_700_000_000; // 2023-11-14
const MAX_UPDATE_WINDOW_SECS: i64 = 86_400 * 366 * 10; // 10 years

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LicensePayload {
    pub v: u8,
    pub id: String,
    /// "individual" | "company"
    pub tier: String,
    pub seats: u32,
    pub email: String,
    /// Unix timestamp (seconds)
    pub issued_at: i64,
    /// Unix timestamp (seconds) marking end of signed-updates window (perpetual fallback applies forever after)
    pub updates_until: i64,
    /// Required explicit issuer mode: "live" | "test" (never defaults to live)
    pub mode: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum LicenseStanding {
    /// No commercial key file present: MIT source / personal non-commercial free mode (100% features unlocked).
    CommunityFree,
    /// Valid signed commercial binary license (mode == "live") inside active update window.
    ActiveUpdates,
    /// Valid signed commercial binary license (mode == "live") past update window: perpetual fallback!
    PerpetualFallback,
    /// Valid cryptographically signed Stripe Sandbox / Test Mode key (never granted production standing).
    SandboxTest,
    /// A license key file exists on disk, but could not be read or failed cryptographic/schema verification.
    InvalidKey,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LicenseStatus {
    pub standing: LicenseStanding,
    pub payload: Option<LicensePayload>,
    pub key_path: PathBuf,
    pub pubkey_sha256_prefix: String,
    pub message: String,
}

pub fn license_path() -> PathBuf {
    EquinoxConfig::home_dir().join("license.key")
}

fn official_verifying_key() -> Result<VerifyingKey> {
    parse_verifying_key(OFFICIAL_PUBLIC_KEY_B64URL)
}

fn parse_verifying_key(raw_b64: &str) -> Result<VerifyingKey> {
    let bytes = URL_SAFE_NO_PAD
        .decode(raw_b64.trim())
        .context("Invalid base64url public verifying key")?;
    let arr: [u8; 32] = bytes
        .try_into()
        .map_err(|_| anyhow!("Ed25519 verifying key must be exactly 32 bytes"))?;
    VerifyingKey::from_bytes(&arr).context("Invalid Ed25519 verifying key bytes")
}

/// Offline cryptographic verification of an `EQX1.<payload_b64url>.<sig_b64url>` license key
/// pinned strictly to the compiled-in official Ed25519 verifying key (zero env override in prod).
pub fn verify_license_key(raw_key: &str) -> Result<LicensePayload> {
    let key = official_verifying_key()?;
    verify_license_key_with(raw_key, &key)
}

fn verify_license_key_with(raw_key: &str, verifying_key: &VerifyingKey) -> Result<LicensePayload> {
    let trimmed = raw_key.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_LICENSE_KEY_BYTES {
        return Err(anyhow!(
            "License key size out of bounds (1..={MAX_LICENSE_KEY_BYTES} bytes)"
        ));
    }

    let parts: Vec<&str> = trimmed.split('.').collect();
    if parts.len() != 3 || parts[0] != LICENSE_PREFIX {
        return Err(anyhow!(
            "Invalid license key format (expected '{LICENSE_PREFIX}.<payload>.<signature>')"
        ));
    }

    let payload_b64 = parts[1];
    let sig_b64 = parts[2];

    let sig_bytes = URL_SAFE_NO_PAD
        .decode(sig_b64)
        .context("Invalid base64url signature in license key")?;
    let sig_arr: [u8; 64] = sig_bytes
        .try_into()
        .map_err(|_| anyhow!("Ed25519 signature must be 64 bytes"))?;
    let signature = Signature::from_bytes(&sig_arr);

    let signing_input = format!("{LICENSE_PREFIX}.{payload_b64}");
    verifying_key
        .verify_strict(signing_input.as_bytes(), &signature)
        .map_err(|_| anyhow!("License signature verification failed (tampered key or wrong issuer)"))?;

    let payload_bytes = URL_SAFE_NO_PAD
        .decode(payload_b64)
        .context("Invalid base64url payload in license key")?;
    let payload: LicensePayload = serde_json::from_slice(&payload_bytes)
        .context("Malformed JSON inside verified license payload")?;

    validate_payload(&payload)?;
    Ok(payload)
}

fn validate_payload(payload: &LicensePayload) -> Result<()> {
    if payload.v != 1 {
        return Err(anyhow!("Unsupported license schema version v{}", payload.v));
    }
    if payload.id.trim().is_empty() || payload.id.len() > 128 {
        return Err(anyhow!("License id must be 1..=128 characters"));
    }
    if payload.email.trim().is_empty()
        || payload.email.len() > 320
        || !payload.email.contains('@')
    {
        return Err(anyhow!("License email must be a valid non-empty address (<=320 chars)"));
    }
    match payload.tier.as_str() {
        "individual" => {
            if payload.seats != 1 {
                return Err(anyhow!("Individual license must have exactly 1 seat"));
            }
        }
        "company" => {
            if payload.seats == 0 || payload.seats > 10_000 {
                return Err(anyhow!("Company license seats must be between 1 and 10,000"));
            }
        }
        other => return Err(anyhow!("Unknown commercial license tier '{other}'")),
    }
    if payload.mode != "live" && payload.mode != "test" {
        return Err(anyhow!(
            "Invalid license mode '{}' (expected 'live' or 'test')",
            payload.mode
        ));
    }
    if payload.issued_at < MIN_ISSUED_AT_UNIX {
        return Err(anyhow!("License issued_at timestamp is out of valid range"));
    }
    if payload.updates_until <= payload.issued_at {
        return Err(anyhow!("License updates_until must be strictly after issued_at"));
    }
    if payload.updates_until - payload.issued_at > MAX_UPDATE_WINDOW_SECS {
        return Err(anyhow!("License update window exceeds maximum allowed span"));
    }
    Ok(())
}

fn format_unix_date(ts: i64) -> String {
    DateTime::<Utc>::from_timestamp(ts, 0)
        .map(|d| d.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| ts.to_string())
}

pub fn evaluate_payload(payload: LicensePayload, now_unix: i64) -> LicenseStatus {
    let key_path = license_path();
    let fp = OFFICIAL_PUBLIC_KEY_SHA256_PREFIX.to_string();
    let until_str = format_unix_date(payload.updates_until);
    let tier_label = match payload.tier.as_str() {
        "company" => format!("Company ({} seat(s))", payload.seats),
        _ => "Individual Pro".to_string(),
    };

    if payload.mode == "test" {
        return LicenseStatus {
            standing: LicenseStanding::SandboxTest,
            payload: Some(payload),
            key_path,
            pubkey_sha256_prefix: fp,
            message: format!(
                "{tier_label} [Stripe Sandbox / Test Key] — Cryptographically valid test key (updates_until {until_str}); not a production commercial license."
            ),
        };
    }

    if now_unix <= payload.updates_until {
        LicenseStatus {
            standing: LicenseStanding::ActiveUpdates,
            payload: Some(payload),
            key_path,
            pubkey_sha256_prefix: fp,
            message: format!(
                "{tier_label} — Active updates through {until_str} (perpetual fallback for releases published <= {until_str})."
            ),
        }
    } else {
        LicenseStatus {
            standing: LicenseStanding::PerpetualFallback,
            payload: Some(payload),
            key_path,
            pubkey_sha256_prefix: fp,
            message: format!(
                "{tier_label} — Perpetual fallback active for releases published <= {until_str}. Renew for newer official builds."
            ),
        }
    }
}

pub fn current_status() -> LicenseStatus {
    let path = license_path();
    let fp = OFFICIAL_PUBLIC_KEY_SHA256_PREFIX.to_string();
    match std::fs::read_to_string(&path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => LicenseStatus {
            standing: LicenseStanding::CommunityFree,
            payload: None,
            key_path: path,
            pubkey_sha256_prefix: fp,
            message: "Community / Personal (MIT source & free personal binary — 100% features unlocked). Commercial binaries: https://equinox.outfight.studio/#pricing".to_string(),
        },
        Err(err) => LicenseStatus {
            standing: LicenseStanding::InvalidKey,
            payload: None,
            key_path: path,
            pubkey_sha256_prefix: fp,
            message: format!("Unable to read saved license key ({err})."),
        },
        Ok(raw) => match verify_license_key(&raw) {
            Ok(payload) => evaluate_payload(payload, Utc::now().timestamp()),
            Err(err) => LicenseStatus {
                standing: LicenseStanding::InvalidKey,
                payload: None,
                key_path: path,
                pubkey_sha256_prefix: fp,
                message: format!("Saved license key failed verification ({err})."),
            },
        },
    }
}

/// Reads a license key securely from `--file`, `--stdin`, or `EQUINOX_LICENSE_KEY` (avoiding argv leaks).
pub fn read_key_input(file: Option<&str>, from_stdin: bool) -> Result<String> {
    if let Some(p) = file {
        let raw = std::fs::read_to_string(p)
            .with_context(|| format!("Failed to read license key from {p}"))?;
        return Ok(raw);
    }
    if from_stdin {
        let mut buf = String::new();
        std::io::stdin()
            .take((MAX_LICENSE_KEY_BYTES + 64) as u64)
            .read_to_string(&mut buf)
            .context("Failed to read license key from stdin")?;
        return Ok(buf);
    }
    if let Ok(env_val) = std::env::var("EQUINOX_LICENSE_KEY") {
        if !env_val.trim().is_empty() {
            return Ok(env_val);
        }
    }
    Err(anyhow!(
        "Provide a license key via stdin (`echo \"$KEY\" | equinox license activate --stdin`), `--file <path>`, or `EQUINOX_LICENSE_KEY`."
    ))
}

/// Writes the verified license key privately and atomically, refusing symlinks.
fn write_license_file_private(path: &PathBuf, key_trimmed: &str) -> Result<()> {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(anyhow!(
                "Refusing to overwrite symlink at {}",
                path.display()
            ));
        }
    }

    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("Invalid license path {}", path.display()))?;
    std::fs::create_dir_all(parent)?;

    let tmp_path = parent.join(format!(".license.key.tmp.{}", uuid::Uuid::new_v4().simple()));
    let content = format!("{key_trimmed}\n");

    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp_path)
            .with_context(|| format!("Failed to create temp license file {}", tmp_path.display()))?;
        f.write_all(content.as_bytes())?;
        f.sync_all()?;
    }

    #[cfg(not(unix))]
    {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .with_context(|| format!("Failed to create temp license file {}", tmp_path.display()))?;
        f.write_all(content.as_bytes())?;
        f.sync_all()?;
    }

    if let Err(err) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err).with_context(|| format!("Failed to atomically persist {}", path.display()));
    }

    Ok(())
}

pub fn activate_license_key(raw_key: &str) -> Result<LicenseStatus> {
    let payload = verify_license_key(raw_key)?;
    let path = license_path();
    write_license_file_private(&path, raw_key.trim())?;
    Ok(evaluate_payload(payload, Utc::now().timestamp()))
}

pub fn clear_license_key() -> Result<bool> {
    let path = license_path();
    if let Ok(meta) = std::fs::symlink_metadata(&path) {
        if meta.file_type().is_symlink() {
            return Err(anyhow!("Refusing to remove symlink at {}", path.display()));
        }
        std::fs::remove_file(&path)?;
        Ok(true)
    } else {
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    fn sign_test_payload(payload: &LicensePayload) -> (String, VerifyingKey) {
        let secret = [42u8; 32];
        let signing = SigningKey::from_bytes(&secret);
        let payload_json = serde_json::to_vec(payload).unwrap();
        let payload_b64 = URL_SAFE_NO_PAD.encode(payload_json);
        let signing_input = format!("{LICENSE_PREFIX}.{payload_b64}");
        let sig = signing.sign(signing_input.as_bytes());
        let sig_b64 = URL_SAFE_NO_PAD.encode(sig.to_bytes());
        (
            format!("{LICENSE_PREFIX}.{payload_b64}.{sig_b64}"),
            signing.verifying_key(),
        )
    }

    #[test]
    fn verifies_valid_live_and_sandbox_offline_ed25519_keys() {
        let live_payload = LicensePayload {
            v: 1,
            id: "lic_live_001".into(),
            tier: "individual".into(),
            seats: 1,
            email: "dev@example.com".into(),
            issued_at: 1_797_000_000,
            updates_until: 1_828_536_000,
            mode: "live".into(),
        };
        let (key, vk) = sign_test_payload(&live_payload);
        let verified = verify_license_key_with(&key, &vk).expect("valid live key");
        assert_eq!(verified, live_payload);

        let active = evaluate_payload(verified.clone(), 1_800_000_000);
        assert_eq!(active.standing, LicenseStanding::ActiveUpdates);

        let fallback = evaluate_payload(verified, 1_900_000_000);
        assert_eq!(fallback.standing, LicenseStanding::PerpetualFallback);
        assert!(fallback.message.contains("Perpetual fallback"));

        // Sandbox/test keys NEVER receive production ActiveUpdates standing
        let mut test_payload = live_payload;
        test_payload.mode = "test".into();
        let (test_key, vk2) = sign_test_payload(&test_payload);
        let verified_test = verify_license_key_with(&test_key, &vk2).expect("valid sandbox key");
        let st = evaluate_payload(verified_test, 1_800_000_000);
        assert_eq!(st.standing, LicenseStanding::SandboxTest);
    }

    #[test]
    fn rejects_tampered_wrong_issuer_and_invalid_semantics() {
        let valid = LicensePayload {
            v: 1,
            id: "lic_test_002".into(),
            tier: "company".into(),
            seats: 5,
            email: "ops@acme.dev".into(),
            issued_at: 1_797_000_000,
            updates_until: 1_828_536_000,
            mode: "live".into(),
        };
        let (key, vk) = sign_test_payload(&valid);
        let mut parts: Vec<String> = key.split('.').map(String::from).collect();
        let mut chars: Vec<char> = parts[1].chars().collect();
        chars[4] = if chars[4] == 'A' { 'B' } else { 'A' };
        parts[1] = chars.into_iter().collect();
        let tampered = parts.join(".");

        assert!(verify_license_key_with(&tampered, &vk).is_err());
        // Production verify_license_key strictly pins OFFICIAL_PUBLIC_KEY_B64URL
        assert!(verify_license_key(&key).is_err());

        // Individual tier cannot have >1 seat
        let bad_seats = LicensePayload {
            tier: "individual".into(),
            seats: 3,
            ..valid.clone()
        };
        let (bad_key, vk_bad) = sign_test_payload(&bad_seats);
        assert!(verify_license_key_with(&bad_key, &vk_bad).is_err());

        // Unknown mode rejected
        let bad_mode = LicensePayload {
            mode: "staging".into(),
            ..valid.clone()
        };
        let (bad_mode_key, vk_bm) = sign_test_payload(&bad_mode);
        assert!(verify_license_key_with(&bad_mode_key, &vk_bm).is_err());

        // updates_until <= issued_at rejected
        let bad_dates = LicensePayload {
            updates_until: valid.issued_at,
            ..valid
        };
        let (bad_dates_key, vk_bd) = sign_test_payload(&bad_dates);
        assert!(verify_license_key_with(&bad_dates_key, &vk_bd).is_err());
    }
}
