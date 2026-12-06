use nanoversion_core::Canary;
use nanoversion_core::sha256::Sha256;

pub const TOKEN_PREFIX: &str = "nv1.";
pub const TOKEN_BYTES_MAX: usize = 1024;
pub const KEY_ID_BYTES_MAX: usize = 32;
pub const KEY_SECRET_BYTES_MIN: usize = 32;
pub const KEY_SECRET_BYTES_MAX: usize = 64;
pub const KEYS_MAX: usize = 16;
pub const REPO_BYTES_MAX: usize = 255;
pub const REFS_PREFIX_BYTES_MAX: usize = 255;
pub const SUBJECT_BYTES_MAX: usize = 128;
pub const ANY_REPO: &str = "*";
pub const BEARER: &str = "Bearer ";

const VERSION: u8 = 1;
const MAC_BYTES: usize = 32;
const MAC_CONTEXT: &[u8] = b"nanoversion capability token v1\0";
const HMAC_BLOCK_BYTES: usize = 64;
const BASE64URL_DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Scope {
    Read,
    Land,
    Admin,
}

impl Scope {
    pub fn name(self) -> &'static str {
        match self {
            Scope::Read => "read",
            Scope::Land => "land",
            Scope::Admin => "admin",
        }
    }

    pub fn from_name(name: &str) -> Option<Scope> {
        [Scope::Read, Scope::Land, Scope::Admin]
            .into_iter()
            .find(|scope| scope.name() == name)
    }

    fn tag(self) -> u8 {
        match self {
            Scope::Read => 1,
            Scope::Land => 2,
            Scope::Admin => 3,
        }
    }

    fn from_tag(tag: u8) -> Option<Scope> {
        [Scope::Read, Scope::Land, Scope::Admin]
            .into_iter()
            .find(|scope| scope.tag() == tag)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claims {
    pub key_id: String,
    pub repo: String,
    pub scope: Scope,
    pub refs_prefix: String,
    pub expires_s: u64,
    pub subject: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Denial {
    Missing,
    Malformed,
    UnknownKey,
    Signature,
    Expired,
    Repo,
    Scope,
    Ref,
}

impl Denial {
    pub fn reason(self) -> &'static str {
        match self {
            Denial::Missing => "token missing",
            Denial::Malformed => "token malformed",
            Denial::UnknownKey => "token key unknown",
            Denial::Signature => "token signature",
            Denial::Expired => "token expired",
            Denial::Repo => "token repository",
            Denial::Scope => "token scope",
            Denial::Ref => "token ref prefix",
        }
    }

    pub fn authenticated(self) -> bool {
        matches!(self, Denial::Repo | Denial::Scope | Denial::Ref)
    }

    pub const ALL: [Denial; 8] = [
        Denial::Missing,
        Denial::Malformed,
        Denial::UnknownKey,
        Denial::Signature,
        Denial::Expired,
        Denial::Repo,
        Denial::Scope,
        Denial::Ref,
    ];

    pub fn from_reason(reason: &str) -> Option<Denial> {
        Denial::ALL.into_iter().find(|denial| denial.reason() == reason)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyError {
    Empty,
    Entry { index: usize },
    KeyId { index: usize },
    Secret { index: usize },
    Duplicate { index: usize },
    Full { bound: &'static str, value: u64 },
}

#[derive(Clone, PartialEq, Eq)]
pub struct Key {
    pub id: String,
    secret: Vec<u8>,
}

impl std::fmt::Debug for Key {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Key")
            .field("id", &self.id)
            .field("secret", &"<redacted>")
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keyring {
    keys: Vec<Key>,
}

fn key_id_valid(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= KEY_ID_BYTES_MAX
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

impl Keyring {
    pub fn parse(text: &str) -> Result<Keyring, KeyError> {
        let mut keys: Vec<Key> = Vec::new();
        let entries = text
            .split([',', '\n'])
            .map(str::trim)
            .filter(|entry| !entry.is_empty() && !entry.starts_with('#'));
        for (index, entry) in entries.enumerate() {
            if keys.len() >= KEYS_MAX {
                return Err(KeyError::Full {
                    bound: "keys_max",
                    value: KEYS_MAX as u64,
                });
            }
            let (id, hex) = entry.split_once(':').ok_or(KeyError::Entry { index })?;
            if !key_id_valid(id) {
                return Err(KeyError::KeyId { index });
            }
            let secret = hex_decode(hex).ok_or(KeyError::Secret { index })?;
            if secret.len() < KEY_SECRET_BYTES_MIN || secret.len() > KEY_SECRET_BYTES_MAX {
                return Err(KeyError::Secret { index });
            }
            if keys.iter().any(|key| key.id == id) {
                return Err(KeyError::Duplicate { index });
            }
            keys.push(Key {
                id: id.to_string(),
                secret,
            });
        }
        if keys.is_empty() {
            return Err(KeyError::Empty);
        }
        Ok(Keyring { keys })
    }

    pub fn signing(&self) -> &Key {
        &self.keys[0]
    }

    pub fn ids(&self) -> impl Iterator<Item = &str> {
        self.keys.iter().map(|key| key.id.as_str())
    }

    fn find(&self, id: &str) -> Option<&Key> {
        self.keys.iter().find(|key| key.id == id)
    }

    pub fn mint(&self, claims: &Claims) -> String {
        let key = self.find(&claims.key_id).expect("minting key is in the keyring");
        assert!(claims.repo.len() <= REPO_BYTES_MAX && !claims.repo.is_empty());
        assert!(claims.refs_prefix.len() <= REFS_PREFIX_BYTES_MAX && claims.subject.len() <= SUBJECT_BYTES_MAX);
        let payload = encode_claims(claims);
        let mac = token_mac(&key.secret, &payload);
        let mut token = String::with_capacity(TOKEN_PREFIX.len() + (payload.len() + MAC_BYTES) * 4 / 3 + 4);
        token.push_str(TOKEN_PREFIX);
        token.push_str(&base64url_encode(&payload));
        token.push('.');
        token.push_str(&base64url_encode(&mac));
        assert!(token.len() <= TOKEN_BYTES_MAX);
        token
    }

    pub fn verify(&self, token: &str, now_s: u64, canary: Canary) -> Result<Claims, Denial> {
        if token.len() > TOKEN_BYTES_MAX {
            return Err(Denial::Malformed);
        }
        let body = token.strip_prefix(TOKEN_PREFIX).ok_or(Denial::Malformed)?;
        let (payload_text, mac_text) = body.split_once('.').ok_or(Denial::Malformed)?;
        let payload = base64url_decode(payload_text).ok_or(Denial::Malformed)?;
        let mac = base64url_decode(mac_text).ok_or(Denial::Malformed)?;
        if mac.len() != MAC_BYTES {
            return Err(Denial::Malformed);
        }
        let claims = decode_claims(&payload).ok_or(Denial::Malformed)?;
        let key = self.find(&claims.key_id).ok_or(Denial::UnknownKey)?;
        let expected = token_mac(&key.secret, &payload);
        if !constant_time_equal(&expected, &mac) && canary != Canary::TokenSkipsMac {
            return Err(Denial::Signature);
        }
        if now_s >= claims.expires_s && canary != Canary::TokenIgnoresExpiry {
            return Err(Denial::Expired);
        }
        Ok(claims)
    }
}

pub fn authorize(claims: &Claims, repo: &str, scope: Scope, ref_name: Option<&str>, canary: Canary) -> Result<(), Denial> {
    if claims.repo != ANY_REPO && claims.repo != repo {
        return Err(Denial::Repo);
    }
    if claims.scope < scope && canary != Canary::TokenIgnoresScope {
        return Err(Denial::Scope);
    }
    if let Some(name) = ref_name
        && !name.starts_with(claims.refs_prefix.as_str())
    {
        return Err(Denial::Ref);
    }
    Ok(())
}

pub fn bearer(authorization: Option<&str>) -> Result<&str, Denial> {
    let value = authorization.ok_or(Denial::Missing)?;
    let token = value.strip_prefix(BEARER).ok_or(Denial::Malformed)?.trim();
    if token.is_empty() {
        return Err(Denial::Missing);
    }
    Ok(token)
}

pub fn scope_for(method: &str, endpoint: &str) -> Option<Scope> {
    match (method, endpoint) {
        ("GET", "health") => None,
        ("POST", "frames" | "objects") => Some(Scope::Read),
        ("POST", "land" | "write" | "commit" | "blob" | "rebase" | "merge") => Some(Scope::Land),
        ("POST", _) => Some(Scope::Admin),
        _ => Some(Scope::Read),
    }
}

pub fn constant_time_equal(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut difference = 0u8;
    for (x, y) in a.iter().zip(b) {
        difference |= std::hint::black_box(x ^ y);
    }
    std::hint::black_box(difference) == 0
}

fn token_mac(secret: &[u8], payload: &[u8]) -> [u8; MAC_BYTES] {
    let mut message = Vec::with_capacity(MAC_CONTEXT.len() + payload.len());
    message.extend_from_slice(MAC_CONTEXT);
    message.extend_from_slice(payload);
    hmac_sha256(secret, &message)
}

pub fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; MAC_BYTES] {
    let mut key_block = [0u8; HMAC_BLOCK_BYTES];
    if key.len() > HMAC_BLOCK_BYTES {
        key_block[..MAC_BYTES].copy_from_slice(&Sha256::digest(key));
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }
    let mut inner_pad = [0u8; HMAC_BLOCK_BYTES];
    let mut outer_pad = [0u8; HMAC_BLOCK_BYTES];
    for index in 0..HMAC_BLOCK_BYTES {
        inner_pad[index] = key_block[index] ^ 0x36;
        outer_pad[index] = key_block[index] ^ 0x5c;
    }
    let mut inner = Sha256::new();
    inner.update(&inner_pad);
    inner.update(message);
    let mut outer = Sha256::new();
    outer.update(&outer_pad);
    outer.update(&inner.finish());
    outer.finish()
}

fn push_text(out: &mut Vec<u8>, text: &str) {
    let length = u8::try_from(text.len()).expect("claim text fits one length byte");
    out.push(length);
    out.extend_from_slice(text.as_bytes());
}

fn encode_claims(claims: &Claims) -> Vec<u8> {
    let mut out = Vec::with_capacity(16 + claims.key_id.len() + claims.repo.len() + claims.refs_prefix.len() + claims.subject.len());
    out.push(VERSION);
    out.push(claims.scope.tag());
    out.extend_from_slice(&claims.expires_s.to_be_bytes());
    push_text(&mut out, &claims.key_id);
    push_text(&mut out, &claims.repo);
    push_text(&mut out, &claims.refs_prefix);
    push_text(&mut out, &claims.subject);
    out
}

struct Cursor<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, count: usize) -> Option<&'a [u8]> {
        let end = self.offset.checked_add(count)?;
        let slice = self.bytes.get(self.offset..end)?;
        self.offset = end;
        Some(slice)
    }

    fn text(&mut self, bytes_max: usize) -> Option<String> {
        let length = usize::from(self.take(1)?[0]);
        if length > bytes_max {
            return None;
        }
        let text = std::str::from_utf8(self.take(length)?).ok()?;
        Some(text.to_string())
    }
}

fn decode_claims(bytes: &[u8]) -> Option<Claims> {
    let mut cursor = Cursor { bytes, offset: 0 };
    if cursor.take(1)?[0] != VERSION {
        return None;
    }
    let scope = Scope::from_tag(cursor.take(1)?[0])?;
    let expires_s = u64::from_be_bytes(cursor.take(8)?.try_into().ok()?);
    let key_id = cursor.text(KEY_ID_BYTES_MAX)?;
    let repo = cursor.text(REPO_BYTES_MAX)?;
    let refs_prefix = cursor.text(REFS_PREFIX_BYTES_MAX)?;
    let subject = cursor.text(SUBJECT_BYTES_MAX)?;
    if cursor.offset != bytes.len() || !key_id_valid(&key_id) || repo.is_empty() {
        return None;
    }
    Some(Claims {
        key_id,
        repo,
        scope,
        refs_prefix,
        expires_s,
        subject,
    })
}

pub fn base64url_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let word = (u32::from(chunk[0]) << 16)
            | (u32::from(chunk.get(1).copied().unwrap_or(0)) << 8)
            | u32::from(chunk.get(2).copied().unwrap_or(0));
        for index in 0..=chunk.len() {
            out.push(BASE64URL_DIGITS[((word >> (18 - 6 * index)) & 0x3f) as usize] as char);
        }
    }
    out
}

