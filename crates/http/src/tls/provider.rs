use graviola::aead::{AesGcm as Gcm, ChaCha20Poly1305};
use graviola::hashing::{self, HashContext, hmac::Hmac};
use graviola::key_agreement::{mlkem768, p256, p384, x25519};
use graviola::signing::ecdsa::{P256, P384, SigningKey, VerifyingKey};
use graviola::signing::eddsa::Ed25519VerifyingKey;
use graviola::signing::rsa;
use rustls::crypto::cipher::{
    AeadKey, InboundOpaqueMessage, InboundPlainMessage, Iv, KeyBlockShape, MessageDecrypter, MessageEncrypter, NONCE_LEN, Nonce,
    OutboundOpaqueMessage, OutboundPlainMessage, PrefixedPayload, Tls12AeadAlgorithm, Tls13AeadAlgorithm, UnsupportedOperationError,
    make_tls12_aad, make_tls13_aad,
};
use rustls::crypto::hash::{self, HashAlgorithm};
use rustls::crypto::{
    self, ActiveKeyExchange, CompletedKeyExchange, CryptoProvider, GetRandomFailed, KeyProvider, SecureRandom, SharedSecret,
    SupportedKxGroup, WebPkiSupportedAlgorithms,
};
use rustls::pki_types::{
    AlgorithmIdentifier, InvalidSignature, PrivateKeyDer, SignatureVerificationAlgorithm, SubjectPublicKeyInfoDer, alg_id,
};
use rustls::{
    CipherSuite, ConnectionTrafficSecrets, ContentType, Error, NamedGroup, PeerMisbehaved, ProtocolVersion, SignatureAlgorithm,
    SignatureScheme, SupportedCipherSuite, Tls12CipherSuite, Tls13CipherSuite, sign,
};
use std::marker::PhantomData;
use std::{fmt, sync::Arc};

const AES_128_KEY_BYTES: usize = 16;
const AES_256_KEY_BYTES: usize = 32;
const CHACHA20_KEY_BYTES: usize = 32;
const TAG_BYTES: usize = 16;
const CONTENT_TYPE_BYTES: usize = 1;
const GCM_FIXED_IV_BYTES: usize = 4;
const GCM_EXPLICIT_NONCE_BYTES: usize = 8;
const GCM_TLS12_OVERHEAD: usize = GCM_EXPLICIT_NONCE_BYTES + TAG_BYTES;
const MAX_FRAGMENT_BYTES: usize = 16_384;
const SHA256_OUTPUT_BYTES: usize = 32;
const SHA384_OUTPUT_BYTES: usize = 48;
const X25519_SHARE_BYTES: usize = 32;
const MLKEM768_ENCAPSULATION_KEY_BYTES: usize = 1184;
const MLKEM768_CIPHERTEXT_BYTES: usize = 1088;
const SPKI_BYTES_MAX: usize = 128;
const SIGNATURE_BYTES_MAX: usize = 128;
const INVALID_KEY_SHARE: Error = Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare);
const AES_GCM_CONFIDENTIALITY_LIMIT: u64 = 1 << 24;
const CHACHA20_POLY1305_CONFIDENTIALITY_LIMIT: u64 = u64::MAX;

pub fn provider() -> CryptoProvider {
    CryptoProvider {
        cipher_suites: SUITES.to_vec(),
        kx_groups: KX_GROUPS.to_vec(),
        signature_verification_algorithms: VERIFY_ALGORITHMS,
        secure_random: &Random,
        key_provider: &P256Keys,
    }
}

#[derive(Debug)]
struct Random;

impl SecureRandom for Random {
    fn fill(&self, bytes: &mut [u8]) -> Result<(), GetRandomFailed> {
        graviola::random::fill(bytes).map_err(|_| GetRandomFailed)
    }
}

fn random_failed<E>(_: E) -> Error {
    Error::from(GetRandomFailed)
}
fn invalid_share<E>(_: E) -> Error {
    INVALID_KEY_SHARE
}

enum Cipher {
    Chacha(ChaCha20Poly1305),
    Gcm(Box<Gcm>),
}

impl Cipher {
    fn encrypt(&self, nonce: &[u8; NONCE_LEN], aad: &[u8], data: &mut [u8], tag: &mut [u8; TAG_BYTES]) {
        match self {
            Self::Chacha(c) => c.encrypt(nonce, aad, data, tag),
            Self::Gcm(c) => c.encrypt(nonce, aad, data, tag),
        }
    }

    fn decrypt(&self, nonce: &[u8; NONCE_LEN], aad: &[u8], data: &mut [u8], tag: &[u8]) -> Result<(), Error> {
        match self {
            Self::Chacha(c) => c.decrypt(nonce, aad, data, tag),
            Self::Gcm(c) => c.decrypt(nonce, aad, data, tag),
        }
        .map_err(|_| Error::DecryptError)
    }
}

fn chacha_key(key: &AeadKey) -> ChaCha20Poly1305 {
    let bytes: [u8; CHACHA20_KEY_BYTES] = key.as_ref().try_into().expect("chacha20 key is 32 bytes");
    ChaCha20Poly1305::new(bytes)
}

struct ChaChaPoly;

