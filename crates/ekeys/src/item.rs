//! The item model: metadata, which anyone allowed may list, and one secret
//! [`Value`], which never leaves the core but through a checked operation.

use std::fmt;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::SigningKey;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use teamlog::TeamId;
use zeroize::Zeroizing;

use crate::hex;

/// What an item is. The value's shape and the operations follow from it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// A password; the user name is in the metadata.
    Login,
    /// An API or access token.
    Token,
    /// An Ed25519 seed used by the ssh-agent.
    SshKey,
    /// An Ed25519 seed for signing commits, releases, packages.
    SigningKey,
    /// The shared secret of a TOTP generator.
    Totp,
    /// Free text.
    Note,
}

impl Kind {
    pub const ALL: [Kind; 6] = [
        Kind::Login,
        Kind::Token,
        Kind::SshKey,
        Kind::SigningKey,
        Kind::Totp,
        Kind::Note,
    ];

    /// The byte that stands for the kind in sealed values.
    pub fn byte(self) -> u8 {
        match self {
            Kind::Login => 0,
            Kind::Token => 1,
            Kind::SshKey => 2,
            Kind::SigningKey => 3,
            Kind::Totp => 4,
            Kind::Note => 5,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Login => "login",
            Kind::Token => "token",
            Kind::SshKey => "ssh_key",
            Kind::SigningKey => "signing_key",
            Kind::Totp => "totp",
            Kind::Note => "note",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == text)
    }

    /// Whether the value is an Ed25519 seed that signs and is never handed
    /// out by `use` or `present`.
    pub fn is_key(self) -> bool {
        matches!(self, Kind::SshKey | Kind::SigningKey)
    }
}

/// Where an item lives and to whom it replicates (spec 02, "Scopes").
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Scope {
    /// This device only.
    Local,
    /// The user's devices.
    User,
    /// The devices of the team's members.
    Team(TeamId),
}

impl Scope {
    /// `local`, `user` or `team`, without the team.
    pub fn name(&self) -> &'static str {
        match self {
            Scope::Local => "local",
            Scope::User => "user",
            Scope::Team(_) => "team",
        }
    }
}

impl Serialize for Scope {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Scope::Local => serializer.serialize_str("local"),
            Scope::User => serializer.serialize_str("user"),
            Scope::Team(team) => {
                use serde::ser::SerializeMap;
                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_entry("team", &hex::encode(&team.0))?;
                map.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for Scope {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Name(String),
            Team { team: String },
        }
        match Raw::deserialize(deserializer)? {
            Raw::Name(name) if name == "local" => Ok(Scope::Local),
            Raw::Name(name) if name == "user" => Ok(Scope::User),
            Raw::Name(name) => Err(serde::de::Error::custom(format!("unknown scope {name}"))),
            Raw::Team { team } => hex::decode_array(&team)
                .map(|bytes| Scope::Team(TeamId(bytes)))
                .ok_or_else(|| serde::de::Error::custom("a team is 32 bytes in hex")),
        }
    }
}

/// An item's id, unique within its provider.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ItemId(pub String);

impl ItemId {
    /// 16 random bytes in hex.
    pub fn random() -> Self {
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes).expect("the system has a random source");
        Self(hex::encode(&bytes))
    }
}

/// An item anywhere: its provider and its id there. Written `provider/id`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ItemRef {
    pub provider: String,
    pub id: ItemId,
}

impl fmt::Display for ItemRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.provider, self.id.0)
    }
}

impl ItemRef {
    pub fn parse(text: &str) -> Option<Self> {
        let (provider, id) = text.split_once('/')?;
        Some(Self {
            provider: provider.to_owned(),
            id: ItemId(id.to_owned()),
        })
    }
}

impl Serialize for ItemRef {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for ItemRef {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text).ok_or_else(|| serde::de::Error::custom("an item is provider/id"))
    }
}

/// The hash of a TOTP generator.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Algorithm {
    Sha1,
    Sha256,
    Sha512,
}

/// A TOTP generator's parameters (RFC 6238). Not secret.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TotpParams {
    pub digits: u32,
    /// Seconds per step.
    pub period: u64,
    pub algorithm: Algorithm,
}

