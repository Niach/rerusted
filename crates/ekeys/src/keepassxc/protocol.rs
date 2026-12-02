//! KeePassXC's browser-integration protocol as pure functions over
//! strings: what to send and what an answer means. No I/O.
//!
//! Every message is one JSON object. `change-public-keys` is in the clear;
//! after it, the request and the answer are sealed with NaCl `crypto_box`
//! (X25519, XSalsa20-Poly1305) between this session's key and KeePassXC's.
//! A request carries nonce `n`, its answer `n + 1` (little-endian
//! increment), and the next request `n + 2`.

use std::fmt;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use crypto_box::aead::Aead;
use crypto_box::aead::generic_array::GenericArray;
use crypto_box::{PublicKey, SalsaBox, SecretKey};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use zeroize::{Zeroize, Zeroizing};

pub const NONCE: usize = 24;

/// KeePassXC's "no logins found": an empty answer, not a failure.
pub const NO_LOGINS_FOUND: u32 = 15;
/// KeePassXC's "database not opened": locked, or no database.
pub const DATABASE_NOT_OPENED: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// The transport failed.
    Transport(String),
    /// Not the JSON, field or base64 the protocol has.
    Malformed(String),
    /// The answer did not open, or carried the wrong nonce.
    Crypto,
    /// KeePassXC answered with an error code.
    Refused { code: u32, message: String },
    /// No association, or KeePassXC no longer knows it.
    NotAssociated,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Transport(why) => write!(f, "keepassxc: {why}"),
            Error::Malformed(why) => write!(f, "keepassxc: malformed message: {why}"),
            Error::Crypto => f.write_str("keepassxc: the answer did not open"),
            Error::Refused { code, message } => write!(f, "keepassxc: {message} ({code})"),
            Error::NotAssociated => f.write_str("keepassxc: not associated"),
        }
    }
}

impl std::error::Error for Error {}

fn b64(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}

fn unb64<const N: usize>(text: &str) -> Result<[u8; N], Error> {
    STANDARD
        .decode(text)
        .ok()
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or_else(|| Error::Malformed(format!("not {N} bytes of base64")))
}

/// Adds one to a nonce read as a little-endian number, as libsodium's
/// `sodium_increment` does.
pub fn increment(nonce: &mut [u8; NONCE]) {
    for byte in nonce.iter_mut() {
        *byte = byte.wrapping_add(1);
        if *byte != 0 {
            break;
        }
    }
}

/// What lets this client into one database: the name KeePassXC gave it
/// and the id key it stored for that name. The caller persists it; the
/// provider never writes it anywhere. Whoever holds it may ask for logins
/// while the database is open: keep it as secret as a password.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Association {
    pub id: String,
    /// The public half of the id key. The secret half is never used.
    #[serde(serialize_with = "key_out", deserialize_with = "key_in")]
    pub key: [u8; 32],
}

fn key_out<S: Serializer>(key: &[u8; 32], serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&b64(key))
}

fn key_in<'de, D: Deserializer<'de>>(deserializer: D) -> Result<[u8; 32], D::Error> {
    let text = Zeroizing::new(String::deserialize(deserializer)?);
    unb64(&text).map_err(serde::de::Error::custom)
}

impl Drop for Association {
    fn drop(&mut self) {
        self.key.zeroize();
    }
}

impl fmt::Debug for Association {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Association({}, <redacted>)", self.id)
    }
}

/// A new id key's public half, from a random secret that is dropped.
pub fn new_id_key() -> [u8; 32] {
    let mut secret = Zeroizing::new([0u8; 32]);
    getrandom::fill(secret.as_mut()).expect("the system has a random source");
    SecretKey::from_bytes(*secret).public_key().to_bytes()
}

/// A password that is zeroed when dropped and prints as nothing.
pub struct Secret(pub Zeroizing<String>);