impl Tls13AeadAlgorithm for ChaChaPoly {
    fn encrypter(&self, key: AeadKey, iv: Iv) -> Box<dyn MessageEncrypter> {
        Box::new(Tls13Cipher(Cipher::Chacha(chacha_key(&key)), iv))
    }
    fn decrypter(&self, key: AeadKey, iv: Iv) -> Box<dyn MessageDecrypter> {
        Box::new(Tls13Cipher(Cipher::Chacha(chacha_key(&key)), iv))
    }
    fn key_len(&self) -> usize {
        CHACHA20_KEY_BYTES
    }
    fn extract_keys(&self, key: AeadKey, iv: Iv) -> Result<ConnectionTrafficSecrets, UnsupportedOperationError> {
        Ok(ConnectionTrafficSecrets::Chacha20Poly1305 { key, iv })
    }
}

impl Tls12AeadAlgorithm for ChaChaPoly {
    fn encrypter(&self, key: AeadKey, iv: &[u8], _: &[u8]) -> Box<dyn MessageEncrypter> {
        Box::new(ChachaTls12(chacha_key(&key), Iv::copy(iv)))
    }
    fn decrypter(&self, key: AeadKey, iv: &[u8]) -> Box<dyn MessageDecrypter> {
        Box::new(ChachaTls12(chacha_key(&key), Iv::copy(iv)))
    }
    fn key_block_shape(&self) -> KeyBlockShape {
        KeyBlockShape {
            enc_key_len: CHACHA20_KEY_BYTES,
            fixed_iv_len: NONCE_LEN,
            explicit_nonce_len: 0,
        }
    }
    fn extract_keys(&self, key: AeadKey, iv: &[u8], _: &[u8]) -> Result<ConnectionTrafficSecrets, UnsupportedOperationError> {
        Ok(ConnectionTrafficSecrets::Chacha20Poly1305 { key, iv: Iv::copy(iv) })
    }
}

struct AesGcmAlg(usize);

impl AesGcmAlg {
    fn secrets(&self, key: AeadKey, iv: Iv) -> ConnectionTrafficSecrets {
        match self.0 {
            AES_128_KEY_BYTES => ConnectionTrafficSecrets::Aes128Gcm { key, iv },
            AES_256_KEY_BYTES => ConnectionTrafficSecrets::Aes256Gcm { key, iv },
            _ => unreachable!("aes-gcm key is 16 or 32 bytes"),
        }
    }
}

impl Tls13AeadAlgorithm for AesGcmAlg {
    fn encrypter(&self, key: AeadKey, iv: Iv) -> Box<dyn MessageEncrypter> {
        Box::new(Tls13Cipher(Cipher::Gcm(Box::new(Gcm::new(key.as_ref()))), iv))
    }
    fn decrypter(&self, key: AeadKey, iv: Iv) -> Box<dyn MessageDecrypter> {
        Box::new(Tls13Cipher(Cipher::Gcm(Box::new(Gcm::new(key.as_ref()))), iv))
    }
    fn key_len(&self) -> usize {
        self.0
    }
    fn extract_keys(&self, key: AeadKey, iv: Iv) -> Result<ConnectionTrafficSecrets, UnsupportedOperationError> {
        Ok(self.secrets(key, iv))
    }
}

impl Tls12AeadAlgorithm for AesGcmAlg {
    fn encrypter(&self, key: AeadKey, write_iv: &[u8], explicit: &[u8]) -> Box<dyn MessageEncrypter> {
        Box::new(GcmTls12Encrypter(Gcm::new(key.as_ref()), gcm_iv(write_iv, explicit)))
    }
    fn decrypter(&self, key: AeadKey, iv: &[u8]) -> Box<dyn MessageDecrypter> {
        let iv: [u8; GCM_FIXED_IV_BYTES] = iv.try_into().expect("tls 1.2 gcm fixed iv is 4 bytes");
        Box::new(GcmTls12Decrypter(Gcm::new(key.as_ref()), iv))
    }
    fn key_block_shape(&self) -> KeyBlockShape {
        KeyBlockShape {
            enc_key_len: self.0,
            fixed_iv_len: GCM_FIXED_IV_BYTES,
            explicit_nonce_len: GCM_EXPLICIT_NONCE_BYTES,
        }
    }
    fn extract_keys(&self, key: AeadKey, iv: &[u8], explicit: &[u8]) -> Result<ConnectionTrafficSecrets, UnsupportedOperationError> {
        Ok(self.secrets(key, gcm_iv(iv, explicit)))
    }
}

struct Tls13Cipher(Cipher, Iv);
impl MessageEncrypter for Tls13Cipher {
    fn encrypt(&mut self, message: OutboundPlainMessage<'_>, seq: u64) -> Result<OutboundOpaqueMessage, Error> {
        let total = self.encrypted_payload_len(message.payload.len());
        let mut payload = PrefixedPayload::with_capacity(total);
        payload.extend_from_chunks(&message.payload);
        payload.extend_from_slice(&message.typ.to_array());
        let nonce = Nonce::new(&self.1, seq);
        let mut tag = [0; TAG_BYTES];
        self.0.encrypt(&nonce.0, &make_tls13_aad(total), payload.as_mut(), &mut tag);
        payload.extend_from_slice(&tag);
        Ok(OutboundOpaqueMessage::new(
            ContentType::ApplicationData,
            ProtocolVersion::TLSv1_2,
            payload,
        ))
    }
    fn encrypted_payload_len(&self, payload_len: usize) -> usize {
        payload_len + CONTENT_TYPE_BYTES + TAG_BYTES
    }
}
impl MessageDecrypter for Tls13Cipher {
    fn decrypt<'a>(&mut self, mut message: InboundOpaqueMessage<'a>, seq: u64) -> Result<InboundPlainMessage<'a>, Error> {
        let Some(plain) = message.payload.len().checked_sub(TAG_BYTES) else {
            return Err(Error::DecryptError);
        };
        let nonce = Nonce::new(&self.1, seq);
        let aad = make_tls13_aad(message.payload.len());
        let (cipher, tag) = message.payload.split_at_mut(plain);
        self.0.decrypt(&nonce.0, &aad, cipher, tag)?;
        message.payload.truncate(plain);
        message.into_tls13_unpadded_message()
    }
}

