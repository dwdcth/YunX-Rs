use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use rand::RngCore;
use sha2::{Digest, Sha256};

pub const SESSION_COOKIE_NAME: &str = "yunx_session";
const ONCE_TOKEN_TTL: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Clone)]
pub enum OnceTokenState {
    Pending,
    Success(String),
    Failed(String),
}

#[derive(Debug, Clone)]
pub struct OnceTokenEntry {
    pub token: String,
    pub platform: String,
    pub is_video: bool,
    pub new_account: bool,
    pub created_at: Instant,
    pub state: OnceTokenState,
}

pub struct AuthManager {
    required: bool,
    password: String,
    session_value: String,
    auto_generated: bool,
    once_tokens: Mutex<HashMap<String, OnceTokenEntry>>,
}

impl AuthManager {
    pub fn new(password: Option<String>, is_loopback: bool, no_auth: bool) -> Self {
        let (required, effective_pw, auto_generated) = if let Some(pw) = password {
            let trimmed = pw.trim().to_string();
            if trimmed.is_empty() {
                (!is_loopback && !no_auth, gen_password(12), !is_loopback && !no_auth)
            } else {
                (true, trimmed, false)
            }
        } else if !is_loopback && !no_auth {
            (true, gen_password(12), true)
        } else {
            (false, String::new(), false)
        };
        let session_value = if required {
            sha256_hex(&format!("{effective_pw}:yunx-session-v1"))
        } else {
            String::new()
        };
        Self {
            required,
            password: effective_pw,
            session_value,
            auto_generated,
            once_tokens: Mutex::new(HashMap::new()),
        }
    }

    pub fn is_required(&self) -> bool {
        self.required
    }

    pub fn auto_generated(&self) -> bool {
        self.auto_generated
    }

    pub fn effective_password(&self) -> &str {
        &self.password
    }

    pub fn session_cookie_value(&self) -> &str {
        &self.session_value
    }

    pub fn verify_password(&self, input: &str) -> bool {
        if !self.required {
            return true;
        }
        constant_time_eq(input.as_bytes(), self.password.as_bytes())
    }

    pub fn verify_cookie_or_header(
        &self,
        cookie_header: Option<&str>,
        auth_header: Option<&str>,
        token_header: Option<&str>,
    ) -> bool {
        if !self.required {
            return true;
        }
        if let Some(tok) = token_header
            && constant_time_eq(tok.trim().as_bytes(), self.password.as_bytes())
        {
            return true;
        }
        if let Some(auth) = auth_header
            && let Some(bearer) = auth
                .strip_prefix("Bearer ")
                .or_else(|| auth.strip_prefix("bearer "))
            && constant_time_eq(bearer.trim().as_bytes(), self.password.as_bytes())
        {
            return true;
        }
        if let Some(cookies) = cookie_header {
            for part in cookies.split(';') {
                if let Some((k, v)) = part.trim().split_once('=')
                    && k.trim() == SESSION_COOKIE_NAME
                    && constant_time_eq(v.trim().as_bytes(), self.session_value.as_bytes())
                {
                    return true;
                }
            }
        }
        false
    }

    pub fn create_once_token(&self, platform: &str, is_video: bool, new_account: bool) -> OnceTokenEntry {
        let mut bytes = [0u8; 16];
        rand::rng().fill_bytes(&mut bytes);
        let token = hex::encode(bytes);
        let entry = OnceTokenEntry {
            token: token.clone(),
            platform: if is_video {
                platform.to_ascii_uppercase()
            } else {
                platform.to_ascii_lowercase()
            },
            is_video,
            new_account,
            created_at: Instant::now(),
            state: OnceTokenState::Pending,
        };
        if let Ok(mut m) = self.once_tokens.lock() {
            m.retain(|_, v| v.created_at.elapsed() < ONCE_TOKEN_TTL * 2);
            m.insert(token, entry.clone());
        }
        entry
    }

    pub fn get_once_token(&self, token: &str) -> Option<OnceTokenEntry> {
        let m = self.once_tokens.lock().ok()?;
        let e = m.get(token)?;
        if e.created_at.elapsed() > ONCE_TOKEN_TTL {
            return None;
        }
        Some(e.clone())
    }

    /// Valid for `yunx-cli` download while pending and unexpired.
    pub fn is_valid_download_token(&self, token: &str) -> bool {
        matches!(
            self.get_once_token(token).map(|e| e.state),
            Some(OnceTokenState::Pending)
        )
    }

    /// Consumes a pending once-token and records outcome. Returns entry if valid & pending.
    pub fn consume_once_token(&self, token: &str) -> Option<OnceTokenEntry> {
        let mut m = self.once_tokens.lock().ok()?;
        let e = m.get_mut(token)?;
        if e.created_at.elapsed() > ONCE_TOKEN_TTL {
            return None;
        }
        if !matches!(e.state, OnceTokenState::Pending) {
            return None;
        }
        Some(e.clone())
    }

    pub fn finish_once_token(&self, token: &str, result: Result<String, String>) {
        if let Ok(mut m) = self.once_tokens.lock()
            && let Some(e) = m.get_mut(token)
        {
            e.state = match result {
                Ok(msg) => OnceTokenState::Success(msg),
                Err(err) => OnceTokenState::Failed(err),
            };
        }
    }
}

fn sha256_hex(s: &str) -> String {
    let mut h = Sha256::new();
    h.update(s.as_bytes());
    hex::encode(h.finalize())
}

fn gen_password(len: usize) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnpqrstuvwxyz23456789";
    let mut out = String::with_capacity(len);
    let mut buf = vec![0u8; len];
    rand::rng().fill_bytes(&mut buf);
    for b in buf {
        out.push(ALPHABET[(b as usize) % ALPHABET.len()] as char);
    }
    out
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_and_once_token_lifecycle() {
        let auth = AuthManager::new(Some("secret-123".into()), false, false);
        assert!(auth.is_required());
        assert!(auth.verify_password("secret-123"));
        assert!(!auth.verify_password("wrong"));
        let cookie = format!("{SESSION_COOKIE_NAME}={}", auth.session_cookie_value());
        assert!(auth.verify_cookie_or_header(Some(&cookie), None, None));
        assert!(auth.verify_cookie_or_header(None, Some("Bearer secret-123"), None));
        assert!(!auth.verify_cookie_or_header(Some("yunx_session=bad"), None, None));

        let tok = auth.create_once_token("quark", false, true);
        assert!(auth.is_valid_download_token(&tok.token));
        assert!(auth.consume_once_token(&tok.token).is_some());
        auth.finish_once_token(&tok.token, Ok("ok".into()));
        assert!(!auth.is_valid_download_token(&tok.token));
        assert!(auth.consume_once_token(&tok.token).is_none());
    }

    #[test]
    fn loopback_defaults_to_no_auth() {
        let auth = AuthManager::new(None, true, false);
        assert!(!auth.is_required());
        assert!(auth.verify_cookie_or_header(None, None, None));
    }
}