impl<'de> Deserialize<'de> for Secret {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(|text| Secret(Zeroizing::new(text)))
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

/// One entry of a `get-logins` answer. KeePassXC sends more (group,
/// string fields, a current TOTP code); those are not read.
#[derive(Debug, Deserialize)]
pub struct Login {
    /// The entry's UUID, 32 hex digits.
    pub uuid: String,
    /// The entry's title.
    pub name: String,
    /// The user name.
    #[serde(default)]
    pub login: String,
    pub password: Secret,
}

/// A request sealed and ready to send.
pub struct Sealed {
    pub action: &'static str,
    pub text: String,
    /// The nonce the answer must carry.
    answer: [u8; NONCE],
}

/// The fields every answer may carry.
#[derive(Deserialize)]
struct Envelope {
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    nonce: Option<String>,
    #[serde(default, rename = "publicKey")]
    public_key: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default, rename = "errorCode")]
    error_code: Option<serde_json::Value>,
    #[serde(default)]
    success: Option<serde_json::Value>,
}

impl Envelope {
    fn parse(text: &str) -> Result<Self, Error> {
        serde_json::from_str(text).map_err(|error| Error::Malformed(error.to_string()))
    }

    /// The error KeePassXC answered with, if any.
    fn refusal(&self) -> Option<Error> {
        let code = match &self.error_code {
            None if self.error.is_none() => return None,
            None => 0,
            Some(serde_json::Value::Number(number)) => number.as_u64().unwrap_or(0) as u32,
            Some(serde_json::Value::String(text)) => text.parse().unwrap_or(0),
            Some(_) => 0,
        };
        Some(Error::Refused {
            code,
            message: self.error.clone().unwrap_or_default(),
        })
    }
}

fn successful(success: &Option<serde_json::Value>) -> bool {
    match success {
        Some(serde_json::Value::String(text)) => text == "true",
        Some(serde_json::Value::Bool(yes)) => *yes,
        _ => false,
    }
}

/// The `action` field of a message, to tell an answer from a notification
/// such as `database-locked`.
pub fn action_of(text: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct Action {
        action: Option<String>,
    }
    serde_json::from_str::<Action>(text).ok()?.action
}

/// One client's keys with KeePassXC: made for one connection, gone with it.
pub struct Session {
    secret: SecretKey,
    client_id: String,
    nonce: [u8; NONCE],
    shared: Option<SalsaBox>,
}

impl Session {
    /// A session from fixed keys: for fixtures.
    pub fn new(secret: [u8; 32], client_id: [u8; NONCE], nonce: [u8; NONCE]) -> Self {
        Self {
            secret: SecretKey::from_bytes(secret),
            client_id: b64(&client_id),
            nonce,
            shared: None,
        }
    }

    /// A session with a new random key, client id and first nonce.
    pub fn generate() -> Self {
        let mut secret = Zeroizing::new([0u8; 32]);
        let mut client_id = [0u8; NONCE];
        let mut nonce = [0u8; NONCE];
        for bytes in [secret.as_mut_slice(), &mut client_id, &mut nonce] {
            getrandom::fill(bytes).expect("the system has a random source");
        }
        Self::new(*secret, client_id, nonce)
    }

    pub fn public_key(&self) -> [u8; 32] {
        self.secret.public_key().to_bytes()
    }

    pub fn is_open(&self) -> bool {
        self.shared.is_some()
    }

    /// Takes this request's nonce and steps past the answer's.
    fn next_nonce(&mut self) -> ([u8; NONCE], [u8; NONCE]) {
        let request = self.nonce;
        let mut answer = request;
        increment(&mut answer);
        self.nonce = answer;
        increment(&mut self.nonce);
        (request, answer)
    }