struct ChachaTls12(ChaCha20Poly1305, Iv);
impl MessageEncrypter for ChachaTls12 {
    fn encrypt(&mut self, message: OutboundPlainMessage<'_>, seq: u64) -> Result<OutboundOpaqueMessage, Error> {
        let total = self.encrypted_payload_len(message.payload.len());
        let mut payload = PrefixedPayload::with_capacity(total);
        payload.extend_from_chunks(&message.payload);
        let nonce = Nonce::new(&self.1, seq);
        let aad = make_tls12_aad(seq, message.typ, message.version, message.payload.len());
        let mut tag = [0; TAG_BYTES];
        self.0.encrypt(&nonce.0, &aad, payload.as_mut(), &mut tag);
        payload.extend_from_slice(&tag);
        Ok(OutboundOpaqueMessage::new(message.typ, message.version, payload))
    }
    fn encrypted_payload_len(&self, payload_len: usize) -> usize {
        payload_len + TAG_BYTES
    }
}
impl MessageDecrypter for ChachaTls12 {
    fn decrypt<'a>(&mut self, mut message: InboundOpaqueMessage<'a>, seq: u64) -> Result<InboundPlainMessage<'a>, Error> {
        let Some(plain) = message.payload.len().checked_sub(TAG_BYTES) else {
            return Err(Error::DecryptError);
        };
        let nonce = Nonce::new(&self.1, seq);
        let aad = make_tls12_aad(seq, message.typ, message.version, plain);
        let (cipher, tag) = message.payload.split_at_mut(plain);
        self.0.decrypt(&nonce.0, &aad, cipher, tag).map_err(|_| Error::DecryptError)?;
        message.payload.truncate(plain);
        Ok(message.into_plain_message())
    }
}

struct GcmTls12Encrypter(Gcm, Iv);
impl MessageEncrypter for GcmTls12Encrypter {
    fn encrypt(&mut self, message: OutboundPlainMessage<'_>, seq: u64) -> Result<OutboundOpaqueMessage, Error> {
        let total = self.encrypted_payload_len(message.payload.len());
        let mut payload = PrefixedPayload::with_capacity(total);
        let nonce = Nonce::new(&self.1, seq);
        let aad = make_tls12_aad(seq, message.typ, message.version, message.payload.len());
        payload.extend_from_slice(&nonce.0[GCM_FIXED_IV_BYTES..]);
        payload.extend_from_chunks(&message.payload);
        let mut tag = [0; TAG_BYTES];
        self.0
            .encrypt(&nonce.0, &aad, &mut payload.as_mut()[GCM_EXPLICIT_NONCE_BYTES..], &mut tag);
        payload.extend_from_slice(&tag);
        Ok(OutboundOpaqueMessage::new(message.typ, message.version, payload))
    }
    fn encrypted_payload_len(&self, payload_len: usize) -> usize {
        payload_len + GCM_TLS12_OVERHEAD
    }
}

struct GcmTls12Decrypter(Gcm, [u8; GCM_FIXED_IV_BYTES]);
impl MessageDecrypter for GcmTls12Decrypter {
    fn decrypt<'a>(&mut self, mut message: InboundOpaqueMessage<'a>, seq: u64) -> Result<InboundPlainMessage<'a>, Error> {
        let Some(plain) = message.payload.len().checked_sub(GCM_TLS12_OVERHEAD) else {
            return Err(Error::DecryptError);
        };
        let mut nonce = [0; NONCE_LEN];
        nonce[..GCM_FIXED_IV_BYTES].copy_from_slice(&self.1);
        nonce[GCM_FIXED_IV_BYTES..].copy_from_slice(&message.payload[..GCM_EXPLICIT_NONCE_BYTES]);
        let aad = make_tls12_aad(seq, message.typ, message.version, plain);
        let (_, cipher) = message.payload.split_at_mut(GCM_EXPLICIT_NONCE_BYTES);
        let (cipher, tag) = cipher.split_at_mut(plain);
        self.0.decrypt(&nonce, &aad, cipher, tag).map_err(|_| Error::DecryptError)?;
        if plain > MAX_FRAGMENT_BYTES {
            return Err(Error::PeerSentOversizedRecord);
        }
        Ok(message.into_plain_message_range(GCM_EXPLICIT_NONCE_BYTES..GCM_EXPLICIT_NONCE_BYTES + plain))
    }
}

fn gcm_iv(write_iv: &[u8], explicit: &[u8]) -> Iv {
    assert_eq!(write_iv.len(), GCM_FIXED_IV_BYTES, "tls 1.2 aes-gcm fixed iv");
    assert_eq!(explicit.len(), GCM_EXPLICIT_NONCE_BYTES, "tls 1.2 aes-gcm explicit nonce");
    let mut iv = [0; NONCE_LEN];
    iv[..GCM_FIXED_IV_BYTES].copy_from_slice(write_iv);
    iv[GCM_FIXED_IV_BYTES..].copy_from_slice(explicit);
    Iv::new(iv)
}

