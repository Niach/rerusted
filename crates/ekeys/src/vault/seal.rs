//! Sealing one item's value: a key per item revision, XChaCha20-Poly1305.
//!
//! ```text
//! space item key = SHA-256("rerusted/keys/item/1"  epoch key  team  id  revision)
//! local item key = SHA-256("rerusted/keys/local/1" device seed  id  revision)
//! associated     = "rerusted/keys/value/1"  team (zeros for local)  id  revision  kind
//! ```
//!
//! The id is its UTF-8 bytes, the revision a u64 big-endian, the kind one
//! byte ([`Kind::byte`]). Vectors: `tests/vectors/vault-v1.txt`.

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::item::{Kind, Value};

const ITEM_CONTEXT: &[u8] = b"rerusted/keys/item/1";
const LOCAL_CONTEXT: &[u8] = b"rerusted/keys/local/1";
const VALUE_CONTEXT: &[u8] = b"rerusted/keys/value/1";

/// The team field of a local item's associated data.
pub const NO_TEAM: [u8; 32] = [0; 32];

pub type ItemKey = Zeroizing<[u8; 32]>;

pub fn item_key(epoch: &[u8; 32], team: &[u8; 32], id: &str, revision: u64) -> ItemKey {
    Zeroizing::new(
        Sha256::new()
            .chain_update(ITEM_CONTEXT)
            .chain_update(epoch)
            .chain_update(team)
            .chain_update(id.as_bytes())
            .chain_update(revision.to_be_bytes())
            .finalize()
            .into(),
    )
}

pub fn local_key(seed: &[u8; 32], id: &str, revision: u64) -> ItemKey {
    Zeroizing::new(
        Sha256::new()
            .chain_update(LOCAL_CONTEXT)
            .chain_update(seed)
            .chain_update(id.as_bytes())
            .chain_update(revision.to_be_bytes())
            .finalize()
            .into(),
    )
}

fn associated(team: &[u8; 32], id: &str, revision: u64, kind: Kind) -> Vec<u8> {
    [
        VALUE_CONTEXT,
        team,
        id.as_bytes(),
        &revision.to_be_bytes(),
        &[kind.byte()],
    ]
    .concat()
}

pub fn nonce() -> [u8; 24] {
    let mut nonce = [0u8; 24];
    getrandom::fill(&mut nonce).expect("the system has a random source");
    nonce
}

pub struct Sealed<'a> {
    pub team: &'a [u8; 32],
    pub id: &'a str,
    pub revision: u64,
    pub kind: Kind,
}

impl Sealed<'_> {
    pub fn seal(&self, key: &ItemKey, nonce: &[u8; 24], value: &Value) -> Vec<u8> {
        XChaCha20Poly1305::new((&**key).into())
            .encrypt(
                &XNonce::from(*nonce),
                Payload {
                    msg: value.expose(),
                    aad: &associated(self.team, self.id, self.revision, self.kind),
                },
            )
            .expect("a value fits the cipher's limit")
    }

    /// `None` when the text does not open under this key and these fields.
    pub fn open(&self, key: &ItemKey, nonce: &[u8; 24], text: &[u8]) -> Option<Value> {
        XChaCha20Poly1305::new((&**key).into())
            .decrypt(
                &XNonce::from(*nonce),
                Payload {
                    msg: text,
                    aad: &associated(self.team, self.id, self.revision, self.kind),
                },
            )
            .ok()
            .map(Value::new)
    }
}
