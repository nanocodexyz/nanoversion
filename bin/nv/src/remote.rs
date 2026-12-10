use crate::error::{NvError, io, state};
use nanoversion_protocol::{RemoteConfig, RemoteRepo};

pub const SERVER_ENV: &str = "NV_SERVER";
pub const TOKEN_ENV: &str = "NV_TOKEN";
pub const TOKENS_FILE_ENV: &str = "NV_TOKENS_FILE";
pub const INSECURE_ENV: &str = "NV_INSECURE_TRANSPORT";
pub const TOKENS_FILE_BYTES_MAX: u64 = 1024 * 1024;

fn environment(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

pub fn server_from_env() -> Option<String> {
    environment(SERVER_ENV)
}

fn tokens_file() -> Option<std::path::PathBuf> {
    if let Some(path) = environment(TOKENS_FILE_ENV) {
        return Some(path.into());
    }
    let config = environment("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| environment("HOME").map(|home| std::path::PathBuf::from(home).join(".config")))?;
    Some(config.join("nv").join("tokens"))
}

pub fn token_for(url: &str) -> Result<Option<String>, NvError> {
    if let Some(token) = environment(TOKEN_ENV) {
        return Ok(Some(token));
    }
    let Some(path) = tokens_file() else { return Ok(None) };
    let text = match std::fs::read(&path) {
        Ok(bytes) if bytes.len() as u64 > TOKENS_FILE_BYTES_MAX => {
            return Err(NvError::Full {
                bound: "tokens_file_bytes_max",
                value: TOKENS_FILE_BYTES_MAX,
            });
        }
        Ok(bytes) => String::from_utf8(bytes).map_err(|_| state(format!("{} is not utf-8", path.display())))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io(path.display())(error)),
    };
    let url = url.trim_end_matches('/');
    let best = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| line.split_once(char::is_whitespace))
        .map(|(prefix, token)| (prefix.trim_end_matches('/'), token.trim()))
        .filter(|(prefix, _)| url == *prefix || url.strip_prefix(prefix).is_some_and(|rest| rest.starts_with('/')))
        .max_by_key(|(prefix, _)| prefix.len());
    Ok(best.map(|(_, token)| token.to_string()))
}

fn loopback(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://") else { return false };
    let authority = rest.split('/').next().unwrap_or("");
    let host = match authority.rsplit_once(':') {
        Some((host, port)) if !port.contains(']') => host,
        _ => authority,
    };
    host == "localhost" || host == "[::1]" || host.starts_with("127.")
}

pub fn connect(url: &str) -> Result<RemoteRepo, NvError> {
    let remote = RemoteRepo::connect(url, RemoteConfig::standard())?;
    let Some(token) = token_for(url)? else { return Ok(remote) };
    if url.starts_with("http://") && !loopback(url) && environment(INSECURE_ENV).is_none() {
        return Err(state(format!(
            "refusing to send a token over plain http to {url}: use https:// or set {INSECURE_ENV}=1"
        )));
    }
    Ok(remote.with_token(&token))
}