static SHA256: Hashing<hashing::Sha256> = Hashing::new(HashAlgorithm::SHA256, SHA256_OUTPUT_BYTES);
static SHA384: Hashing<hashing::Sha384> = Hashing::new(HashAlgorithm::SHA384, SHA384_OUTPUT_BYTES);
static HMAC_SHA256: Hmacing<hashing::Sha256> = Hmacing::new(SHA256_OUTPUT_BYTES);
static HMAC_SHA384: Hmacing<hashing::Sha384> = Hmacing::new(SHA384_OUTPUT_BYTES);

struct Hashing<H> {
    algorithm: HashAlgorithm,
    output_bytes: usize,
    _hash: PhantomData<fn() -> H>,
}
impl<H> Hashing<H> {
    const fn new(algorithm: HashAlgorithm, output_bytes: usize) -> Self {
        Self {
            algorithm,
            output_bytes,
            _hash: PhantomData,
        }
    }
}
impl<H: hashing::Hash + 'static> hash::Hash for Hashing<H>
where
    H::Context: Send + Sync + 'static,
{
    fn start(&self) -> Box<dyn hash::Context> {
        Box::new(HashCtx::<H>(H::new()))
    }
    fn hash(&self, data: &[u8]) -> hash::Output {
        hash::Output::new(H::hash(data).as_ref())
    }
    fn algorithm(&self) -> HashAlgorithm {
        self.algorithm
    }
    fn output_len(&self) -> usize {
        self.output_bytes
    }
}

struct HashCtx<H: hashing::Hash>(H::Context);
impl<H: hashing::Hash + 'static> hash::Context for HashCtx<H>
where
    H::Context: Send + Sync + 'static,
{
    fn fork_finish(&self) -> hash::Output {
        hash::Output::new(self.0.clone().finish().as_ref())
    }
    fn fork(&self) -> Box<dyn hash::Context> {
        Box::new(Self(self.0.clone()))
    }
    fn finish(self: Box<Self>) -> hash::Output {
        hash::Output::new(self.0.finish().as_ref())
    }
    fn update(&mut self, data: &[u8]) {
        self.0.update(data)
    }
}

struct Hmacing<H> {
    output_bytes: usize,
    _hash: PhantomData<fn() -> H>,
}
impl<H> Hmacing<H> {
    const fn new(output_bytes: usize) -> Self {
        Self {
            output_bytes,
            _hash: PhantomData,
        }
    }
}
impl<H: hashing::Hash + Clone + Send + Sync + 'static> crypto::hmac::Hmac for Hmacing<H>
where
    H::Context: Send + Sync + 'static,
{
    fn with_key(&self, key: &[u8]) -> Box<dyn crypto::hmac::Key> {
        Box::new(HmacKey {
            hmac: Hmac::<H>::new(key),
            output_bytes: self.output_bytes,
        })
    }
    fn hash_output_len(&self) -> usize {
        self.output_bytes
    }
}
struct HmacKey<H: hashing::Hash> {
    hmac: Hmac<H>,
    output_bytes: usize,
}
impl<H: hashing::Hash + Clone + Send + Sync + 'static> crypto::hmac::Key for HmacKey<H>
where
    H::Context: Send + Sync + 'static,
{
    fn sign_concat(&self, first: &[u8], middle: &[&[u8]], last: &[u8]) -> crypto::hmac::Tag {
        let mut hmac = self.hmac.clone();
        hmac.update(first);
        for part in middle {
            hmac.update(part)
        }
        hmac.update(last);
        crypto::hmac::Tag::new(hmac.finish().as_ref())
    }
    fn tag_len(&self) -> usize {
        self.output_bytes
    }
}

static KX_GROUPS: &[&dyn SupportedKxGroup] = &[&X25519Mlkem768Kx, &X25519Kx, &P256Kx, &P384Kx];

#[derive(Debug)]
struct X25519Kx;
#[derive(Debug)]
struct P256Kx;
#[derive(Debug)]
struct P384Kx;
#[derive(Debug)]
struct X25519Mlkem768Kx;

impl SupportedKxGroup for X25519Kx {
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, Error> {
        let private = x25519::PrivateKey::new_random().map_err(random_failed)?;
        let public = private.public_key().as_bytes().to_vec();
        Ok(Box::new(ActiveX25519 { private, public }))
    }
    fn name(&self) -> NamedGroup {
        NamedGroup::X25519
    }
    fn usable_for_version(&self, _: ProtocolVersion) -> bool {
        true
    }
}
struct ActiveX25519 {
    private: x25519::PrivateKey,
    public: Vec<u8>,
}
impl ActiveKeyExchange for ActiveX25519 {
    fn complete(self: Box<Self>, peer: &[u8]) -> Result<SharedSecret, Error> {
        let peer: [u8; X25519_SHARE_BYTES] = peer.try_into().map_err(invalid_share)?;
        let peer = x25519::PublicKey::from_array(&peer);
        Ok(SharedSecret::from(
            &self.private.diffie_hellman(&peer).map_err(invalid_share)?.0[..],
        ))
    }
    fn pub_key(&self) -> &[u8] {
        &self.public
    }
    fn group(&self) -> NamedGroup {
        NamedGroup::X25519
    }
}

