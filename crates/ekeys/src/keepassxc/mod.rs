//! The KeePassXC provider, read-only: logins from a running KeePassXC
//! through its browser-integration protocol, the one KeePassXC-Browser
//! speaks.
//!
//! The protocol has no "list all": `list` asks for the logins of each host
//! the provider is configured with. An item's id is the entry's UUID, its
//! kind `login`, its hosts the configured hosts KeePassXC returned it for,
//! its scope `local`. `watch` polls and diffs. `put` is `read_only`.
//!
//! The association (the name KeePassXC gave this client and its id key)
//! is the caller's to persist: [`KeePassXc::associate`] returns it, and
//! [`KeePassXc::with_association`] takes it back. The provider writes
//! nothing anywhere.

pub mod protocol;
pub mod transport;

use std::collections::BTreeMap;
use std::sync::Mutex;

use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::item::{ItemId, Kind, Meta, Scope, Value};
use crate::provider::{Change, Info, Provider, ProviderError, Put, Scopes, Watch};
pub use protocol::{Association, Error, Session};
#[cfg(unix)]
pub use transport::Socket;
pub use transport::{SOCKET_NAME, Transport, socket_path};

/// How many notifications may come before an answer.
const NOTIFICATIONS: usize = 16;

/// What the provider asks KeePassXC about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// The provider's id in the core, `keepassxc` by default.
    pub id: String,
    /// The hosts whose logins `list` shows. Asked for as `https://<host>`.
    pub hosts: Vec<String>,
}

impl Config {
    pub fn new(hosts: &[&str]) -> Self {
        Self {
            id: "keepassxc".to_owned(),
            hosts: hosts.iter().map(|host| (*host).to_owned()).collect(),
        }
    }
}

/// An item as last seen, and a salted hash of what else could change.
struct Seen {
    meta: Meta,
    print: [u8; 32],
}

type Sessions = Box<dyn FnMut() -> Session + Send>;

struct State<T> {
    transport: T,
    sessions: Sessions,
    session: Option<Session>,
    association: Option<Association>,
    seen: BTreeMap<ItemId, Seen>,
    journal: Vec<Change>,
    /// Salts the hash of a password in `Seen`. In memory only.
    salt: Zeroizing<[u8; 32]>,
}

pub struct KeePassXc<T: Transport> {
    config: Config,
    state: Mutex<State<T>>,
}

impl<T: Transport> KeePassXc<T> {
    /// A provider over `transport`, with a new random session per
    /// connection.
    pub fn new(config: Config, transport: T) -> Self {
        Self::with_sessions(config, transport, Session::generate)
    }

    /// A provider whose sessions come from `sessions`: for fixtures.
    pub fn with_sessions(
        config: Config,
        transport: T,
        sessions: impl FnMut() -> Session + Send + 'static,
    ) -> Self {
        let mut salt = Zeroizing::new([0u8; 32]);
        getrandom::fill(salt.as_mut()).expect("the system has a random source");
        Self {
            config,
            state: Mutex::new(State {
                transport,
                sessions: Box::new(sessions),
                session: None,
                association: None,
                seen: BTreeMap::new(),
                journal: Vec::new(),
                salt,
            }),
        }
    }

    /// Uses an association the caller kept from an earlier `associate`.
    pub fn with_association(self, association: Association) -> Self {
        self.lock().association = Some(association);
        self
    }

    /// The association in use, for the caller to persist.
    pub fn association(&self) -> Option<Association> {
        self.lock().association.clone()
    }

    /// Asks KeePassXC to associate this client with the open database,
    /// with a new id key. KeePassXC asks the person to confirm and name
    /// it; the call waits for that. Returns the association for the
    /// caller to persist, and uses it from now on.
    pub fn associate(&self) -> Result<Association, ProviderError> {
        self.associate_with(protocol::new_id_key())
    }