    /// The `change-public-keys` request, in the clear.
    pub fn change_public_keys(&mut self) -> Sealed {
        #[derive(Serialize)]
        struct Request<'a> {
            action: &'a str,
            #[serde(rename = "publicKey")]
            public_key: String,
            nonce: String,
            #[serde(rename = "clientID")]
            client_id: &'a str,
        }
        let (request, answer) = self.next_nonce();
        let text = serde_json::to_string(&Request {
            action: "change-public-keys",
            public_key: b64(&self.public_key()),
            nonce: b64(&request),
            client_id: &self.client_id,
        })
        .expect("serialises");
        Sealed {
            action: "change-public-keys",
            text,
            answer,
        }
    }

    /// Reads KeePassXC's public key from the answer to `change-public-keys`.
    pub fn accept_public_key(&mut self, sent: &Sealed, answer: &str) -> Result<(), Error> {
        let envelope = Envelope::parse(answer)?;
        if let Some(refusal) = envelope.refusal() {
            return Err(refusal);
        }
        if !successful(&envelope.success) {
            return Err(Error::Malformed("no success".into()));
        }
        let nonce: [u8; NONCE] = unb64(envelope.nonce.as_deref().unwrap_or_default())?;
        if nonce != sent.answer {
            return Err(Error::Crypto);
        }
        let key: [u8; 32] = unb64(envelope.public_key.as_deref().unwrap_or_default())?;
        self.shared = Some(SalsaBox::new(&PublicKey::from_bytes(key), &self.secret));
        Ok(())
    }

    /// Seals `message` (whose `action` field must be `action`) into a
    /// request. The plaintext is zeroed after sealing.
    pub fn seal(
        &mut self,
        action: &'static str,
        message: &impl Serialize,
    ) -> Result<Sealed, Error> {
        #[derive(Serialize)]
        struct Request<'a> {
            action: &'a str,
            message: String,
            nonce: String,
            #[serde(rename = "clientID")]
            client_id: &'a str,
        }
        let plain = Zeroizing::new(serde_json::to_vec(message).expect("serialises"));
        let (request, answer) = self.next_nonce();
        let shared = self.shared.as_ref().ok_or(Error::Crypto)?;
        let sealed = shared
            .encrypt(GenericArray::from_slice(&request), plain.as_slice())
            .map_err(|_| Error::Crypto)?;
        let text = serde_json::to_string(&Request {
            action,
            message: b64(&sealed),
            nonce: b64(&request),
            client_id: &self.client_id,
        })
        .expect("serialises");
        Ok(Sealed {
            action,
            text,
            answer,
        })
    }

    /// Opens the answer to `sent`: checks its nonce outside and inside and
    /// that it says `success`, then reads it as `T`. The plaintext is
    /// zeroed after reading.
    pub fn open<T: DeserializeOwned>(&self, sent: &Sealed, answer: &str) -> Result<T, Error> {
        let envelope = Envelope::parse(answer)?;
        if let Some(refusal) = envelope.refusal() {
            return Err(refusal);
        }
        let (Some(message), Some(nonce)) = (&envelope.message, &envelope.nonce) else {
            return Err(Error::Malformed("no message".into()));
        };
        let nonce: [u8; NONCE] = unb64(nonce)?;
        if nonce != sent.answer {
            return Err(Error::Crypto);
        }
        let sealed = STANDARD
            .decode(message)
            .map_err(|_| Error::Malformed("message is not base64".into()))?;
        let shared = self.shared.as_ref().ok_or(Error::Crypto)?;
        let plain = Zeroizing::new(
            shared
                .decrypt(GenericArray::from_slice(&nonce), sealed.as_slice())
                .map_err(|_| Error::Crypto)?,
        );
        #[derive(Deserialize)]
        struct Inner {
            nonce: Option<String>,
            success: Option<serde_json::Value>,
        }
        let inner: Inner =
            serde_json::from_slice(&plain).map_err(|error| Error::Malformed(error.to_string()))?;
        if inner.nonce.as_deref() != Some(b64(&nonce).as_str()) {
            return Err(Error::Crypto);
        }
        if !successful(&inner.success) {
            return Err(Error::Malformed("no success".into()));
        }
        serde_json::from_slice(&plain).map_err(|error| Error::Malformed(error.to_string()))
    }
}

