//! The audit record: one per attempt, written before the value is used.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::item::ItemRef;
use crate::policy::{Action, Reason, Where, Who};

/// How an attempt ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The policy allowed it.
    Allowed,
    /// The person approved it on the sealed prompt.
    Approved,
    Denied(Reason),
}

impl Outcome {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "allowed" => Some(Outcome::Allowed),
            "approved" => Some(Outcome::Approved),
            _ => Reason::parse(text.strip_prefix("denied:")?).map(Outcome::Denied),
        }
    }

    pub fn is_allowed(&self) -> bool {
        !matches!(self, Outcome::Denied(_))
    }
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Outcome::Allowed => f.write_str("allowed"),
            Outcome::Approved => f.write_str("approved"),
            Outcome::Denied(reason) => write!(f, "denied:{reason}"),
        }
    }
}

impl Serialize for Outcome {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Outcome {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text).ok_or_else(|| serde::de::Error::custom(format!("no outcome: {text}")))
    }
}

/// One attempt, as it goes into the signed log.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// The asker's `now`.
    pub at: u64,
    pub who: Who,
    pub action: Action,
    /// The item, when the attempt named one that exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<ItemRef>,
    #[serde(default, rename = "where", skip_serializing_if = "Option::is_none")]
    pub target: Option<Where>,
    pub outcome: Outcome,
}

/// Where records go. Writing may fail; then the value is not used.
pub trait Audit: Send {
    /// Records one attempt. `scope` is the item's, for a sink that keeps a
    /// team's records in the team's log.
    fn record(&mut self, record: &Record, scope: Option<crate::item::Scope>) -> Result<(), String>;
}

/// Records kept in memory, for tests and for a shell that writes them on.
#[derive(Clone, Debug, Default)]
pub struct MemoryAudit {
    pub records: std::sync::Arc<std::sync::Mutex<Vec<Record>>>,
}

impl MemoryAudit {
    pub fn records(&self) -> Vec<Record> {
        self.records
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl Audit for MemoryAudit {
    fn record(
        &mut self,
        record: &Record,
        _scope: Option<crate::item::Scope>,
    ) -> Result<(), String> {
        self.records
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(record.clone());
        Ok(())
    }
}
