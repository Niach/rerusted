//! The local vault: the default provider, end-to-end encrypted, P2P only.
//!
//! - A `user` item lives in the user space: a team of the signed team log
//!   (`identity`) whose members are the user's own devices. A `team` item
//!   lives in that team's log. A `local` item stays on this device.
//! - The epoch keys of a space are the log's team keys: sealed per device
//!   with HPKE, rotated when a device is removed. Each item revision has
//!   its own key derived from the epoch key ([`seal`]); a local item's from
//!   the device seed.
//! - What the log keeps decrypted in memory is the vault's [`record`]s:
//!   metadata and the value's ciphertext. Values are opened for one `get`
//!   and handed out as a [`Value`] that is zeroed when dropped.
//! - Sync is the log's: [`LocalVault::heights`], [`LocalVault::entries_after`]
//!   and [`LocalVault::ingest`] over any transport. No server is needed; one
//!   that relays entries sees ciphertext only, names included.

pub mod record;
pub mod seal;

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};

use identity::Replica;
use identity::rules::KeyId;
use teamlog::{DeviceId, Entry, Role, TeamId, TeamLog};

use crate::audit::{self, Audit};
use crate::hex;
use crate::item::{ItemId, Meta, Scope, Value};
use crate::provider::{Change, Info, Provider, ProviderError, Put, Scopes, Watch, next_revision};
use record::Record;
use seal::Sealed;

/// The provider id of the local vault.
pub const ID: &str = "vault";

/// The value of a future that is ready at once, as all of `Replica`'s are.
fn now<T>(future: impl Future<Output = T>) -> T {
    match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("a replica's future is always ready"),
    }
}

fn log_error(error: identity::Error) -> ProviderError {
    ProviderError::Unavailable(error.to_string())
}

/// One item revision as a space's log holds it.
#[derive(Clone)]
struct Stored {
    meta: Meta,
    epoch: KeyId,
    nonce: [u8; 24],
    value: Vec<u8>,
    /// Who wrote it, and their payload number: the tie-breakers.
    author: DeviceId,
    n: u64,
}

struct LocalItem {
    meta: Meta,
    nonce: [u8; 24],
    value: Vec<u8>,
}

struct State {
    replica: Replica,
    user: Option<TeamId>,
    teams: BTreeSet<TeamId>,
    local: BTreeMap<ItemId, LocalItem>,
    local_audit: Vec<audit::Record>,
    /// Entries this device appended that no transport has taken yet.
    outbox: Vec<Entry>,
    journal: Vec<Change>,
    /// Items a removed device could read, which this device re-sealed:
    /// their values are to be rotated.
    exposed: BTreeSet<ItemId>,
}

/// The local vault. Cheap to clone: clones share one state, so one can be
/// the core's provider and another its audit sink.
#[derive(Clone)]
pub struct LocalVault(Arc<Mutex<State>>);

impl LocalVault {
    /// A vault over `replica`, which has announced itself. It holds no space
    /// yet: see [`LocalVault::create_user_space`] and
    /// [`LocalVault::join_user_space`].
    pub fn new(replica: Replica) -> Self {
        Self(Arc::new(Mutex::new(State {
            replica,
            user: None,
            teams: BTreeSet::new(),
            local: BTreeMap::new(),
            local_audit: Vec::new(),
            outbox: Vec::new(),
            journal: Vec::new(),
            exposed: BTreeSet::new(),
        })))
    }