/// The plaintext of `associate`: this session's key and the new id key.
#[derive(Serialize)]
pub struct Associate {
    pub action: &'static str,
    pub key: String,
    #[serde(rename = "idKey")]
    pub id_key: String,
}

/// The plaintext of `test-associate`.
#[derive(Serialize)]
pub struct TestAssociate<'a> {
    pub action: &'static str,
    pub id: &'a str,
    pub key: String,
}

#[derive(Serialize)]
pub struct KeyRef<'a> {
    pub id: &'a str,
    pub key: String,
}

/// The plaintext of `get-logins`.
#[derive(Serialize)]
pub struct GetLogins<'a> {
    pub action: &'static str,
    pub url: &'a str,
    pub keys: Vec<KeyRef<'a>>,
}

/// The answer to `associate` and `test-associate`.
#[derive(Deserialize)]
pub struct Associated {
    pub id: String,
}

/// The answer to `get-logins`.
#[derive(Deserialize)]
pub struct Logins {
    #[serde(default)]
    pub entries: Vec<Login>,
}

impl Session {
    pub fn associate(&mut self, id_key: &[u8; 32]) -> Result<Sealed, Error> {
        let message = Associate {
            action: "associate",
            key: b64(&self.public_key()),
            id_key: b64(id_key),
        };
        self.seal("associate", &message)
    }

    pub fn test_associate(&mut self, association: &Association) -> Result<Sealed, Error> {
        let message = TestAssociate {
            action: "test-associate",
            id: &association.id,
            key: b64(&association.key),
        };
        self.seal("test-associate", &message)
    }

    pub fn get_logins(&mut self, url: &str, association: &Association) -> Result<Sealed, Error> {
        let message = GetLogins {
            action: "get-logins",
            url,
            keys: vec![KeyRef {
                id: &association.id,
                key: b64(&association.key),
            }],
        };
        self.seal("get-logins", &message)
    }

    /// The logins of a `get-logins` answer; "no logins found" is none.
    pub fn logins(&self, sent: &Sealed, answer: &str) -> Result<Vec<Login>, Error> {
        match self.open::<Logins>(sent, answer) {
            Ok(logins) => Ok(logins.entries),
            Err(Error::Refused {
                code: NO_LOGINS_FOUND,
                ..
            }) => Ok(Vec::new()),
            Err(error) => Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nonces_increment_little_endian() {
        let mut nonce = [0u8; NONCE];
        nonce[0] = 0xff;
        increment(&mut nonce);
        assert_eq!(&nonce[..2], &[0, 1]);
        let mut full = [0xff; NONCE];
        increment(&mut full);
        assert_eq!(full, [0; NONCE]);
    }

    #[test]
    fn associations_round_trip_and_print_as_nothing() {
        let association = Association {
            id: "ekeys".into(),
            key: [7; 32],
        };
        let json = serde_json::to_string(&association).unwrap();
        assert_eq!(
            json,
            format!("{{\"id\":\"ekeys\",\"key\":\"{}\"}}", b64(&[7; 32]))
        );
        assert_eq!(
            serde_json::from_str::<Association>(&json).unwrap(),
            association
        );
        assert_eq!(format!("{association:?}"), "Association(ekeys, <redacted>)");
    }

    #[test]
    fn errors_are_read_as_numbers_or_strings() {
        let a = Envelope::parse(r#"{"action":"x","error":"No logins found","errorCode":"15"}"#)
            .unwrap();
        let b = Envelope::parse(r#"{"action":"x","error":"Locked","errorCode":1}"#).unwrap();
        assert!(matches!(a.refusal(), Some(Error::Refused { code: 15, .. })));
        assert!(matches!(b.refusal(), Some(Error::Refused { code: 1, .. })));
    }
}