impl SupportedKxGroup for P256Kx {
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, Error> {
        let private = p256::PrivateKey::new_random().map_err(random_failed)?;
        let public = private.public_key_uncompressed().to_vec();
        Ok(Box::new(ActiveP256 { private, public }))
    }
    fn name(&self) -> NamedGroup {
        NamedGroup::secp256r1
    }
    fn usable_for_version(&self, _: ProtocolVersion) -> bool {
        true
    }
}
struct ActiveP256 {
    private: p256::PrivateKey,
    public: Vec<u8>,
}
impl ActiveKeyExchange for ActiveP256 {
    fn complete(self: Box<Self>, peer: &[u8]) -> Result<SharedSecret, Error> {
        let peer = p256::PublicKey::from_x962_uncompressed(peer).map_err(invalid_share)?;
        Ok(SharedSecret::from(
            &self.private.diffie_hellman(&peer).map_err(invalid_share)?.0[..],
        ))
    }
    fn pub_key(&self) -> &[u8] {
        &self.public
    }
    fn group(&self) -> NamedGroup {
        NamedGroup::secp256r1
    }
}

impl SupportedKxGroup for P384Kx {
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, Error> {
        let private = p384::PrivateKey::new_random().map_err(random_failed)?;
        let public = private.public_key_uncompressed().to_vec();
        Ok(Box::new(ActiveP384 { private, public }))
    }
    fn name(&self) -> NamedGroup {
        NamedGroup::secp384r1
    }
    fn usable_for_version(&self, _: ProtocolVersion) -> bool {
        true
    }
}
struct ActiveP384 {
    private: p384::PrivateKey,
    public: Vec<u8>,
}
impl ActiveKeyExchange for ActiveP384 {
    fn complete(self: Box<Self>, peer: &[u8]) -> Result<SharedSecret, Error> {
        let peer = p384::PublicKey::from_x962_uncompressed(peer).map_err(invalid_share)?;
        Ok(SharedSecret::from(
            &self.private.diffie_hellman(&peer).map_err(invalid_share)?.0[..],
        ))
    }
    fn pub_key(&self) -> &[u8] {
        &self.public
    }
    fn group(&self) -> NamedGroup {
        NamedGroup::secp384r1
    }
}

impl X25519Mlkem768Kx {
    fn split(peer: &[u8], post_quantum_bytes: usize) -> Result<(&[u8], &[u8]), Error> {
        if peer.len() < post_quantum_bytes + X25519_SHARE_BYTES {
            return Err(INVALID_KEY_SHARE);
        }
        Ok(peer.split_at(post_quantum_bytes))
    }
}

impl SupportedKxGroup for X25519Mlkem768Kx {
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, Error> {
        let classical = X25519Kx.start()?;
        let decap = mlkem768::DecapKey::generate().map_err(random_failed)?;
        let encap_key = decap.encapsulation_key();
        let encap_bytes = encap_key.as_bytes();
        let mut public = Vec::with_capacity(MLKEM768_ENCAPSULATION_KEY_BYTES + X25519_SHARE_BYTES);
        public.extend_from_slice(&encap_bytes);
        public.extend_from_slice(classical.pub_key());
        Ok(Box::new(ActiveHybrid {
            classical,
            decapsulation: decap,
            public,
        }))
    }
    fn start_and_complete(&self, peer: &[u8]) -> Result<CompletedKeyExchange, Error> {
        let (post_quantum, classical_share) = Self::split(peer, MLKEM768_ENCAPSULATION_KEY_BYTES)?;
        let classical = X25519Kx.start()?;
        let classical = CompletedKeyExchange {
            group: NamedGroup::X25519,
            pub_key: classical.pub_key().to_vec(),
            secret: classical.complete(classical_share)?,
        };
        let encap_bytes: [u8; MLKEM768_ENCAPSULATION_KEY_BYTES] = post_quantum.try_into().map_err(invalid_share)?;
        let encapsulation = mlkem768::EncapKey::from_bytes(&encap_bytes).map_err(invalid_share)?;
        let (shared, ciphertext) = encapsulation.encaps().map_err(|_| Error::FailedToGetRandomBytes)?;
        Ok(CompletedKeyExchange {
            group: NamedGroup::X25519MLKEM768,
            pub_key: [ciphertext.as_ref(), &classical.pub_key[..]].concat(),
            secret: SharedSecret::from([shared.as_ref().as_slice(), classical.secret.secret_bytes()].concat()),
        })
    }
    fn name(&self) -> NamedGroup {
        NamedGroup::X25519MLKEM768
    }
    fn usable_for_version(&self, version: ProtocolVersion) -> bool {
        version == ProtocolVersion::TLSv1_3
    }
}

struct ActiveHybrid {
    classical: Box<dyn ActiveKeyExchange>,
    decapsulation: mlkem768::DecapKey,
    public: Vec<u8>,
}
impl ActiveKeyExchange for ActiveHybrid {
    fn complete(self: Box<Self>, peer: &[u8]) -> Result<SharedSecret, Error> {
        let (post_quantum, classical) = X25519Mlkem768Kx::split(peer, MLKEM768_CIPHERTEXT_BYTES)?;
        let classical = self.classical.complete(classical)?;
        let ciphertext: [u8; MLKEM768_CIPHERTEXT_BYTES] = post_quantum.try_into().map_err(invalid_share)?;
        let shared = self.decapsulation.decaps(&mlkem768::Ciphertext::from(ciphertext));
        Ok(SharedSecret::from([shared.as_ref().as_slice(), classical.secret_bytes()].concat()))
    }
    fn hybrid_component(&self) -> Option<(NamedGroup, &[u8])> {
        Some((self.classical.group(), self.classical.pub_key()))
    }
    fn complete_hybrid_component(self: Box<Self>, peer: &[u8]) -> Result<SharedSecret, Error> {
        self.classical.complete(peer)
    }
    fn pub_key(&self) -> &[u8] {
        &self.public
    }
    fn group(&self) -> NamedGroup {
        NamedGroup::X25519MLKEM768
    }
}