    /// A vault from the device seed and every entry and proof it held, with
    /// the spaces it was in. Local items are not in the log and do not come
    /// back.
    pub fn restore(
        seed: [u8; 32],
        entries: Vec<Entry>,
        proofs: Vec<Vec<u8>>,
        user: Option<TeamId>,
        teams: impl IntoIterator<Item = TeamId>,
    ) -> Result<Self, ProviderError> {
        let replica = Replica::restore(seed, entries, proofs).map_err(log_error)?;
        let vault = Self::new(replica);
        {
            let mut state = vault.lock();
            state.user = user;
            state.teams.extend(teams);
            let snapshot = state.snapshot();
            state.journal = snapshot.into_values().map(Change::Added).collect();
        }
        Ok(vault)
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn device(&self) -> DeviceId {
        self.lock().replica.device()
    }

    /// The device seed, for whatever keeps it at rest (TPM later).
    pub fn seed(&self) -> [u8; 32] {
        self.lock().replica.seed()
    }

    pub fn user_space(&self) -> Option<TeamId> {
        self.lock().user
    }

    pub fn team_spaces(&self) -> Vec<TeamId> {
        self.lock().teams.iter().copied().collect()
    }

    /// Publishes this device's certificate chain, so that its user's other
    /// devices can let it in.
    pub fn certify(&self, chain: &[u8]) -> Result<(), ProviderError> {
        let mut state = self.lock();
        let entries = state.replica.certify(chain).map_err(log_error)?;
        state.outbox.extend(entries);
        Ok(())
    }

    /// Makes the user space, with this device as its only member: on the
    /// user's first device.
    pub fn create_user_space(&self) -> Result<TeamId, ProviderError> {
        let mut state = self.lock();
        let (team, entries) = now(state.replica.create_team()).map_err(log_error)?;
        state.outbox.extend(entries);
        state.user = Some(team);
        Ok(team)
    }

    /// Takes `team` as the user space: on a device another of the user's
    /// devices let in.
    pub fn join_user_space(&self, team: TeamId) {
        self.mutate(|state| {
            state.user = Some(team);
            Ok(())
        })
        .expect("joining fails never");
    }

    /// Holds the items of `team` from now on.
    pub fn add_team_space(&self, team: TeamId) {
        self.mutate(|state| {
            state.teams.insert(team);
            Ok(())
        })
        .expect("adding fails never");
    }

    /// Makes a new team, with this device as its owner, and holds its items.
    /// Who else is in it is the team log's business: see
    /// [`LocalVault::add_member`].
    pub fn create_team_space(&self) -> Result<TeamId, ProviderError> {
        let mut state = self.lock();
        let (team, entries) = now(state.replica.create_team()).map_err(log_error)?;
        state.outbox.extend(entries);
        state.teams.insert(team);
        Ok(team)
    }

    /// Adds a device to a team space as a member.
    pub fn add_member(&self, team: TeamId, device: DeviceId) -> Result<(), ProviderError> {
        let mut state = self.lock();
        let entries =
            now(state.replica.add_member(team, device, Role::Member)).map_err(log_error)?;
        state.outbox.extend(entries);
        Ok(())
    }

    /// Lets another device of this user's into the user space.
    pub fn admit_device(&self, device: DeviceId) -> Result<(), ProviderError> {
        let mut state = self.lock();
        let team = state.user.ok_or(ProviderError::Scope)?;
        let entries = state
            .replica
            .admit(team, device, Role::Admin)
            .map_err(log_error)?;
        state.outbox.extend(entries);
        Ok(())
    }

    /// Takes one of this user's devices out of the user space. The log
    /// rotates the epoch; every item is re-sealed under the new one and
    /// marked exposed. Returns the re-sealed items.
    pub fn revoke_device(&self, device: DeviceId) -> Result<Vec<ItemId>, ProviderError> {
        self.mutate(|state| {
            let team = state.user.ok_or(ProviderError::Scope)?;
            let entries = state.replica.revoke(team, device).map_err(log_error)?;
            state.outbox.extend(entries);
            state.reseal(team)
        })
    }

    /// Removes a member from a team space, rotates and re-seals likewise.
    pub fn remove_member(
        &self,
        team: TeamId,
        device: DeviceId,
    ) -> Result<Vec<ItemId>, ProviderError> {
        self.mutate(|state| {
            let entries = now(state.replica.remove_member(team, device)).map_err(log_error)?;
            state.outbox.extend(entries);
            state.reseal(team)
        })
    }

    /// Re-seals the items of a space that are sealed under an older epoch
    /// than the current one: after a removal another device made.
    pub fn reseal(&self, team: TeamId) -> Result<Vec<ItemId>, ProviderError> {
        self.mutate(|state| state.reseal(team))
    }

    /// Items a removed device could read. Their values are to be rotated.
    pub fn exposed(&self) -> Vec<ItemId> {
        self.lock().exposed.iter().cloned().collect()
    }

    /// The entries appended here since the last call, for a transport.
    pub fn take_outbox(&self) -> Vec<Entry> {
        std::mem::take(&mut self.lock().outbox)
    }

    pub fn heights(&self) -> BTreeMap<DeviceId, u64> {
        now(self.lock().replica.heights()).expect("heights fail never")
    }

    pub fn entries_after(&self, device: DeviceId, from: u64) -> Vec<Entry> {
        now(self.lock().replica.entries_after(device, from)).expect("entries fail never")
    }

    /// Every entry held, for a store at rest.
    pub fn entries(&self) -> Vec<Entry> {
        self.lock().replica.entries()
    }

    pub fn proofs(&self) -> Vec<Vec<u8>> {
        self.lock().replica.proofs()
    }

    /// Takes an entry from another device.
    pub fn ingest(&self, entry: Entry) -> Result<(), ProviderError> {
        self.mutate(|state| {
            let (_, reaction) = now(state.replica.ingest(entry)).map_err(log_error)?;
            state.outbox.extend(reaction);
            Ok(())
        })
    }

    /// The audit records of a scope, as this device holds them: a space's
    /// from its log, in the log's order; local ones from this device.
    pub fn audit_log(&self, scope: Scope) -> Vec<(Option<DeviceId>, audit::Record)> {
        let state = self.lock();
        let team = match scope {
            Scope::Local => {
                return state
                    .local_audit
                    .iter()
                    .map(|record| (None, record.clone()))
                    .collect();
            }
            Scope::User => state.user,
            Scope::Team(team) => Some(team),
        };
        let Some(team) = team else {
            return Vec::new();
        };
        state
            .records(team)
            .into_iter()
            .filter_map(|(author, _, record)| match record {
                Record::Audit { record, .. } => Some((Some(author), record)),
                _ => None,
            })
            .collect()
    }

    /// Runs `change` and journals what it changed in the items.
    fn mutate<R>(
        &self,
        change: impl FnOnce(&mut State) -> Result<R, ProviderError>,
    ) -> Result<R, ProviderError> {
        let mut state = self.lock();
        let before = state.snapshot();
        let result = change(&mut state);
        let after = state.snapshot();
        for (id, meta) in &after {
            match before.get(id) {
                None => state.journal.push(Change::Added(meta.clone())),
                Some(old) if old != meta => state.journal.push(Change::Updated(meta.clone())),
                Some(_) => {}
            }
        }
        for id in before.keys() {
            if !after.contains_key(id) {
                state.journal.push(Change::Removed(id.clone()));
            }
        }
        result
    }
}

impl State {
    fn scope_of(&self, team: TeamId) -> Scope {
        if Some(team) == self.user {
            Scope::User
        } else {
            Scope::Team(team)
        }
    }

