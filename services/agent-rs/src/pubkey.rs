//! The license server's RS256 public key: the one thing the agent needs to verify
//! a license JWT or a tuning profile.
//!
//! It used to be read once in `Config::from_env`, with a panic when it was absent.
//! On a device where the installer never wrote the key file (2026-12-02, a fresh
//! Mac) the agent exited before it listened on its port, the container went
//! unhealthy, and nothing that waits for the agent started.
//!
//! The key is now resolved on demand and a miss is never fatal:
//!   1. the key file (`GCTRL_LICENSE_PUBLIC_KEY_FILE`),
//!   2. the inline value (`GCTRL_LICENSE_PUBLIC_KEY`),
//!   3. the license server itself (`GET {api_url}/v1/public-key`) - the same request
//!      the installer makes, so the trust anchor is the same. A key fetched this way
//!      is written to the key file when that file does not exist yet, so the next
//!      start needs no network.
//! A resolved key is kept for the process lifetime; a miss is retried on the next call.

use std::time::Duration;

use jsonwebtoken::DecodingKey;
use tokio::sync::OnceCell;

pub struct PublicKey {
    file:     Option<String>,
    inline:   Option<String>,
    api_url:  String,
    resolved: OnceCell<String>,
}

fn is_rsa_public_key(pem: &str) -> bool {
    DecodingKey::from_rsa_pem(pem.as_bytes()).is_ok()
}

impl PublicKey {
    pub fn new(file: Option<String>, inline: Option<String>, api_url: String) -> Self {
        Self { file, inline, api_url, resolved: OnceCell::new() }
    }

    /// The key as PEM, or `None` while it cannot be resolved.
    pub async fn get(&self) -> Option<String> {
        self.resolved.get_or_try_init(|| self.resolve()).await.ok().cloned()
    }

    async fn resolve(&self) -> Result<String, ()> {
        if let Some(path) = &self.file {
            match tokio::fs::read_to_string(path).await {
                Ok(pem) if is_rsa_public_key(&pem) => return Ok(pem),
                Ok(_) => tracing::warn!("License public key at {path} is not an RSA public key in PEM form"),
                Err(e) => tracing::warn!("License public key not readable at {path}: {e}"),
            }
        }
        if let Some(pem) = &self.inline {
            if is_rsa_public_key(pem) {
                return Ok(pem.clone());
            }
            tracing::warn!("GCTRL_LICENSE_PUBLIC_KEY is not an RSA public key in PEM form");
        }

        let url = format!("{}/v1/public-key", self.api_url.trim_end_matches('/'));
        let pem = match fetch(&url).await {
            Ok(pem) => pem,
            Err(e) => {
                tracing::warn!("License public key not available from {url}: {e}");
                return Err(());
            }
        };
        tracing::info!("License public key loaded from {url}");

        // Keep it for the next start, but never replace a file that is already there.
        // Written beside the target and renamed, so a crash never leaves half a key.
        if let Some(path) = &self.file {
            if tokio::fs::metadata(path).await.is_err() {
                let tmp = format!("{path}.tmp");
                let saved = match tokio::fs::write(&tmp, &pem).await {
                    Ok(()) => tokio::fs::rename(&tmp, path).await,
                    Err(e) => Err(e),
                };
                match saved {
                    Ok(()) => tracing::info!("License public key saved to {path}"),
                    Err(e) => tracing::warn!("License public key not saved to {path}: {e}"),
                }
            }
        }
        Ok(pem)
    }
}

