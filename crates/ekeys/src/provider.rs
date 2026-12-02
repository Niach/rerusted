//! The provider interface: `get`, `put`, `list`, `watch`. One to one with
//! the WIT world in `wit/ekeys.wit`, so a provider can later be native,
//! WASM or an MCP server behind the same calls.
//!
//! Only the core calls `get`, inside a checked operation. A provider keeps
//! values sealed where it can and hands each one out as a fresh [`Value`].

use std::collections::BTreeMap;
use std::fmt;

use crate::item::{Draft, ItemId, Meta, Scope, Value, check_shape};

/// What a provider is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Info {
    /// Unique among the providers of one core: `vault`, `keepassxc`, …
    pub id: String,
    /// For people.
    pub name: String,
    pub writable: bool,
    /// Whether it holds items of the scope `local`, `user`, and of which
    /// teams.
    pub scopes: Scopes,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Scopes {
    pub local: bool,
    pub user: bool,
    /// `None`: any team; otherwise these.
    pub teams: Option<Vec<teamlog::TeamId>>,
}

impl Scopes {
    pub fn holds(&self, scope: &Scope) -> bool {
        match scope {
            Scope::Local => self.local,
            Scope::User => self.user,
            Scope::Team(team) => self.teams.as_ref().is_none_or(|teams| teams.contains(team)),
        }
    }
}

/// A put: a new item when `id` is `None`, otherwise the next revision of
/// that item.
#[derive(Debug)]
pub struct Put {
    pub id: Option<ItemId>,
    pub draft: Draft,
    pub now: u64,
}

/// What changed in a provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    Added(Meta),
    Updated(Meta),
    Removed(ItemId),
}

/// The changes after a cursor, and the cursor to ask from next.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Watch {
    pub changes: Vec<Change>,
    pub cursor: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProviderError {
    NotFound,
    ReadOnly,
    /// The provider does not hold this scope.
    Scope,
    /// The value does not fit the kind.
    Shape,
    /// Locked, unreachable, refused: the provider says why.
    Unavailable(String),
}

impl fmt::Display for ProviderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => f.write_str("no such item"),
            Self::ReadOnly => f.write_str("the provider is read-only"),
            Self::Scope => f.write_str("the provider does not hold that scope"),
            Self::Shape => f.write_str("the value does not fit the kind"),
            Self::Unavailable(why) => write!(f, "unavailable: {why}"),
        }
    }
}

impl std::error::Error for ProviderError {}

pub trait Provider: Send {
    fn info(&self) -> Info;

    /// Metadata of every item. No values.
    fn list(&self) -> Result<Vec<Meta>, ProviderError>;

    /// The value of one item.
    fn get(&self, id: &ItemId) -> Result<Value, ProviderError>;

    fn put(&mut self, put: Put) -> Result<Meta, ProviderError>;

    /// What changed since `cursor`; 0 is the beginning.
    fn watch(&mut self, cursor: u64) -> Result<Watch, ProviderError>;

    /// The metadata of one item.
    fn meta(&self, id: &ItemId) -> Result<Meta, ProviderError> {
        self.list()?
            .into_iter()
            .find(|meta| &meta.id == id)
            .ok_or(ProviderError::NotFound)
    }
}

/// Validates a put against what is held: the scope, the shape, and for a
/// new revision that the item exists. Returns the next revision.
pub fn next_revision(info: &Info, put: &Put, held: Option<&Meta>) -> Result<u64, ProviderError> {
    if !info.writable {
        return Err(ProviderError::ReadOnly);
    }
    if !info.scopes.holds(&put.draft.scope) {
        return Err(ProviderError::Scope);
    }
    check_shape(put.draft.kind, &put.draft.value).map_err(|_| ProviderError::Shape)?;
    match (&put.id, held) {
        (None, _) => Ok(1),
        (Some(_), None) => Err(ProviderError::NotFound),
        (Some(_), Some(meta)) if meta.scope != put.draft.scope => Err(ProviderError::Scope),
        (Some(_), Some(meta)) => Ok(meta.revision + 1),
    }
}

/// Items in memory and nowhere else: for tests, and for a CI job's secrets
/// that live as long as the job. Values are zeroed when replaced or
/// dropped.
pub struct Memory {
    id: String,
    items: BTreeMap<ItemId, (Meta, Value)>,
    journal: Vec<Change>,
}

impl Memory {
    pub fn new(id: &str) -> Self {
        Self {
            id: id.to_owned(),
            items: BTreeMap::new(),
            journal: Vec::new(),
        }
    }
}

impl Provider for Memory {
    fn info(&self) -> Info {
        Info {
            id: self.id.clone(),
            name: "Memory".to_owned(),
            writable: true,
            scopes: Scopes {
                local: true,
                user: true,
                teams: None,
            },
        }
    }

    fn list(&self) -> Result<Vec<Meta>, ProviderError> {
        Ok(self.items.values().map(|(meta, _)| meta.clone()).collect())
    }

    fn get(&self, id: &ItemId) -> Result<Value, ProviderError> {
        let (_, value) = self.items.get(id).ok_or(ProviderError::NotFound)?;
        Ok(value.duplicate())
    }

    fn put(&mut self, put: Put) -> Result<Meta, ProviderError> {
        let held = put
            .id
            .as_ref()
            .and_then(|id| self.items.get(id))
            .map(|(meta, _)| meta);
        let revision = next_revision(&self.info(), &put, held)?;
        let id = put.id.clone().unwrap_or_else(ItemId::random);
        let meta = put.draft.meta(&self.id, id.clone(), revision, put.now);
        self.journal.push(if revision == 1 {
            Change::Added(meta.clone())
        } else {
            Change::Updated(meta.clone())
        });
        self.items.insert(id, (meta.clone(), put.draft.value));
        Ok(meta)
    }

    fn watch(&mut self, cursor: u64) -> Result<Watch, ProviderError> {
        let from = usize::try_from(cursor)
            .unwrap_or(usize::MAX)
            .min(self.journal.len());
        Ok(Watch {
            changes: self.journal[from..].to_vec(),
            cursor: self.journal.len() as u64,
        })
    }
}
