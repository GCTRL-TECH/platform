#[derive(Clone)]
pub struct Config {
    pub license_jwt_path:   String,
    /// The license server's public key, resolved on demand (see `pubkey.rs`).
    /// Absent at start is a reportable state, not a reason to exit.
    pub public_key:         std::sync::Arc<crate::pubkey::PublicKey>,
    pub api_url:            String,
    pub port:               u16,
    /// Where the verified ER tuning profile is cached + served from (/tuning).
    pub tuning_profile_path: String,
    /// File-backed current instance RELEASE version (decoupled from the image build).
    pub version_path: String,
    /// Marker for the version the cloud has already acknowledged. The heartbeat
    /// only re-sends `instance_version` when `version_path` differs from this, so
    /// steady-state heartbeats carry nothing — we signal a version only when it
    /// actually changes (fresh install / after an update).
    pub reported_version_path: String,
    /// Shared secret gating `/recreate` (and mirroring the same trust boundary
    /// api-rs already applies to kex/fuse's `/search`). Empty = grace mode (no
    /// check) — matches the existing INTERNAL_API_SECRET pattern everywhere else.
    pub internal_api_secret: String,
    /// Persistent per-instance identity file (in the RW config volume). The
    /// activation fingerprint is derived from this UUID, NOT from ephemeral
    /// container properties (veth MAC / sysinfo disk), so it survives container
    /// recreates and image updates instead of silently invalidating the license.
    pub instance_id_path: String,
    /// The activation license key, persisted here on `/activate` so the agent can
    /// self-re-attest (rebind to this instance id) without operator intervention.
    pub license_key_path: String,
}

impl Config {
    pub fn from_env() -> Self {
        let api_url = std::env::var("GCTRL_API_URL")
            .unwrap_or_else(|_| "https://api.gctrl.tech".into());
        let non_empty = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());

        Self {
            license_jwt_path: std::env::var("GCTRL_LICENSE_JWT_PATH")
                .unwrap_or_else(|_| "/app/config/license.jwt".into()),
            public_key: std::sync::Arc::new(crate::pubkey::PublicKey::new(
                non_empty("GCTRL_LICENSE_PUBLIC_KEY_FILE"),
                non_empty("GCTRL_LICENSE_PUBLIC_KEY"),
                api_url.clone(),
            )),
            api_url,
            port: std::env::var("PORT").ok()
                .and_then(|p| p.parse().ok())
                .unwrap_or(7070),
            tuning_profile_path: std::env::var("GCTRL_TUNING_PROFILE_PATH")
                .unwrap_or_else(|_| "/app/config/tuning.json".into()),
            version_path: std::env::var("GCTRL_VERSION_PATH")
                .unwrap_or_else(|_| "/app/config/current_version".into()),
            reported_version_path: std::env::var("GCTRL_REPORTED_VERSION_PATH")
                .unwrap_or_else(|_| "/app/config/reported_version".into()),
            internal_api_secret: std::env::var("INTERNAL_API_SECRET").unwrap_or_default(),
            instance_id_path: std::env::var("GCTRL_INSTANCE_ID_PATH")
                .unwrap_or_else(|_| "/app/config/instance_id".into()),
            license_key_path: std::env::var("GCTRL_LICENSE_KEY_PATH")
                .unwrap_or_else(|_| "/app/config/license.key".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A fresh device has neither GCTRL_LICENSE_PUBLIC_KEY nor a key file yet. The
    // agent must still come up (and report why it cannot enforce a license), not
    // exit before it listens: an exited agent turns the container unhealthy and
    // nothing that waits for it starts.
    #[test]
    fn from_env_does_not_panic_without_a_key() {
        if std::env::var("GCTRL_LICENSE_PUBLIC_KEY").is_ok()
            || std::env::var("GCTRL_LICENSE_PUBLIC_KEY_FILE").is_ok()
        {
            return; // a developer shell with a key set proves nothing here
        }
        let _ = Config::from_env();
    }
}