async fn fetch(url: &str) -> Result<String, String> {
    // Short on purpose: this runs before the agent listens and inside /activate
    // (the api waits 5s for that answer). A server that cannot be reached must
    // cost seconds, not the whole budget.
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())?;
    let pem = client
        .get(url)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| e.to_string())?
        .text()
        .await
        .map_err(|e| e.to_string())?;
    if is_rsa_public_key(&pem) {
        Ok(pem)
    } else {
        Err("the response is not an RSA public key in PEM form".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A throwaway 2048-bit key, generated for these tests only.
    const TEST_PEM: &str = "-----BEGIN PUBLIC KEY-----
MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAqFXPq3XDOzqRN07URuXA
ZKuy0KeeZao0poIDAi/K/q3bkppyq8tRqhR+s4URMHRy2aeo8Wt/w+RPrkxh8HeI
s9Juv0e4BQsCrtumtjQqtJm5NVCoFPzFOfkzsqRlX3lGsEjXWpRTK/Em2dN/Lrff
oPwEkBcxynlnCALfqtO/rBRENi/qALoTlT4v28iH1oVaN+/Kbzbxf4kRBMMzCIrf
xj6QSO/+dkqgkHcnp7djSIsJqNICl4TDcjDbbjFmXRDUi2zhyEAWN+tQv3yx6QGt
Y2Mw2Kwi7Fq1T9af87dQ3ZXUsskSuhFz3KKfsK4noRFSXKhnQ/my4JzP3cJR9TAP
aQIDAQAB
-----END PUBLIC KEY-----
";

    /// Nothing listens on port 1, so the connection is refused at once.
    const UNREACHABLE: &str = "http://127.0.0.1:1";

    async fn temp_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("gctrl-pubkey-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        dir
    }

    fn path_str(p: &std::path::Path) -> String {
        p.to_string_lossy().into_owned()
    }

    /// A stand-in license server that answers `/v1/public-key` with `body`.
    async fn serve(body: &'static str) -> String {
        let app = axum::Router::new().route("/v1/public-key", axum::routing::get(move || async move { body }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn reads_the_key_file() {
        let file = temp_dir().await.join("license.pub");
        tokio::fs::write(&file, TEST_PEM).await.unwrap();
        let key = PublicKey::new(Some(path_str(&file)), None, UNREACHABLE.into());
        assert_eq!(key.get().await.as_deref(), Some(TEST_PEM));
    }

    #[tokio::test]
    async fn falls_back_to_the_inline_value_when_the_file_is_missing() {
        let file = temp_dir().await.join("license.pub");
        let key = PublicKey::new(Some(path_str(&file)), Some(TEST_PEM.into()), UNREACHABLE.into());
        assert_eq!(key.get().await.as_deref(), Some(TEST_PEM));
    }

    #[tokio::test]
    async fn a_missing_key_is_none_and_heals_once_the_file_appears() {
        let file = temp_dir().await.join("license.pub");
        let key = PublicKey::new(Some(path_str(&file)), None, UNREACHABLE.into());
        assert_eq!(key.get().await, None, "no file, no inline value, no server: no key, and no panic");

        tokio::fs::write(&file, TEST_PEM).await.unwrap();
        assert_eq!(key.get().await.as_deref(), Some(TEST_PEM), "a miss must not be remembered");
    }

    #[tokio::test]
    async fn fetches_from_the_license_server_and_saves_the_key() {
        let file = temp_dir().await.join("license.pub");
        let key = PublicKey::new(Some(path_str(&file)), None, serve(TEST_PEM).await);
        assert_eq!(key.get().await.as_deref(), Some(TEST_PEM));
        assert_eq!(tokio::fs::read_to_string(&file).await.unwrap(), TEST_PEM, "saved for the next start");
    }

    #[tokio::test]
    async fn rejects_a_server_answer_that_is_not_a_key() {
        let file = temp_dir().await.join("license.pub");
        let key = PublicKey::new(Some(path_str(&file)), None, serve("<html>502 Bad Gateway</html>").await);
        assert_eq!(key.get().await, None);
        assert!(tokio::fs::metadata(&file).await.is_err(), "nothing may be saved");
    }

    #[tokio::test]
    async fn an_unusable_key_file_is_bypassed_but_never_overwritten() {
        let file = temp_dir().await.join("license.pub");
        tokio::fs::write(&file, "not a key").await.unwrap();
        let key = PublicKey::new(Some(path_str(&file)), None, serve(TEST_PEM).await);
        assert_eq!(key.get().await.as_deref(), Some(TEST_PEM));
        assert_eq!(tokio::fs::read_to_string(&file).await.unwrap(), "not a key");
    }
}