impl Default for TotpParams {
    fn default() -> Self {
        Self {
            digits: 6,
            period: 30,
            algorithm: Algorithm::Sha1,
        }
    }
}

/// What `list` returns about an item. Never a value.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Meta {
    pub id: ItemId,
    pub provider: String,
    pub name: String,
    pub kind: Kind,
    pub scope: Scope,
    /// Host globs the item is bound to; empty: not bound to hosts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hosts: Vec<String>,
    /// Normalised git remote globs the item is bound to.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remotes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    /// The public key of an SSH or signing key, `ssh-ed25519 AAAA…`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub totp: Option<TotpParams>,
    /// From 1, one more with every put.
    pub revision: u64,
    /// The `now` of the last put.
    pub updated: u64,
}

impl Meta {
    pub fn item(&self) -> ItemRef {
        ItemRef {
            provider: self.provider.clone(),
            id: self.id.clone(),
        }
    }

    /// Whether the item is bound to hosts or remotes at all.
    pub fn is_bound(&self) -> bool {
        !self.hosts.is_empty() || !self.remotes.is_empty()
    }
}

/// A secret value: bytes that are zeroed when dropped, and that print,
/// serialise and compare as nothing. There is no `Clone`: a value exists
/// once, for one operation.
pub struct Value(Zeroizing<Vec<u8>>);

impl Value {
    pub fn new(bytes: Vec<u8>) -> Self {
        Self(Zeroizing::new(bytes))
    }

    pub fn text(text: &str) -> Self {
        Self::new(text.as_bytes().to_vec())
    }

    /// A new Ed25519 seed.
    pub fn generate_seed() -> Self {
        let mut seed = Zeroizing::new(vec![0u8; 32]);
        getrandom::fill(&mut seed).expect("the system has a random source");
        Self(seed)
    }

    /// A new password: 24 characters from letters, digits and a few signs.
    pub fn generate_password() -> Self {
        const ALPHABET: &[u8] =
            b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789-_.!@#%+=";
        let mut out = Zeroizing::new(Vec::with_capacity(24));
        let mut byte = [0u8; 1];
        while out.len() < 24 {
            getrandom::fill(&mut byte).expect("the system has a random source");
            // Rejection sampling: no bias towards the first characters.
            let limit = 256 - 256 % ALPHABET.len();
            if usize::from(byte[0]) < limit {
                out.push(ALPHABET[usize::from(byte[0]) % ALPHABET.len()]);
            }
        }
        byte.fill(0);
        Self(out)
    }

    pub fn expose(&self) -> &[u8] {
        &self.0
    }

    /// The value as text, when it is UTF-8.
    pub fn expose_str(&self) -> Option<&str> {
        std::str::from_utf8(&self.0).ok()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// A second copy, for a provider that has to hand out what it holds.
    pub fn duplicate(&self) -> Self {
        Self::new(self.0.to_vec())
    }

    /// The Ed25519 signing key of a seed value.
    pub(crate) fn signing_key(&self) -> Option<SigningKey> {
        let seed: &[u8; 32] = self.0.as_slice().try_into().ok()?;
        Some(SigningKey::from_bytes(seed))
    }
}

impl fmt::Debug for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Value(<redacted>)")
    }
}

/// Why a value does not fit its kind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShapeError {
    /// A login, token or note that is not UTF-8.
    NotText,
    /// An SSH or signing key that is not a 32-byte seed.
    NotSeed,
    Empty,
}

/// Checks that `value` has the shape `kind` needs.
pub fn check_shape(kind: Kind, value: &Value) -> Result<(), ShapeError> {
    if value.is_empty() {
        return Err(ShapeError::Empty);
    }
    match kind {
        Kind::Login | Kind::Token | Kind::Note if value.expose_str().is_none() => {
            Err(ShapeError::NotText)
        }
        Kind::SshKey | Kind::SigningKey if value.len() != 32 => Err(ShapeError::NotSeed),
        _ => Ok(()),
    }
}

/// The SSH wire blob of an Ed25519 public key: string "ssh-ed25519",
/// string key.
pub fn ssh_blob(public: &[u8; 32]) -> Vec<u8> {
    let mut blob = Vec::with_capacity(51);
    put_string(&mut blob, b"ssh-ed25519");
    put_string(&mut blob, public);
    blob
}

