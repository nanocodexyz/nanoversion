use std::fmt;
use std::path::PathBuf;

pub const S3_PORT_DEFAULT: u16 = 80;
pub const S3_TLS_PORT_DEFAULT: u16 = 443;
pub const S3_REGION_DEFAULT: &str = "us-east-1";
pub const POSTGRES_PORT_DEFAULT: u16 = 5432;
pub const POSTGRES_SOCKET_DIRECTORY_DEFAULT: &str = "/var/run/postgresql";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Address {
    Memory,
    Directory { root: PathBuf },
    Log { root: PathBuf },
    S3(S3Address),
    Postgres(PostgresAddress),
}

#[derive(Clone, PartialEq, Eq)]
pub struct S3Address {
    pub host: String,
    pub port: u16,
    pub tls: bool,
    pub bucket: String,
    pub region: String,
    pub prefix: String,
    pub access_key: String,
    pub secret_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Endpoint {
    Tcp { host: String, port: u16 },
    Unix { socket: PathBuf },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Tls {
    Disable,
    Verify { roots: Option<String> },
}

pub fn loopback_host(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost") || host == "::1" || host.starts_with("127.")
}

#[derive(Clone, PartialEq, Eq)]
pub struct PostgresAddress {
    pub tls: Tls,
    pub user: String,
    pub password: Option<String>,
    pub endpoint: Endpoint,
    pub database: String,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct Credentials {
    pub access_key: Option<String>,
    pub secret_key: Option<String>,
    pub user: Option<String>,
    pub password: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AddressError {
    Scheme { found: String },
    Missing { what: &'static str },
    Invalid { what: &'static str },
    Unsupported { what: &'static str },
}

impl fmt::Debug for S3Address {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("S3Address")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("tls", &self.tls)
            .field("bucket", &self.bucket)
            .field("region", &self.region)
            .field("prefix", &self.prefix)
            .field("access_key", &self.access_key)
            .field("secret_key", &"<redacted>")
            .finish()
    }
}

impl fmt::Debug for PostgresAddress {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PostgresAddress")
            .field("tls", &self.tls)
            .field("user", &self.user)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .field("endpoint", &self.endpoint)
            .field("database", &self.database)
            .finish()
    }
}

impl fmt::Debug for Credentials {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Credentials")
            .field("access_key", &self.access_key)
            .field("secret_key", &self.secret_key.as_ref().map(|_| "<redacted>"))
            .field("user", &self.user)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

struct Parts {
    user: Option<String>,
    password: Option<String>,
    host: String,
    port: Option<u16>,
    path: String,
    query: Vec<(String, String)>,
}

pub fn parse(text: &str, credentials: &Credentials) -> Result<Address, AddressError> {
    if text == "memory" {
        return Ok(Address::Memory);
    }
    if let Some(root) = text.strip_prefix("dir:") {
        if root.is_empty() {
            return Err(AddressError::Missing { what: "directory path" });
        }
        return Ok(Address::Directory { root: PathBuf::from(root) });
    }
    if let Some(root) = text.strip_prefix("log:") {
        if root.is_empty() {
            return Err(AddressError::Missing {
                what: "log directory path",
            });
        }
        return Ok(Address::Log { root: PathBuf::from(root) });
    }
    if let Some(rest) = text.strip_prefix("s3://") {
        return parse_s3(split(rest)?, credentials).map(Address::S3);
    }
    let postgres = text.strip_prefix("postgres://").or_else(|| text.strip_prefix("postgresql://"));
    if let Some(rest) = postgres {
        return parse_postgres(split(rest)?, credentials).map(Address::Postgres);
    }
    let scheme = text.split(':').next().unwrap_or_default();
    Err(AddressError::Scheme { found: scheme.to_string() })
}

fn parse_s3(parts: Parts, credentials: &Credentials) -> Result<S3Address, AddressError> {
    if parts.host.is_empty() {
        return Err(AddressError::Missing { what: "s3 host" });
    }
    let bucket = parts.path.trim_matches('/').to_string();
    if bucket.is_empty() || bucket.contains('/') {
        return Err(AddressError::Invalid { what: "s3 bucket" });
    }
    let mut region = S3_REGION_DEFAULT.to_string();
    let mut prefix = String::new();
    let mut tls = parts.port == Some(S3_TLS_PORT_DEFAULT) || !loopback_host(&parts.host);
    for (key, value) in parts.query {
        match key.as_str() {
            "region" => region = value,
            "tls" if value == "on" => tls = true,
            "tls" if value == "off" => tls = false,
            "prefix" => prefix = value.trim_matches('/').to_string(),
            _ => {
                return Err(AddressError::Invalid {
                    what: "s3 query parameter",
                });
            }
        }
    }
    let access_key = credentials.access_key.clone().or(parts.user);
    let secret_key = credentials.secret_key.clone().or(parts.password);
    Ok(S3Address {
        host: parts.host,
        port: parts.port.unwrap_or(if tls { S3_TLS_PORT_DEFAULT } else { S3_PORT_DEFAULT }),
        tls,
        bucket,
        region,
        prefix,
        access_key: access_key.ok_or(AddressError::Missing { what: "s3 access key" })?,
        secret_key: secret_key.ok_or(AddressError::Missing { what: "s3 secret key" })?,
    })
}

fn parse_postgres(parts: Parts, credentials: &Credentials) -> Result<PostgresAddress, AddressError> {
    let mut host = parts.host;
    let mut port = parts.port;
    let mut user = parts.user;
    let mut sslmode: Option<String> = None;
    let mut roots: Option<String> = None;
    for (key, value) in parts.query {
        match key.as_str() {
            "host" => host = value,
            "port" => port = Some(value.parse().map_err(|_| AddressError::Invalid { what: "postgres port" })?),
            "user" => user = Some(value),
            "sslmode" if matches!(value.as_str(), "disable" | "require" | "verify-ca" | "verify-full") => sslmode = Some(value),
            "sslmode" => return Err(AddressError::Unsupported { what: "postgres sslmode" }),
            "sslrootcert" => roots = Some(value),
            _ => {
                return Err(AddressError::Invalid {
                    what: "postgres query parameter",
                });
            }
        }
    }
    let port = port.unwrap_or(POSTGRES_PORT_DEFAULT);
    let endpoint = if host.is_empty() || host.starts_with('/') {
        let directory = if host.is_empty() {
            POSTGRES_SOCKET_DIRECTORY_DEFAULT.to_string()
        } else {
            host
        };
        Endpoint::Unix {
            socket: PathBuf::from(directory).join(format!(".s.PGSQL.{port}")),
        }
    } else {
        Endpoint::Tcp { host, port }
    };
    let verify = match sslmode.as_deref() {
        Some("disable") => false,
        Some(_) => true,
        None => matches!(&endpoint, Endpoint::Tcp { host, .. } if !loopback_host(host)),
    };
    if verify && matches!(endpoint, Endpoint::Unix { .. }) {
        return Err(AddressError::Unsupported {
            what: "postgres tls over a unix socket",
        });
    }
    let tls = if verify { Tls::Verify { roots } } else { Tls::Disable };
    let database = parts.path.trim_start_matches('/').to_string();
    if database.is_empty() || database.contains('/') {
        return Err(AddressError::Invalid { what: "postgres database" });
    }
    let user = credentials.user.clone().or(user).or_else(|| std::env::var("USER").ok());
    Ok(PostgresAddress {
        tls,
        user: user.ok_or(AddressError::Missing { what: "postgres user" })?,
        password: credentials.password.clone().or(parts.password),
        endpoint,
        database,
    })
}

fn split(rest: &str) -> Result<Parts, AddressError> {
    let (rest, query) = rest.split_once('?').unwrap_or((rest, ""));
    let (authority, path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, ""),
    };
    let (userinfo, hostport) = match authority.rfind('@') {
        Some(index) => (Some(&authority[..index]), &authority[index + 1..]),
        None => (None, authority),
    };
    let (user, password) = match userinfo {
        None => (None, None),
        Some(info) => match info.split_once(':') {
            Some((user, password)) => (Some(decode(user)?), Some(decode(password)?)),
            None => (Some(decode(info)?), None),
        },
    };
    let (host, port) = split_host_port(hostport)?;
    let mut pairs = Vec::new();
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        pairs.push((decode(key)?, decode(value)?));
    }
    Ok(Parts {
        user: user.filter(|user| !user.is_empty()),
        password,
        host: decode(host)?,
        port,
        path: decode(path)?,
        query: pairs,
    })
}

fn split_host_port(hostport: &str) -> Result<(&str, Option<u16>), AddressError> {
    let port_text = if let Some(rest) = hostport.strip_prefix('[') {
        let close = rest.find(']').ok_or(AddressError::Invalid { what: "bracketed host" })?;
        let after = &rest[close + 1..];
        if after.is_empty() {
            return Ok((&rest[..close], None));
        }
        let port = after.strip_prefix(':').ok_or(AddressError::Invalid { what: "bracketed host" })?;
        return Ok((&rest[..close], Some(parse_port(port)?)));
    } else {
        hostport.rsplit_once(':')
    };
    match port_text {
        Some((host, port)) => Ok((host, Some(parse_port(port)?))),
        None => Ok((hostport, None)),
    }
}

fn parse_port(text: &str) -> Result<u16, AddressError> {
    text.parse().map_err(|_| AddressError::Invalid { what: "port" })
}

fn decode(text: &str) -> Result<String, AddressError> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let pair = bytes
                .get(index + 1..index + 3)
                .ok_or(AddressError::Invalid { what: "percent escape" })?;
            let text = std::str::from_utf8(pair).map_err(|_| AddressError::Invalid { what: "percent escape" })?;
            out.push(u8::from_str_radix(text, 16).map_err(|_| AddressError::Invalid { what: "percent escape" })?);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).map_err(|_| AddressError::Invalid { what: "utf-8" })
}
