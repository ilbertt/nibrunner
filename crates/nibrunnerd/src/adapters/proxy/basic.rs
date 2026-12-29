use std::sync::{Arc, OnceLock};

use base64::{engine::general_purpose::STANDARD, Engine};
use hyper::{header::AUTHORIZATION, HeaderMap};
use protocol::BasicAccessPolicy;
use ring::{hmac, rand::SystemRandom};
use tokio::sync::Semaphore;

const MAX_USERNAME_BYTES: usize = 255;
const MAX_PASSWORD_BYTES: usize = 72;
const MAX_TOKEN_BYTES: usize = (MAX_USERNAME_BYTES + 1 + MAX_PASSWORD_BYTES).div_ceil(3) * 4;

#[derive(Debug, thiserror::Error)]
pub(crate) enum PolicyError {
    #[error("the Basic username must be 1–255 bytes without colons or control characters")]
    Username,
    #[error("the Basic passwordHash must be a bcrypt hash ($2b$ or $2y$) with cost 10 through 12")]
    Hash,
}

pub(super) struct BasicVerifier {
    pub(super) policy: BasicAccessPolicy,
    // Browsers resend credentials for every asset. Keep only a keyed tag of a successful
    // password, scoped to this policy, so a page load need not run bcrypt for every request.
    verified: OnceLock<(hmac::Key, hmac::Tag)>,
}

impl BasicVerifier {
    pub(super) fn compile(policy: &BasicAccessPolicy) -> Result<Self, PolicyError> {
        let username = policy.username.expose();
        if username.trim().is_empty()
            || username.len() > MAX_USERNAME_BYTES
            || username.contains(':')
            || username.chars().any(char::is_control)
        {
            return Err(PolicyError::Username);
        }
        let hash = policy.password_hash.expose();
        let parts = hash.parse::<bcrypt::HashParts>().map_err(|_| PolicyError::Hash)?;
        if !(hash.starts_with("$2b$") || hash.starts_with("$2y$")) || !(10..=12).contains(&parts.get_cost()) {
            return Err(PolicyError::Hash);
        }
        Ok(Self {
            policy: policy.clone(),
            verified: OnceLock::new(),
        })
    }

    fn password(&self, headers: &HeaderMap) -> Option<String> {
        let mut values = headers.get_all(AUTHORIZATION).iter();
        let (scheme, token) = values.next()?.to_str().ok()?.split_once(' ')?;
        let token = token.trim_start_matches(' ');
        if values.next().is_some() || !scheme.eq_ignore_ascii_case("basic") || token.len() > MAX_TOKEN_BYTES {
            return None;
        }
        let credentials = String::from_utf8(STANDARD.decode(token).ok()?).ok()?;
        let (username, password) = credentials.split_once(':')?;
        if username != self.policy.username.expose()
            || password.is_empty()
            || password.len() > MAX_PASSWORD_BYTES
            || password.chars().any(char::is_control)
        {
            return None;
        }
        Some(password.to_owned())
    }

    pub(super) async fn permits(&self, headers: &HeaderMap, slots: &Arc<Semaphore>) -> Result<bool, ()> {
        let Some(password) = self.password(headers) else {
            return Ok(false);
        };
        if let Some((key, tag)) = self.verified.get() {
            if hmac::verify(key, password.as_bytes(), tag.as_ref()).is_ok() {
                return Ok(true);
            }
        }
        let permit = slots.clone().try_acquire_owned().map_err(|_| ())?;
        let hash = self.policy.password_hash.clone();
        let verified = tokio::task::spawn_blocking(move || {
            // A disconnected client cannot cancel work already running on the blocking pool.
            let _permit = permit;
            if !bcrypt::verify(&password, hash.expose()).map_err(|_| ())? {
                return Ok(None);
            }
            let key = hmac::Key::generate(hmac::HMAC_SHA256, &SystemRandom::new()).map_err(|_| ())?;
            let tag = hmac::sign(&key, password.as_bytes());
            Ok(Some((key, tag)))
        })
        .await
        .map_err(|_| ())??;
        let Some(verified) = verified else {
            return Ok(false);
        };
        self.verified.get_or_init(|| verified);
        Ok(true)
    }
}