pub(crate) fn put_string(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(bytes);
}

/// The OpenSSH line of the public key of a seed value, `ssh-ed25519 AAAA…`.
pub fn ssh_public(value: &Value) -> Option<String> {
    let key = value.signing_key()?;
    let blob = ssh_blob(&key.verifying_key().to_bytes());
    Some(format!("ssh-ed25519 {}", STANDARD.encode(blob)))
}

/// What a consumer hands to `put`: everything but what the provider sets.
#[derive(Debug)]
pub struct Draft {
    pub name: String,
    pub kind: Kind,
    pub scope: Scope,
    pub hosts: Vec<String>,
    pub remotes: Vec<String>,
    pub labels: Vec<String>,
    pub username: Option<String>,
    pub totp: Option<TotpParams>,
    pub value: Value,
}

impl Draft {
    pub fn new(name: &str, kind: Kind, scope: Scope, value: Value) -> Self {
        Self {
            name: name.to_owned(),
            kind,
            scope,
            hosts: Vec::new(),
            remotes: Vec::new(),
            labels: Vec::new(),
            username: None,
            totp: (kind == Kind::Totp).then(TotpParams::default),
            value,
        }
    }

    /// The metadata this draft becomes in `provider` as `id`, revision and
    /// time given. The public key is derived from the value here.
    pub fn meta(&self, provider: &str, id: ItemId, revision: u64, now: u64) -> Meta {
        Meta {
            id,
            provider: provider.to_owned(),
            name: self.name.clone(),
            kind: self.kind,
            scope: self.scope,
            hosts: self.hosts.clone(),
            remotes: self
                .remotes
                .iter()
                .map(|remote| crate::policy::normalize_remote(remote))
                .collect(),
            labels: self.labels.clone(),
            username: self.username.clone(),
            public: if self.kind.is_key() {
                ssh_public(&self.value)
            } else {
                None
            },
            totp: if self.kind == Kind::Totp {
                Some(self.totp.unwrap_or_default())
            } else {
                None
            },
            revision,
            updated: now,
        }
    }

    /// A draft of `meta` with another value: for rotating and sharing.
    pub fn from_meta(meta: &Meta, value: Value) -> Self {
        Self {
            name: meta.name.clone(),
            kind: meta.kind,
            scope: meta.scope,
            hosts: meta.hosts.clone(),
            remotes: meta.remotes.clone(),
            labels: meta.labels.clone(),
            username: meta.username.clone(),
            totp: meta.totp,
            value,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_print_as_nothing() {
        let value = Value::text("hunter2");
        assert_eq!(format!("{value:?}"), "Value(<redacted>)");
    }

    #[test]
    fn passwords_are_new_each_time() {
        let a = Value::generate_password();
        let b = Value::generate_password();
        assert_eq!(a.len(), 24);
        assert!(a.expose_str().is_some());
        assert_ne!(a.expose(), b.expose());
    }

    #[test]
    fn shapes() {
        assert_eq!(check_shape(Kind::SshKey, &Value::generate_seed()), Ok(()));
        assert_eq!(
            check_shape(Kind::SshKey, &Value::text("x")),
            Err(ShapeError::NotSeed)
        );
        assert_eq!(
            check_shape(Kind::Token, &Value::new(vec![0xff])),
            Err(ShapeError::NotText)
        );
        assert_eq!(
            check_shape(Kind::Note, &Value::new(Vec::new())),
            Err(ShapeError::Empty)
        );
        assert_eq!(check_shape(Kind::Totp, &Value::new(vec![0xff])), Ok(()));
    }

    #[test]
    fn scopes_serialise() {
        let team = Scope::Team(TeamId([0xab; 32]));
        let json = serde_json::to_string(&team).unwrap();
        assert_eq!(json, format!("{{\"team\":\"{}\"}}", "ab".repeat(32)));
        assert_eq!(serde_json::from_str::<Scope>(&json).unwrap(), team);
        assert_eq!(
            serde_json::from_str::<Scope>("\"user\"").unwrap(),
            Scope::User
        );
    }
}