    fn team_of(&self, scope: &Scope) -> Result<TeamId, ProviderError> {
        match scope {
            Scope::Local => Err(ProviderError::Scope),
            Scope::User => self.user.ok_or(ProviderError::Scope),
            Scope::Team(team) if self.teams.contains(team) && Some(*team) != self.user => Ok(*team),
            Scope::Team(_) => Err(ProviderError::Scope),
        }
    }

    fn spaces(&self) -> Vec<TeamId> {
        self.user.iter().chain(&self.teams).copied().collect()
    }

    /// The vault's records in a space's log, in the log's order.
    fn records(&self, team: TeamId) -> Vec<(DeviceId, u64, Record)> {
        now(self.replica.history(team))
            .unwrap_or_default()
            .into_iter()
            .filter_map(|payload| {
                let record = Record::decode(&payload.data)?;
                Some((payload.author, payload.n, record))
            })
            .collect()
    }

    /// The winning revision of every item of a space: the highest
    /// revision, then the lower author, then the later payload.
    fn items(&self, team: TeamId) -> BTreeMap<ItemId, Stored> {
        let scope = self.scope_of(team);
        let mut items: BTreeMap<ItemId, Stored> = BTreeMap::new();
        for (author, n, record) in self.records(team) {
            let Record::Item {
                id,
                revision,
                mut meta,
                epoch,
                nonce,
                value,
                ..
            } = record
            else {
                continue;
            };
            let (Some(epoch), Some(nonce), Some(value)) = (
                hex::decode_array(&epoch),
                hex::decode_array(&nonce),
                hex::decode(&value),
            ) else {
                continue;
            };
            // What the record says about where it is counts for nothing.
            meta.id = id.clone();
            meta.provider = ID.to_owned();
            meta.scope = scope;
            meta.revision = revision;
            let stored = Stored {
                meta: *meta,
                epoch: KeyId(epoch),
                nonce,
                value,
                author,
                n,
            };
            let rank = |s: &Stored| (s.meta.revision, Reverse(s.author), s.n);
            match items.get(&id) {
                Some(held) if rank(held) >= rank(&stored) => {}
                _ => {
                    items.insert(id, stored);
                }
            }
        }
        items
    }