#[derive(Debug)]
struct P256Keys;
impl KeyProvider for P256Keys {
    fn load_private_key(&self, key: PrivateKeyDer<'static>) -> Result<Arc<dyn sign::SigningKey>, Error> {
        let key = match key {
            PrivateKeyDer::Pkcs8(k) => SigningKey::<P256>::from_pkcs8_der(k.secret_pkcs8_der()),
            PrivateKeyDer::Sec1(k) => SigningKey::<P256>::from_sec1_der(k.secret_sec1_der()),
            _ => return Err(Error::General("only ECDSA P-256 server keys are supported".to_owned())),
        }
        .map_err(|e| Error::General(format!("not an ECDSA P-256 key: {e:?}")))?;
        Ok(Arc::new(EcdsaP256(Arc::new(key))))
    }
}

#[derive(Clone)]
struct EcdsaP256(Arc<SigningKey<P256>>);
impl fmt::Debug for EcdsaP256 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EcdsaP256").finish_non_exhaustive()
    }
}
impl sign::SigningKey for EcdsaP256 {
    fn choose_scheme(&self, schemes: &[SignatureScheme]) -> Option<Box<dyn sign::Signer>> {
        schemes
            .contains(&SignatureScheme::ECDSA_NISTP256_SHA256)
            .then(|| Box::new(self.clone()) as Box<dyn sign::Signer>)
    }
    fn algorithm(&self) -> SignatureAlgorithm {
        SignatureAlgorithm::ECDSA
    }
    fn public_key(&self) -> Option<SubjectPublicKeyInfoDer<'static>> {
        let mut buffer = [0; SPKI_BYTES_MAX];
        let spki = self.0.to_spki_der(&mut buffer).ok()?;
        Some(SubjectPublicKeyInfoDer::from(spki.to_vec()))
    }
}
impl sign::Signer for EcdsaP256 {
    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, Error> {
        let mut buffer = [0; SIGNATURE_BYTES_MAX];
        let signature = self
            .0
            .sign_asn1::<hashing::Sha256>(&[message], &mut buffer)
            .map_err(|e| Error::General(format!("signing failed: {e:?}")))?;
        Ok(signature.to_vec())
    }
    fn scheme(&self) -> SignatureScheme {
        SignatureScheme::ECDSA_NISTP256_SHA256
    }
}

type Check = fn(&[u8], &[u8], &[u8]) -> Result<(), graviola::Error>;
struct VerifyAlg {
    name: &'static str,
    key: AlgorithmIdentifier,
    signature: AlgorithmIdentifier,
    check: Check,
}
impl fmt::Debug for VerifyAlg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name)
    }
}
impl SignatureVerificationAlgorithm for VerifyAlg {
    fn public_key_alg_id(&self) -> AlgorithmIdentifier {
        self.key
    }
    fn signature_alg_id(&self) -> AlgorithmIdentifier {
        self.signature
    }
    fn verify_signature(&self, public_key: &[u8], message: &[u8], signature: &[u8]) -> Result<(), InvalidSignature> {
        (self.check)(public_key, message, signature).map_err(|_| InvalidSignature)
    }
}

fn p256_key(pk: &[u8]) -> Result<VerifyingKey<P256>, graviola::Error> {
    p256::PublicKey::from_x962_uncompressed(pk).map(|public_key| VerifyingKey { public_key })
}
fn p384_key(pk: &[u8]) -> Result<VerifyingKey<P384>, graviola::Error> {
    p384::PublicKey::from_x962_uncompressed(pk).map(|public_key| VerifyingKey { public_key })
}

static VERIFY_ALGORITHMS: WebPkiSupportedAlgorithms = WebPkiSupportedAlgorithms {
    all: &[
        ECDSA_P256_SHA512,
        ECDSA_P256_SHA384,
        ECDSA_P256_SHA256,
        ECDSA_P384_SHA512,
        ECDSA_P384_SHA384,
        ECDSA_P384_SHA256,
        ED25519_ALG,
        RSA_PSS_SHA512,
        RSA_PSS_SHA384,
        RSA_PSS_SHA256,
        RSA_PKCS1_SHA512,
        RSA_PKCS1_SHA384,
        RSA_PKCS1_SHA256,
    ],
    mapping: &[
        (SignatureScheme::ECDSA_NISTP256_SHA256, &[ECDSA_P256_SHA256, ECDSA_P384_SHA256]),
        (SignatureScheme::ECDSA_NISTP384_SHA384, &[ECDSA_P384_SHA384, ECDSA_P256_SHA384]),
        (SignatureScheme::ED25519, &[ED25519_ALG]),
        (SignatureScheme::RSA_PSS_SHA512, &[RSA_PSS_SHA512]),
        (SignatureScheme::RSA_PSS_SHA384, &[RSA_PSS_SHA384]),
        (SignatureScheme::RSA_PSS_SHA256, &[RSA_PSS_SHA256]),
        (SignatureScheme::RSA_PKCS1_SHA512, &[RSA_PKCS1_SHA512]),
        (SignatureScheme::RSA_PKCS1_SHA384, &[RSA_PKCS1_SHA384]),
        (SignatureScheme::RSA_PKCS1_SHA256, &[RSA_PKCS1_SHA256]),
    ],
};