fn base64url_digit(byte: u8) -> Option<u32> {
    match byte {
        b'A'..=b'Z' => Some(u32::from(byte - b'A')),
        b'a'..=b'z' => Some(u32::from(byte - b'a') + 26),
        b'0'..=b'9' => Some(u32::from(byte - b'0') + 52),
        b'-' => Some(62),
        b'_' => Some(63),
        _ => None,
    }
}

pub fn base64url_decode(text: &str) -> Option<Vec<u8>> {
    let bytes = text.as_bytes();
    if bytes.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        let mut word = 0u32;
        for byte in chunk {
            word = (word << 6) | base64url_digit(*byte)?;
        }
        word <<= 6 * (4 - chunk.len()) as u32;
        let decoded = [(word >> 16) as u8, (word >> 8) as u8, word as u8];
        let kept = chunk.len() - 1;
        if decoded[kept..].iter().any(|byte| *byte != 0) {
            return None;
        }
        out.extend_from_slice(&decoded[..kept]);
    }
    Some(out)
}

pub fn hex_decode(text: &str) -> Option<Vec<u8>> {
    let bytes = text.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    let digit = |byte: u8| (byte as char).to_digit(16).map(|value| value as u8);
    bytes.chunks(2).map(|pair| Some((digit(pair[0])? << 4) | digit(pair[1])?)).collect()
}

pub fn hex_encode(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0xf) as usize] as char);
    }
    out
}
