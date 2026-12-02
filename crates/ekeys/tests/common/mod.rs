//! Fixtures, devices and the four setups the consumer fixture is replayed
//! against.

#![allow(dead_code, reason = "each test file uses its own part")]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use ekeys::item::TotpParams;
use ekeys::{
    Answer, Ask, Audit, Draft, ItemRef, Keys, Kind, LocalVault, Memory, MemoryAudit, Meta, Policy,
    Provider, Put, Question, Record, Scope, SealedPrompt, Sink, Value, Who,
};
use identity::user::{Seed, UserId};
use identity::{Replica, certificate, keys};
use serde_json::Value as Json;
use teamlog::{DeviceId, TeamId, TeamLog};

pub mod keepassxc;

pub fn fixture(name: &str) -> Json {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/ekeys")
        .join(format!("{name}.json"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

pub fn now<T>(future: impl Future<Output = T>) -> T {
    match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("always ready"),
    }
}

pub fn policy() -> Policy {
    serde_json::from_value(fixture("policy")).unwrap()
}

pub fn who(text: &str) -> Who {
    Who::parse(text).unwrap()
}

/// `{"text": …}` or `{"hex": …}`.
pub fn value(json: &Json) -> Value {
    if let Some(text) = json.get("text") {
        return Value::text(text.as_str().unwrap());
    }
    let hex = json["hex"].as_str().unwrap();
    Value::new(
        (0..hex.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).unwrap())
            .collect(),
    )
}

fn strings(json: &Json, key: &str) -> Vec<String> {
    json.get(key)
        .and_then(Json::as_array)
        .map(|list| {
            list.iter()
                .map(|item| item.as_str().unwrap().to_owned())
                .collect()
        })
        .unwrap_or_default()
}

pub fn draft(json: &Json) -> Draft {
    let kind = Kind::parse(json["kind"].as_str().unwrap()).unwrap();
    let scope: Scope = serde_json::from_value(json["scope"].clone()).unwrap();
    let mut draft = Draft::new(
        json["name"].as_str().unwrap(),
        kind,
        scope,
        value(&json["value"]),
    );
    draft.hosts = strings(json, "hosts");
    draft.remotes = strings(json, "remotes");
    draft.labels = strings(json, "labels");
    draft.username = json
        .get("username")
        .and_then(Json::as_str)
        .map(str::to_owned);
    if let Some(totp) = json.get("totp") {
        draft.totp = Some(serde_json::from_value::<TotpParams>(totp.clone()).unwrap());
    }
    draft
}

/// The items of items.json as metadata only, for the pure policy tests.
pub fn metas() -> Vec<Meta> {
    fixture("items")["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| draft(item).meta("fixture", ekeys::ItemId(String::new()), 1, 0))
        .collect()
}

/// Puts the items of items.json into `provider`, those of the scope
/// `local` only when `local` says so, others only when `shared` says so.
pub fn put_items(provider: &mut dyn Provider, shared: bool, local: bool) -> Vec<Meta> {
    let mut metas = Vec::new();
    for item in fixture("items")["items"].as_array().unwrap() {
        let draft = draft(item);
        let is_local = draft.scope == Scope::Local;
        if (is_local && !local) || (!is_local && !shared) {
            continue;
        }
        let meta = provider
            .put(Put {
                id: None,
                draft,
                now: 1,
            })
            .unwrap();
        let expect = &item["expect"];
        assert_eq!(meta.revision, expect["revision"].as_u64().unwrap());
        if let Some(public) = expect.get("public") {
            assert_eq!(meta.public.as_deref(), public.as_str(), "{}", meta.name);
        }
        metas.push(meta);
    }
    metas
}

/// The sealed prompt of a test: answers what the step says, or is absent.
pub struct Prompt(pub Arc<Mutex<Option<Answer>>>, pub Arc<Mutex<Vec<String>>>);

impl SealedPrompt for Prompt {
    fn ask(&mut self, question: &Question<'_>) -> Answer {
        self.1.lock().unwrap().push(format!(
            "{} {:?} {}{}",
            question.who,
            question.action,
            question.item.name,
            if question.reveal { " reveal" } else { "" }
        ));
        self.0
            .lock()
            .unwrap()
            .expect("asked only when the step answers")
    }
}

/// A sink that notes what it was handed, by name.
#[derive(Clone, Default)]
pub struct NoteSink(pub Arc<Mutex<Vec<String>>>);

impl Sink for NoteSink {
    fn receive(&mut self, meta: &Meta, value: &Value) -> Result<(), String> {
        assert!(!value.is_empty());
        self.0.lock().unwrap().push(meta.name.clone());
        Ok(())
    }
}

/// Writes to two audit sinks: the test's memory and the vault's log.
pub struct Tee(pub MemoryAudit, pub Option<LocalVault>);

impl Audit for Tee {
    fn record(&mut self, record: &Record, scope: Option<Scope>) -> Result<(), String> {
        if let Some(vault) = &mut self.1 {
            vault.record(record, scope)?;
        }
        self.0.record(record, scope)
    }
}

/// One of the user's devices.
pub struct Device {
    pub vault: LocalVault,
}

/// A user: a seed, and the certificate of their first device.
pub struct User {
    pub seed: Seed,
    pub first: Option<(Vec<u8>, [u8; 32])>,
}

impl User {
    pub fn new() -> Self {
        Self {
            seed: Seed::generate(),
            first: None,
        }
    }

    pub fn id(&self) -> UserId {
        self.seed.user_key().id()
    }

    /// A new device of this user, announced and certified: the first by
    /// the user key, every later one vouched for by the first.
    pub fn device(&mut self) -> Device {
        let mut replica = Replica::generate();
        now(replica.announce()).unwrap();
        let device = replica.device();
        let chain = match &self.first {
            None => {
                let certificate = self.seed.user_key().certify(device).unwrap();
                self.first = Some((certificate.clone(), replica.seed()));
                certificate::chain(&[certificate]).unwrap()
            }
            Some((first, first_seed)) => {
                let vouch =
                    certificate::vouch(&keys::signing_key(first_seed), self.id(), device).unwrap();
                certificate::chain(&[first.clone(), vouch]).unwrap()
            }
        };
        let vault = LocalVault::new(replica);
        vault.certify(&chain).unwrap();
        Device { vault }
    }
}

impl Device {
    pub fn id(&self) -> DeviceId {
        self.vault.device()
    }
}

/// Brings two vaults to the same entries, both ways.
pub fn sync(a: &LocalVault, b: &LocalVault) {
    for (from, to) in [(a, b), (b, a)] {
        let have = to.heights();
        for (device, height) in from.heights() {
            let held = have.get(&device).copied().unwrap_or(0);
            if held < height {
                for entry in from.entries_after(device, held) {
                    to.ingest(entry).unwrap();
                }
            }
        }
    }
}

pub fn sync_all(vaults: &[&LocalVault]) {
    for _ in 0..2 {
        for a in vaults {
            for b in vaults {
                if !std::ptr::eq(*a, *b) {
                    sync(a, b);
                }
            }
        }
    }
}

/// The four setups of the consumer fixture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Setup {
    Memory,
    Vault,
    Synced,
    Restored,
}

pub const SETUPS: [Setup; 4] = [Setup::Memory, Setup::Vault, Setup::Synced, Setup::Restored];

pub struct World {
    pub setup: Setup,
    pub keys: Keys,
    pub audit: MemoryAudit,
    pub answer: Arc<Mutex<Option<Answer>>>,
    pub prompt_installed: bool,
    pub asked: Arc<Mutex<Vec<String>>>,
    pub sink: NoteSink,
    pub team: TeamId,
    /// The vault the steps run on, for the vault setups.
    pub vault: Option<LocalVault>,
    /// The device the items were put on, when that is another.
    pub origin: Option<LocalVault>,
}

impl World {
    pub fn new(setup: Setup) -> Self {
        let (provider, vault, origin, team): (Box<dyn Provider>, _, _, _) = match setup {
            Setup::Memory => {
                let mut memory = Memory::new("memory");
                put_items(&mut memory, true, true);
                (Box::new(memory), None, None, TeamId([7; 32]))
            }
            Setup::Vault => {
                let mut user = User::new();
                let mut vault = user.device().vault;
                vault.create_user_space().unwrap();
                let team = vault.create_team_space().unwrap();
                put_items(&mut vault, true, true);
                (Box::new(vault.clone()), Some(vault), None, team)
            }
            Setup::Synced => {
                let mut user = User::new();
                let mut a = user.device().vault;
                let mut b = user.device().vault;
                let space = a.create_user_space().unwrap();
                let team = a.create_team_space().unwrap();
                sync(&a, &b);
                a.admit_device(b.device()).unwrap();
                a.add_member(team, b.device()).unwrap();
                put_items(&mut a, true, false);
                sync(&a, &b);
                b.join_user_space(space);
                b.add_team_space(team);
                // Local items never travel: the second device has its own.
                put_items(&mut b, false, true);
                (Box::new(b.clone()), Some(b), Some(a), team)
            }
            Setup::Restored => {
                let mut user = User::new();
                let mut a = user.device().vault;
                let space = a.create_user_space().unwrap();
                let team = a.create_team_space().unwrap();
                put_items(&mut a, true, false);
                let mut restored =
                    LocalVault::restore(a.seed(), a.entries(), a.proofs(), Some(space), [team])
                        .unwrap();
                drop(a);
                put_items(&mut restored, false, true);
                (Box::new(restored.clone()), Some(restored), None, team)
            }
        };
        let audit = MemoryAudit::default();
        let mut keys = Keys::new(policy(), Box::new(Tee(audit.clone(), vault.clone())));
        keys.add_provider(provider);
        let sink = NoteSink::default();
        keys.add_sink("env", Box::new(sink.clone()));
        keys.add_sink("log", Box::new(NoteSink::default()));
        Self {
            setup,
            keys,
            audit,
            answer: Arc::new(Mutex::new(None)),
            prompt_installed: false,
            asked: Arc::new(Mutex::new(Vec::new())),
            sink,
            team,
            vault,
            origin,
        }
    }

    /// Installs the prompt with `answer`, or none.
    pub fn prompt(&mut self, answer: Option<Answer>) {
        *self.answer.lock().unwrap() = answer;
        let installed = answer.is_some();
        if installed != self.prompt_installed {
            self.keys.set_prompt(installed.then(|| {
                Box::new(Prompt(self.answer.clone(), self.asked.clone())) as Box<dyn SealedPrompt>
            }));
            self.prompt_installed = installed;
        }
    }

    /// Every item by name, as the person sees them; the first of a name
    /// that is not a team copy wins.
    pub fn names(&self) -> BTreeMap<String, ItemRef> {
        let mut names = BTreeMap::new();
        let all = self.keys.list(&Ask::new(who("device:mint"), 0));
        for meta in all
            .iter()
            .filter(|meta| !matches!(meta.scope, Scope::Team(_)))
        {
            names.entry(meta.name.clone()).or_insert(meta.item());
        }
        names
    }

    pub fn name_of(&self, item: &ItemRef) -> String {
        self.keys
            .list(&Ask::new(who("device:mint"), 0))
            .into_iter()
            .find(|meta| &meta.item() == item)
            .map(|meta| meta.name)
            .unwrap_or_else(|| format!("? {item}"))
    }
}
