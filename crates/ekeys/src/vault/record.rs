//! What the vault writes into a log's payload: JSON, version 1. The log
//! encrypts it once more under the epoch key.

use serde::{Deserialize, Serialize};

use crate::audit;
use crate::item::{ItemId, Meta};

pub const VERSION: u8 = 1;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Record {
    /// One revision of one item: its metadata and its sealed value.
    Item {
        v: u8,
        id: ItemId,
        revision: u64,
        meta: Box<Meta>,
        /// The key id of the epoch the value is sealed under, hex.
        epoch: String,
        /// Hex.
        nonce: String,
        /// The ciphertext with its tag, hex.
        value: String,
    },
    /// One audit record.
    Audit { v: u8, record: audit::Record },
    /// Nothing: written to make the log rotate when no key is held by
    /// exactly the members.
    Epoch { v: u8 },
}

impl Record {
    pub fn encode(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("a record serialises")
    }

    /// `None` for what is no record of a version this vault reads.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let record: Self = serde_json::from_slice(bytes).ok()?;
        let v = match &record {
            Record::Item { v, .. } | Record::Audit { v, .. } | Record::Epoch { v } => *v,
        };
        (v == VERSION).then_some(record)
    }
}