    fn snapshot(&self) -> BTreeMap<ItemId, Meta> {
        let mut all: BTreeMap<ItemId, Meta> = self
            .local
            .iter()
            .map(|(id, item)| (id.clone(), item.meta.clone()))
            .collect();
        for team in self.spaces() {
            all.extend(self.items(team).into_iter().map(|(id, s)| (id, s.meta)));
        }
        all
    }

    fn find(&self, id: &ItemId) -> Option<(TeamId, Stored)> {
        self.spaces()
            .into_iter()
            .find_map(|team| Some((team, self.items(team).remove(id)?)))
    }

    fn write(&mut self, team: TeamId, record: &Record) -> Result<(), ProviderError> {
        let entries = now(self.replica.write(team, &record.encode())).map_err(log_error)?;
        self.outbox.extend(entries);
        Ok(())
    }

    /// The current epoch of a space and its key. When no key is held by
    /// exactly the members, an empty record makes the log rotate first.
    fn epoch(&mut self, team: TeamId) -> Result<(KeyId, [u8; 32]), ProviderError> {
        let current = |state: &Self| {
            let id = state.replica.team(team)?.current_key()?;
            Some((id, state.replica.team_key(team, id)?))
        };
        if let Some(epoch) = current(self) {
            return Ok(epoch);
        }
        self.write(team, &Record::Epoch { v: record::VERSION })?;
        current(self).ok_or(ProviderError::Unavailable("no epoch key".to_owned()))
    }

    /// Writes one revision of an item into a space.
    fn write_item(&mut self, team: TeamId, meta: Meta, value: &Value) -> Result<(), ProviderError> {
        let (epoch, epoch_key) = self.epoch(team)?;
        let key = seal::item_key(&epoch_key, &team.0, &meta.id.0, meta.revision);
        let nonce = seal::nonce();
        let sealed = Sealed {
            team: &team.0,
            id: &meta.id.0,
            revision: meta.revision,
            kind: meta.kind,
        }
        .seal(&key, &nonce, value);
        let record = Record::Item {
            v: record::VERSION,
            id: meta.id.clone(),
            revision: meta.revision,
            meta: Box::new(meta),
            epoch: hex::encode(&epoch.0),
            nonce: hex::encode(&nonce),
            value: hex::encode(&sealed),
        };
        self.write(team, &record)
    }

    fn open(&self, team: TeamId, stored: &Stored) -> Result<Value, ProviderError> {
        let epoch_key = self
            .replica
            .team_key(team, stored.epoch)
            .ok_or_else(|| ProviderError::Unavailable("the epoch key is not held".to_owned()))?;
        let key = seal::item_key(&epoch_key, &team.0, &stored.meta.id.0, stored.meta.revision);
        Sealed {
            team: &team.0,
            id: &stored.meta.id.0,
            revision: stored.meta.revision,
            kind: stored.meta.kind,
        }
        .open(&key, &stored.nonce, &stored.value)
        .ok_or_else(|| ProviderError::Unavailable("the value does not open".to_owned()))
    }

    fn open_local(&self, item: &LocalItem) -> Result<Value, ProviderError> {
        let key = seal::local_key(&self.replica.seed(), &item.meta.id.0, item.meta.revision);
        Sealed {
            team: &seal::NO_TEAM,
            id: &item.meta.id.0,
            revision: item.meta.revision,
            kind: item.meta.kind,
        }
        .open(&key, &item.nonce, &item.value)
        .ok_or_else(|| ProviderError::Unavailable("the value does not open".to_owned()))
    }