static ECDSA_P256_SHA256: &dyn SignatureVerificationAlgorithm = &VerifyAlg {
    name: "ECDSA_P256_SHA256",
    key: alg_id::ECDSA_P256,
    signature: alg_id::ECDSA_SHA256,
    check: |k, m, s| p256_key(k)?.verify_asn1::<hashing::Sha256>(&[m], s),
};
static ECDSA_P256_SHA384: &dyn SignatureVerificationAlgorithm = &VerifyAlg {
    name: "ECDSA_P256_SHA384",
    key: alg_id::ECDSA_P256,
    signature: alg_id::ECDSA_SHA384,
    check: |k, m, s| p256_key(k)?.verify_asn1::<hashing::Sha384>(&[m], s),
};
static ECDSA_P256_SHA512: &dyn SignatureVerificationAlgorithm = &VerifyAlg {
    name: "ECDSA_P256_SHA512",
    key: alg_id::ECDSA_P256,
    signature: alg_id::ECDSA_SHA512,
    check: |k, m, s| p256_key(k)?.verify_asn1::<hashing::Sha512>(&[m], s),
};
static ECDSA_P384_SHA256: &dyn SignatureVerificationAlgorithm = &VerifyAlg {
    name: "ECDSA_P384_SHA256",
    key: alg_id::ECDSA_P384,
    signature: alg_id::ECDSA_SHA256,
    check: |k, m, s| p384_key(k)?.verify_asn1::<hashing::Sha256>(&[m], s),
};
static ECDSA_P384_SHA384: &dyn SignatureVerificationAlgorithm = &VerifyAlg {
    name: "ECDSA_P384_SHA384",
    key: alg_id::ECDSA_P384,
    signature: alg_id::ECDSA_SHA384,
    check: |k, m, s| p384_key(k)?.verify_asn1::<hashing::Sha384>(&[m], s),
};
static ECDSA_P384_SHA512: &dyn SignatureVerificationAlgorithm = &VerifyAlg {
    name: "ECDSA_P384_SHA512",
    key: alg_id::ECDSA_P384,
    signature: alg_id::ECDSA_SHA512,
    check: |k, m, s| p384_key(k)?.verify_asn1::<hashing::Sha512>(&[m], s),
};
static ED25519_ALG: &dyn SignatureVerificationAlgorithm = &VerifyAlg {
    name: "ED25519",
    key: alg_id::ED25519,
    signature: alg_id::ED25519,
    check: |k, m, s| Ed25519VerifyingKey::from_bytes(k)?.verify(s, m),
};
static RSA_PSS_SHA256: &dyn SignatureVerificationAlgorithm = &VerifyAlg {
    name: "RSA_PSS_SHA256",
    key: alg_id::RSA_ENCRYPTION,
    signature: alg_id::RSA_PSS_SHA256,
    check: |k, m, s| rsa::VerifyingKey::from_pkcs1_der(k)?.verify_pss_sha256(s, m),
};
static RSA_PSS_SHA384: &dyn SignatureVerificationAlgorithm = &VerifyAlg {
    name: "RSA_PSS_SHA384",
    key: alg_id::RSA_ENCRYPTION,
    signature: alg_id::RSA_PSS_SHA384,
    check: |k, m, s| rsa::VerifyingKey::from_pkcs1_der(k)?.verify_pss_sha384(s, m),
};
static RSA_PSS_SHA512: &dyn SignatureVerificationAlgorithm = &VerifyAlg {
    name: "RSA_PSS_SHA512",
    key: alg_id::RSA_ENCRYPTION,
    signature: alg_id::RSA_PSS_SHA512,
    check: |k, m, s| rsa::VerifyingKey::from_pkcs1_der(k)?.verify_pss_sha512(s, m),
};
static RSA_PKCS1_SHA256: &dyn SignatureVerificationAlgorithm = &VerifyAlg {
    name: "RSA_PKCS1_SHA256",
    key: alg_id::RSA_ENCRYPTION,
    signature: alg_id::RSA_PKCS1_SHA256,
    check: |k, m, s| rsa::VerifyingKey::from_pkcs1_der(k)?.verify_pkcs1_sha256(s, m),
};
static RSA_PKCS1_SHA384: &dyn SignatureVerificationAlgorithm = &VerifyAlg {
    name: "RSA_PKCS1_SHA384",
    key: alg_id::RSA_ENCRYPTION,
    signature: alg_id::RSA_PKCS1_SHA384,
    check: |k, m, s| rsa::VerifyingKey::from_pkcs1_der(k)?.verify_pkcs1_sha384(s, m),
};
static RSA_PKCS1_SHA512: &dyn SignatureVerificationAlgorithm = &VerifyAlg {
    name: "RSA_PKCS1_SHA512",
    key: alg_id::RSA_ENCRYPTION,
    signature: alg_id::RSA_PKCS1_SHA512,
    check: |k, m, s| rsa::VerifyingKey::from_pkcs1_der(k)?.verify_pkcs1_sha512(s, m),
};

