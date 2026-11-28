use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use hmac::{Hmac, Mac};
use serde_json::Value;
use sha2::{Digest, Sha256};
use worker::{Date, Error, Request, Result, Url};

const SESSION_COOKIE: &str = "flock_session";
const STATE_COOKIE: &str = "flock_oauth_state";
const SESSION_SECS: u64 = 7 * 24 * 60 * 60;
const STATE_SECS: u64 = 10 * 60;
type HmacSha256 = Hmac<Sha256>;

pub fn unix_now() -> u64 {
    Date::now().as_millis() / 1000
}

pub fn read_secret(env: &worker::Env, name: &str) -> Result<String> {
    Ok(env.secret(name)?.to_string())
}

pub fn is_https(req: &Request) -> Result<bool> {
    Ok(req.url()?.scheme() == "https")
}

pub fn origin(url: &Url) -> Result<String> {
    let host = url
        .host_str()
        .ok_or_else(|| Error::RustError("missing host".into()))?;
    let host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    match url.port() {
        Some(port) => Ok(format!("{}://{host}:{port}", url.scheme())),
        None => Ok(format!("{}://{host}", url.scheme())),
    }
}

pub fn random_id() -> Result<String> {
    random_hex(16)
}

pub fn random_hex(nbytes: usize) -> Result<String> {
    let mut buf = vec![0u8; nbytes];
    getrandom::getrandom(&mut buf).map_err(|_| Error::RustError("entropy failed".into()))?;
    Ok(hex_encode(&buf))
}

pub fn passwords_match(given: &str, expected: &str, token_key: &str) -> Result<bool> {
    let left = hmac_sha256(token_key.as_bytes(), given.as_bytes())?;
    let right = hmac_sha256(token_key.as_bytes(), expected.as_bytes())?;
    Ok(ct_eq(&left, &right))
}

pub fn session_valid(req: &Request, token_key: &str) -> bool {
    let Some(raw) = cookie(req, SESSION_COOKIE) else {
        return false;
    };
    let Some((exp, sig)) = raw.split_once('.') else {
        return false;
    };
    if exp.is_empty() || !exp.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let Ok(exp_n) = exp.parse::<u64>() else {
        return false;
    };
    if exp_n <= unix_now() {
        return false;
    }
    let Ok(sig_bytes) = STANDARD.decode(sig) else {
        return false;
    };
    let Ok(expected) = hmac_sha256(token_key.as_bytes(), exp.as_bytes()) else {
        return false;
    };
    ct_eq(&sig_bytes, &expected)
}

pub fn session_cookie(token_key: &str, secure: bool) -> Result<String> {
    let exp = unix_now().saturating_add(SESSION_SECS);
    let exp_s = exp.to_string();
    let sig = hmac_sha256(token_key.as_bytes(), exp_s.as_bytes())?;
    let value = format!("{exp_s}.{}", STANDARD.encode(sig));
    Ok(set_cookie(SESSION_COOKIE, &value, SESSION_SECS, secure))
}

pub fn clear_session_cookie(secure: bool) -> String {
    set_cookie(SESSION_COOKIE, "", 0, secure)
}

pub fn oauth_state_cookie(state: &str, secure: bool) -> String {
    set_cookie(STATE_COOKIE, state, STATE_SECS, secure)
}

pub fn clear_state_cookie(secure: bool) -> String {
    set_cookie(STATE_COOKIE, "", 0, secure)
}

pub fn oauth_state(req: &Request) -> Option<String> {
    cookie(req, STATE_COOKIE)
}

pub fn state_matches(cookie_state: &str, query_state: &str) -> bool {
    ct_eq(cookie_state.as_bytes(), query_state.as_bytes())
}

pub fn encrypt_json(token_key: &str, value: &Value) -> Result<String> {
    let plain = serde_json::to_vec(value)?;
    let key = aes_key(token_key);
    let cipher = Aes256Gcm::new_from_slice(&key)
        .map_err(|_| Error::RustError("crypto key".into()))?;
    let mut nonce_bytes = [0u8; 12];
    getrandom::getrandom(&mut nonce_bytes).map_err(|_| Error::RustError("entropy failed".into()))?;
    let ciphertext = cipher
        .encrypt(Nonce::from_slice(&nonce_bytes), plain.as_ref())
        .map_err(|_| Error::RustError("encrypt failed".into()))?;
    let mut blob = Vec::with_capacity(nonce_bytes.len() + ciphertext.len());
    blob.extend_from_slice(&nonce_bytes);
    blob.extend_from_slice(&ciphertext);
    Ok(STANDARD.encode(blob))
}

pub fn decrypt_json(token_key: &str, blob: &str) -> Result<Value> {
    let raw = STANDARD
        .decode(blob.trim())
        .map_err(|_| Error::RustError("decrypt failed".into()))?;
    if raw.len() < 12 + 16 {
        return Err(Error::RustError("decrypt failed".into()));
    }
    let (nonce, ciphertext) = raw.split_at(12);
    let key = aes_key(token_key);
    let cipher = Aes256Gcm::new_from_slice(&key)
        .map_err(|_| Error::RustError("crypto key".into()))?;
    let plain = cipher
        .decrypt(Nonce::from_slice(nonce), ciphertext)
        .map_err(|_| Error::RustError("decrypt failed".into()))?;
    Ok(serde_json::from_slice(&plain)?)
}

pub fn merge_secret(existing: &mut Value, update: &Value) {
    if update.is_null() {
        return;
    }
    match (existing, update) {
        (Value::Object(dst), Value::Object(src)) => {
            for (key, value) in src {
                dst.insert(key.clone(), value.clone());
            }
        }
        (dst, src) => *dst = src.clone(),
    }
}

fn aes_key(token_key: &str) -> [u8; 32] {
    let digest = Sha256::digest(token_key.as_bytes());
    let mut key = [0u8; 32];
    key.copy_from_slice(&digest[..32]);
    key
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Result<Vec<u8>> {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(key)
        .map_err(|_| Error::RustError("hmac key".into()))?;
    mac.update(data);
    Ok(mac.finalize().into_bytes().to_vec())
}

fn ct_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

fn cookie(req: &Request, name: &str) -> Option<String> {
    let header = req.headers().get("Cookie").ok().flatten()?;
    for part in header.split(';') {
        let part = part.trim();
        let Some((key, value)) = part.split_once('=') else {
            continue;
        };
        if key.trim() == name {
            return Some(value.trim().to_string());
        }
    }
    None
}

fn set_cookie(name: &str, value: &str, max_age: u64, secure: bool) -> String {
    let mut out = format!("{name}={value}; HttpOnly; SameSite=Lax; Path=/; Max-Age={max_age}");
    if secure {
        out.push_str("; Secure");
    }
    out
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0xf) as usize] as char);
    }
    out
}