    fn reseal(&mut self, team: TeamId) -> Result<Vec<ItemId>, ProviderError> {
        let (current, _) = self.epoch(team)?;
        let mut resealed = Vec::new();
        for (id, stored) in self.items(team) {
            if stored.epoch == current {
                continue;
            }
            let value = self.open(team, &stored)?;
            let mut meta = stored.meta.clone();
            meta.revision += 1;
            self.write_item(team, meta, &value)?;
            self.exposed.insert(id.clone());
            resealed.push(id);
        }
        Ok(resealed)
    }
}

impl Provider for LocalVault {
    fn info(&self) -> Info {
        let state = self.lock();
        Info {
            id: ID.to_owned(),
            name: "Local vault".to_owned(),
            writable: true,
            scopes: Scopes {
                local: true,
                user: state.user.is_some(),
                teams: Some(state.teams.iter().copied().collect()),
            },
        }
    }

    fn list(&self) -> Result<Vec<Meta>, ProviderError> {
        Ok(self.lock().snapshot().into_values().collect())
    }

    fn meta(&self, id: &ItemId) -> Result<Meta, ProviderError> {
        let state = self.lock();
        if let Some(item) = state.local.get(id) {
            return Ok(item.meta.clone());
        }
        state
            .find(id)
            .map(|(_, stored)| stored.meta)
            .ok_or(ProviderError::NotFound)
    }

    fn get(&self, id: &ItemId) -> Result<Value, ProviderError> {
        let state = self.lock();
        if let Some(item) = state.local.get(id) {
            return state.open_local(item);
        }
        let (team, stored) = state.find(id).ok_or(ProviderError::NotFound)?;
        state.open(team, &stored)
    }

    fn put(&mut self, put: Put) -> Result<Meta, ProviderError> {
        let info = self.info();
        self.mutate(|state| {
            let held = put.id.as_ref().and_then(|id| match state.local.get(id) {
                Some(item) => Some(item.meta.clone()),
                None => state.find(id).map(|(_, stored)| stored.meta),
            });
            let revision = next_revision(&info, &put, held.as_ref())?;
            let id = put.id.clone().unwrap_or_else(ItemId::random);
            let meta = put.draft.meta(ID, id.clone(), revision, put.now);
            if put.draft.scope == Scope::Local {
                let key = seal::local_key(&state.replica.seed(), &id.0, revision);
                let nonce = seal::nonce();
                let value = Sealed {
                    team: &seal::NO_TEAM,
                    id: &id.0,
                    revision,
                    kind: meta.kind,
                }
                .seal(&key, &nonce, &put.draft.value);
                state.local.insert(
                    id,
                    LocalItem {
                        meta: meta.clone(),
                        nonce,
                        value,
                    },
                );
            } else {
                let team = state.team_of(&put.draft.scope)?;
                state.write_item(team, meta.clone(), &put.draft.value)?;
            }
            Ok(meta)
        })
    }

    fn watch(&mut self, cursor: u64) -> Result<Watch, ProviderError> {
        let state = self.lock();
        let from = usize::try_from(cursor)
            .unwrap_or(usize::MAX)
            .min(state.journal.len());
        Ok(Watch {
            changes: state.journal[from..].to_vec(),
            cursor: state.journal.len() as u64,
        })
    }
}

impl Audit for LocalVault {
    /// A team item's record goes into the team's log, a user item's into the
    /// user space; a local item's stays on this device, and so does every
    /// record while there is no user space.
    fn record(&mut self, record: &audit::Record, scope: Option<Scope>) -> Result<(), String> {
        let mut state = self.lock();
        let team = match scope {
            Some(Scope::Local) => None,
            Some(Scope::Team(team)) if state.teams.contains(&team) => Some(team),
            _ => state.user,
        };
        match team {
            None => {
                state.local_audit.push(record.clone());
                Ok(())
            }
            Some(team) => state
                .write(
                    team,
                    &Record::Audit {
                        v: record::VERSION,
                        record: record.clone(),
                    },
                )
                .map_err(|error| error.to_string()),
        }
    }
}