use rustls::crypto::{CipherSuiteCommon, KeyExchangeAlgorithm, tls12::PrfUsingHmac, tls13::HkdfUsingHmac};
static TLS12_ECDSA_SCHEMES: &[SignatureScheme] = &[
    SignatureScheme::ED25519,
    SignatureScheme::ECDSA_NISTP521_SHA512,
    SignatureScheme::ECDSA_NISTP384_SHA384,
    SignatureScheme::ECDSA_NISTP256_SHA256,
];
static TLS12_RSA_SCHEMES: &[SignatureScheme] = &[
    SignatureScheme::RSA_PSS_SHA512,
    SignatureScheme::RSA_PSS_SHA384,
    SignatureScheme::RSA_PSS_SHA256,
    SignatureScheme::RSA_PKCS1_SHA512,
    SignatureScheme::RSA_PKCS1_SHA384,
    SignatureScheme::RSA_PKCS1_SHA256,
];

static SUITES: &[SupportedCipherSuite] = &[
    SupportedCipherSuite::Tls13(&Tls13CipherSuite {
        common: CipherSuiteCommon {
            suite: CipherSuite::TLS13_AES_128_GCM_SHA256,
            hash_provider: &SHA256,
            confidentiality_limit: AES_GCM_CONFIDENTIALITY_LIMIT,
        },
        hkdf_provider: &HkdfUsingHmac(&HMAC_SHA256),
        aead_alg: &AesGcmAlg(AES_128_KEY_BYTES),
        quic: None,
    }),
    SupportedCipherSuite::Tls13(&Tls13CipherSuite {
        common: CipherSuiteCommon {
            suite: CipherSuite::TLS13_AES_256_GCM_SHA384,
            hash_provider: &SHA384,
            confidentiality_limit: AES_GCM_CONFIDENTIALITY_LIMIT,
        },
        hkdf_provider: &HkdfUsingHmac(&HMAC_SHA384),
        aead_alg: &AesGcmAlg(AES_256_KEY_BYTES),
        quic: None,
    }),
    SupportedCipherSuite::Tls13(&Tls13CipherSuite {
        common: CipherSuiteCommon {
            suite: CipherSuite::TLS13_CHACHA20_POLY1305_SHA256,
            hash_provider: &SHA256,
            confidentiality_limit: CHACHA20_POLY1305_CONFIDENTIALITY_LIMIT,
        },
        hkdf_provider: &HkdfUsingHmac(&HMAC_SHA256),
        aead_alg: &ChaChaPoly,
        quic: None,
    }),
    SupportedCipherSuite::Tls12(&Tls12CipherSuite {
        common: CipherSuiteCommon {
            suite: CipherSuite::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256,
            hash_provider: &SHA256,
            confidentiality_limit: AES_GCM_CONFIDENTIALITY_LIMIT,
        },
        kx: KeyExchangeAlgorithm::ECDHE,
        sign: TLS12_ECDSA_SCHEMES,
        aead_alg: &AesGcmAlg(AES_128_KEY_BYTES),
        prf_provider: &PrfUsingHmac(&HMAC_SHA256),
    }),
    SupportedCipherSuite::Tls12(&Tls12CipherSuite {
        common: CipherSuiteCommon {
            suite: CipherSuite::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384,
            hash_provider: &SHA384,
            confidentiality_limit: AES_GCM_CONFIDENTIALITY_LIMIT,
        },
        kx: KeyExchangeAlgorithm::ECDHE,
        sign: TLS12_ECDSA_SCHEMES,
        aead_alg: &AesGcmAlg(AES_256_KEY_BYTES),
        prf_provider: &PrfUsingHmac(&HMAC_SHA384),
    }),
    SupportedCipherSuite::Tls12(&Tls12CipherSuite {
        common: CipherSuiteCommon {
            suite: CipherSuite::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256,
            hash_provider: &SHA256,
            confidentiality_limit: CHACHA20_POLY1305_CONFIDENTIALITY_LIMIT,
        },
        kx: KeyExchangeAlgorithm::ECDHE,
        sign: TLS12_ECDSA_SCHEMES,
        aead_alg: &ChaChaPoly,
        prf_provider: &PrfUsingHmac(&HMAC_SHA256),
    }),
    SupportedCipherSuite::Tls12(&Tls12CipherSuite {
        common: CipherSuiteCommon {
            suite: CipherSuite::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256,
            hash_provider: &SHA256,
            confidentiality_limit: AES_GCM_CONFIDENTIALITY_LIMIT,
        },
        kx: KeyExchangeAlgorithm::ECDHE,
        sign: TLS12_RSA_SCHEMES,
        aead_alg: &AesGcmAlg(AES_128_KEY_BYTES),
        prf_provider: &PrfUsingHmac(&HMAC_SHA256),
    }),
    SupportedCipherSuite::Tls12(&Tls12CipherSuite {
        common: CipherSuiteCommon {
            suite: CipherSuite::TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384,
            hash_provider: &SHA384,
            confidentiality_limit: AES_GCM_CONFIDENTIALITY_LIMIT,
        },
        kx: KeyExchangeAlgorithm::ECDHE,
        sign: TLS12_RSA_SCHEMES,
        aead_alg: &AesGcmAlg(AES_256_KEY_BYTES),
        prf_provider: &PrfUsingHmac(&HMAC_SHA384),
    }),
    SupportedCipherSuite::Tls12(&Tls12CipherSuite {
        common: CipherSuiteCommon {
            suite: CipherSuite::TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256,
            hash_provider: &SHA256,
            confidentiality_limit: CHACHA20_POLY1305_CONFIDENTIALITY_LIMIT,
        },
        kx: KeyExchangeAlgorithm::ECDHE,
        sign: TLS12_RSA_SCHEMES,
        aead_alg: &ChaChaPoly,
        prf_provider: &PrfUsingHmac(&HMAC_SHA256),
    }),
];
