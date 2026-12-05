use crate::crypto::{base64_decode, base64_encode, hmac_sha256, pbkdf2_hmac_sha256, sha256};

pub const MECHANISM: &str = "SCRAM-SHA-256";
const CHANNEL_BINDING_NONE: &str = "biws";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScramError {
    Malformed { what: &'static str },
    Nonce,
    Iterations { iterations: u32, iterations_max: u32 },
    ServerSignature,
    ServerError { what: String },
}

pub struct ScramClient {
    nonce: String,
    client_first_bare: String,
}

pub struct ScramFinal {
    pub message: String,
    server_signature: [u8; 32],
}

impl ScramClient {
    pub fn new(nonce_bytes: &[u8]) -> ScramClient {
        assert!(!nonce_bytes.is_empty(), "scram nonce needs entropy");
        let nonce = base64_encode(nonce_bytes);
        ScramClient {
            client_first_bare: format!("n=,r={nonce}"),
            nonce,
        }
    }

    pub fn client_first(&self) -> String {
        format!("n,,{}", self.client_first_bare)
    }

    pub fn client_final(&self, password: &[u8], server_first: &str, iterations_max: u32) -> Result<ScramFinal, ScramError> {
        let mut nonce = None;
        let mut salt = None;
        let mut iterations = None;
        for attribute in server_first.split(',') {
            match attribute.split_at_checked(2) {
                Some(("r=", value)) => nonce = Some(value),
                Some(("s=", value)) => salt = Some(base64_decode(value).ok_or(ScramError::Malformed { what: "salt" })?),
                Some(("i=", value)) => iterations = Some(value.parse::<u32>().map_err(|_| ScramError::Malformed { what: "iterations" })?),
                _ => {
                    return Err(ScramError::Malformed {
                        what: "server-first attribute",
                    });
                }
            }
        }
        let server_nonce = nonce.ok_or(ScramError::Malformed { what: "nonce" })?;
        let salt = salt.ok_or(ScramError::Malformed { what: "salt" })?;
        let iterations = iterations.ok_or(ScramError::Malformed { what: "iterations" })?;
        if !server_nonce.starts_with(&self.nonce) || server_nonce.len() == self.nonce.len() {
            return Err(ScramError::Nonce);
        }
        if iterations == 0 || iterations > iterations_max {
            return Err(ScramError::Iterations {
                iterations,
                iterations_max,
            });
        }
        let salted = pbkdf2_hmac_sha256(password, &salt, iterations);
        let client_key = hmac_sha256(&salted, b"Client Key");
        let stored_key = sha256(&client_key);
        let without_proof = format!("c={CHANNEL_BINDING_NONE},r={server_nonce}");
        let auth_message = format!("{},{server_first},{without_proof}", self.client_first_bare);
        let client_signature = hmac_sha256(&stored_key, auth_message.as_bytes());
        let mut proof = client_key;
        for (slot, byte) in proof.iter_mut().zip(client_signature) {
            *slot ^= byte;
        }
        let server_key = hmac_sha256(&salted, b"Server Key");
        Ok(ScramFinal {
            message: format!("{without_proof},p={}", base64_encode(&proof)),
            server_signature: hmac_sha256(&server_key, auth_message.as_bytes()),
        })
    }
}

impl ScramFinal {
    pub fn verify(&self, server_final: &str) -> Result<(), ScramError> {
        if let Some(error) = server_final.strip_prefix("e=") {
            return Err(ScramError::ServerError { what: error.to_string() });
        }
        let signature = server_final
            .strip_prefix("v=")
            .and_then(|value| base64_decode(value.split(',').next().unwrap_or_default()))
            .ok_or(ScramError::Malformed { what: "server-final" })?;
        if signature != self.server_signature {
            return Err(ScramError::ServerSignature);
        }
        Ok(())
    }
}