    /// [`Self::associate`] with a given id key (its public half).
    pub fn associate_with(&self, id_key: [u8; 32]) -> Result<Association, ProviderError> {
        let mut state = self.lock();
        let result = state.associate(id_key);
        state.settle(result).map_err(unavailable)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State<T>> {
        // A panic while holding the lock leaves nothing half-written that
        // matters: the session is dropped below on any error.
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

fn unavailable(error: Error) -> ProviderError {
    ProviderError::Unavailable(error.to_string())
}

impl<T: Transport> State<T> {
    /// Drops the session after any failure, so the next call starts anew.
    fn settle<R>(&mut self, result: Result<R, Error>) -> Result<R, Error> {
        if result.is_err() {
            self.session = None;
            self.transport.reset();
        }
        result
    }

    /// Sends `sealed` and returns the answer to it, skipping notifications.
    fn exchange(&mut self, sealed: &protocol::Sealed) -> Result<String, Error> {
        self.transport
            .send(&sealed.text)
            .map_err(Error::Transport)?;
        for _ in 0..NOTIFICATIONS {
            let message = self.transport.receive().map_err(Error::Transport)?;
            if protocol::action_of(&message).as_deref() == Some(sealed.action) {
                return Ok(message);
            }
        }
        Err(Error::Transport("no answer".into()))
    }

    /// A session with keys exchanged.
    fn open(&mut self) -> Result<(), Error> {
        if self.session.as_ref().is_some_and(Session::is_open) {
            return Ok(());
        }
        let mut session = (self.sessions)();
        let sent = session.change_public_keys();
        let answer = self.exchange(&sent)?;
        session.accept_public_key(&sent, &answer)?;
        self.session = Some(session);
        Ok(())
    }

    /// An open session that KeePassXC knows the association of.
    fn connect(&mut self) -> Result<(), Error> {
        if self.session.as_ref().is_some_and(Session::is_open) {
            return Ok(());
        }
        let association = self.association.clone().ok_or(Error::NotAssociated)?;
        self.open()?;
        let session = self.session.as_mut().expect("opened");
        let sent = session.test_associate(&association)?;
        let answer = self.exchange(&sent)?;
        let session = self.session.as_ref().expect("opened");
        match session.open::<protocol::Associated>(&sent, &answer) {
            Ok(_) => Ok(()),
            Err(Error::Refused { code: 8, .. }) => Err(Error::NotAssociated),
            Err(error) => Err(error),
        }
    }

    fn associate(&mut self, id_key: [u8; 32]) -> Result<Association, Error> {
        self.open()?;
        let session = self.session.as_mut().expect("opened");
        let sent = session.associate(&id_key)?;
        let answer = self.exchange(&sent)?;
        let session = self.session.as_ref().expect("opened");
        let associated: protocol::Associated = session.open(&sent, &answer)?;
        let association = Association {
            id: associated.id,
            key: id_key,
        };
        self.association = Some(association.clone());
        Ok(association)
    }

    fn logins(&mut self, host: &str) -> Result<Vec<protocol::Login>, Error> {
        self.connect()?;
        let association = self.association.clone().ok_or(Error::NotAssociated)?;
        let url = format!("https://{host}");
        let session = self.session.as_mut().expect("connected");
        let sent = session.get_logins(&url, &association)?;
        let answer = self.exchange(&sent)?;
        self.session
            .as_ref()
            .expect("connected")
            .logins(&sent, &answer)
    }

    fn print(&self, login: &protocol::Login) -> [u8; 32] {
        let mut hash = Sha256::new();
        hash.update(self.salt.as_slice());
        hash.update(login.password.0.as_bytes());
        hash.finalize().into()
    }

    /// Asks for every configured host and records what changed.
    fn refresh(&mut self, provider: &str, hosts: &[String]) -> Result<(), Error> {
        let mut fresh: BTreeMap<ItemId, Seen> = BTreeMap::new();
        for host in hosts {
            for login in self.logins(host)? {
                let print = self.print(&login);
                let id = ItemId(login.uuid.to_ascii_lowercase());
                let seen = fresh.entry(id.clone()).or_insert_with(|| Seen {
                    meta: Meta {
                        id,
                        provider: provider.to_owned(),
                        name: login.name.clone(),
                        kind: Kind::Login,
                        scope: Scope::Local,
                        hosts: Vec::new(),
                        remotes: Vec::new(),
                        labels: Vec::new(),
                        username: (!login.login.is_empty()).then(|| login.login.clone()),
                        public: None,
                        totp: None,
                        revision: 1,
                        updated: 0,
                    },
                    print,
                });
                if !seen.meta.hosts.contains(host) {
                    seen.meta.hosts.push(host.clone());
                }
            }
        }
        for id in self.seen.keys() {
            if !fresh.contains_key(id) {
                self.journal.push(Change::Removed(id.clone()));
            }
        }
        for (id, seen) in fresh.iter_mut() {
            match self.seen.get(id) {
                None => self.journal.push(Change::Added(seen.meta.clone())),
                Some(old) => {
                    seen.meta.revision = old.meta.revision;
                    if old.meta != seen.meta || old.print != seen.print {
                        seen.meta.revision += 1;
                        self.journal.push(Change::Updated(seen.meta.clone()));
                    }
                }
            }
        }
        self.seen = fresh;
        Ok(())
    }
}

impl<T: Transport> Provider for KeePassXc<T> {
    fn info(&self) -> Info {
        Info {
            id: self.config.id.clone(),
            name: "KeePassXC".to_owned(),
            writable: false,
            scopes: Scopes {
                local: true,
                user: false,
                teams: Some(Vec::new()),
            },
        }
    }

    fn list(&self) -> Result<Vec<Meta>, ProviderError> {
        let mut state = self.lock();
        let result = state.refresh(&self.config.id, &self.config.hosts);
        state.settle(result).map_err(unavailable)?;
        Ok(state.seen.values().map(|seen| seen.meta.clone()).collect())
    }

    fn get(&self, id: &ItemId) -> Result<Value, ProviderError> {
        let mut state = self.lock();
        if !state.seen.contains_key(id) {
            let result = state.refresh(&self.config.id, &self.config.hosts);
            state.settle(result).map_err(unavailable)?;
        }
        let host = state
            .seen
            .get(id)
            .and_then(|seen| seen.meta.hosts.first().cloned())
            .ok_or(ProviderError::NotFound)?;
        let result = state.logins(&host);
        let logins = state.settle(result).map_err(unavailable)?;
        logins
            .into_iter()
            .find(|login| login.uuid.eq_ignore_ascii_case(&id.0))
            .map(|login| Value::text(&login.password.0))
            .ok_or(ProviderError::NotFound)
    }

    fn put(&mut self, _put: Put) -> Result<Meta, ProviderError> {
        Err(ProviderError::ReadOnly)
    }

    fn watch(&mut self, cursor: u64) -> Result<Watch, ProviderError> {
        let mut state = self.lock();
        let result = state.refresh(&self.config.id, &self.config.hosts);
        state.settle(result).map_err(unavailable)?;
        let from = usize::try_from(cursor)
            .unwrap_or(usize::MAX)
            .min(state.journal.len());
        Ok(Watch {
            changes: state.journal[from..].to_vec(),
            cursor: state.journal.len() as u64,
        })
    }

    fn meta(&self, id: &ItemId) -> Result<Meta, ProviderError> {
        let state = self.lock();
        if let Some(seen) = state.seen.get(id) {
            return Ok(seen.meta.clone());
        }
        drop(state);
        self.list()?
            .into_iter()
            .find(|meta| &meta.id == id)
            .ok_or(ProviderError::NotFound)
    }
}
