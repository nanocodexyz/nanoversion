use crate::wire::HttpError;
use std::io::{self, Read, Write};
use std::net::TcpStream;

pub const CA_FILE_ENV: &str = "NV_TLS_CA_FILE";
pub const PEM_FILE_BYTES_MAX: u64 = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Roots {
    Default,
    Only(String),
}

#[cfg(feature = "tls")]
mod enabled {
    use super::{CA_FILE_ENV, PEM_FILE_BYTES_MAX, Roots};
    use crate::wire::HttpError;
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
    use std::net::TcpStream;
    use std::sync::{Arc, OnceLock};

    pub type ClientStream = rustls::StreamOwned<rustls::ClientConnection, TcpStream>;

    fn failed(what: &str, error: impl std::fmt::Display) -> HttpError {
        HttpError::Tls {
            what: format!("{what}: {error}"),
        }
    }

    fn provider() -> Arc<rustls::crypto::CryptoProvider> {
        Arc::new(rustls::crypto::aws_lc_rs::default_provider())
    }

    fn pem(path: &str) -> Result<Vec<u8>, HttpError> {
        let bytes = std::fs::read(path).map_err(|error| failed(&format!("read {path}"), error))?;
        if bytes.len() as u64 > PEM_FILE_BYTES_MAX {
            return Err(HttpError::Full {
                bound: "pem_file_bytes_max",
                value: PEM_FILE_BYTES_MAX,
            });
        }
        Ok(bytes)
    }

    fn certificates(path: &str) -> Result<Vec<CertificateDer<'static>>, HttpError> {
        let bytes = pem(path)?;
        let certificates = CertificateDer::pem_slice_iter(&bytes)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| failed(&format!("certificates in {path}"), format!("{error:?}")))?;
        if certificates.is_empty() {
            return Err(failed(path, "no certificates"));
        }
        Ok(certificates)
    }

    pub fn client_config(roots: &Roots) -> Result<Arc<rustls::ClientConfig>, HttpError> {
        let mut store = rustls::RootCertStore::empty();
        let extra = match roots {
            Roots::Default => {
                store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
                std::env::var(CA_FILE_ENV).ok().filter(|path| !path.is_empty())
            }
            Roots::Only(path) => Some(path.clone()),
        };
        if let Some(path) = extra {
            for certificate in certificates(&path)? {
                store.add(certificate).map_err(|error| failed(&format!("root in {path}"), error))?;
            }
        }
        let config = rustls::ClientConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .map_err(|error| failed("protocol versions", error))?
            .with_root_certificates(store)
            .with_no_client_auth();
        Ok(Arc::new(config))
    }

    fn default_client() -> Result<Arc<rustls::ClientConfig>, HttpError> {
        static DEFAULT: OnceLock<Result<Arc<rustls::ClientConfig>, HttpError>> = OnceLock::new();
        DEFAULT.get_or_init(|| client_config(&Roots::Default)).clone()
    }

    pub fn connect(tcp: TcpStream, host: &str, roots: &Roots) -> Result<ClientStream, HttpError> {
        let config = match roots {
            Roots::Default => default_client()?,
            roots => client_config(roots)?,
        };
        let name = ServerName::try_from(host.trim_start_matches('[').trim_end_matches(']').to_string())
            .map_err(|error| failed(&format!("server name {host:?}"), error))?;
        let connection = rustls::ClientConnection::new(config, name).map_err(|error| failed("client", error))?;
        let mut stream = rustls::StreamOwned::new(connection, tcp);
        while stream.conn.is_handshaking() {
            stream
                .conn
                .complete_io(&mut stream.sock)
                .map_err(|error| failed(&format!("handshake with {host}"), error))?;
        }
        Ok(stream)
    }

    pub fn server_config(certificate_file: &str, key_file: &str) -> Result<Arc<rustls::ServerConfig>, HttpError> {
        let chain = certificates(certificate_file)?;
        let key = PrivateKeyDer::from_pem_slice(&pem(key_file)?)
            .map_err(|error| failed(&format!("private key in {key_file}"), format!("{error:?}")))?;
        let config = rustls::ServerConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .map_err(|error| failed("protocol versions", error))?
            .with_no_client_auth()
            .with_single_cert(chain, key)
            .map_err(|error| failed("certificate and key", error))?;
        Ok(Arc::new(config))
    }
}

#[cfg(feature = "tls")]
pub use enabled::server_config;

pub enum Stream {
    Plain(TcpStream),
    #[cfg(feature = "tls")]
    Tls(Box<enabled::ClientStream>),
}

impl Stream {
    pub fn tcp(&self) -> &TcpStream {
        match self {
            Stream::Plain(stream) => stream,
            #[cfg(feature = "tls")]
            Stream::Tls(stream) => &stream.sock,
        }
    }
}

pub fn available() -> bool {
    cfg!(feature = "tls")
}

pub fn connect(tcp: TcpStream, host: &str, roots: &Roots) -> Result<Stream, HttpError> {
    #[cfg(feature = "tls")]
    {
        enabled::connect(tcp, host, roots).map(|stream| Stream::Tls(Box::new(stream)))
    }
    #[cfg(not(feature = "tls"))]
    {
        let _ = (tcp, roots);
        Err(HttpError::Tls {
            what: format!("tls to {host}: built without the tls feature"),
        })
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(stream) => stream.read(buf),
            #[cfg(feature = "tls")]
            Stream::Tls(stream) => stream.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(stream) => stream.write(buf),
            #[cfg(feature = "tls")]
            Stream::Tls(stream) => stream.write(buf),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Stream::Plain(stream) => stream.flush(),
            #[cfg(feature = "tls")]
            Stream::Tls(stream) => stream.flush(),
        }
    }
}
