//! The core: the consumer interface over the providers in lookup order,
//! with the policy, the sealed prompt and the audit in between.
//!
//! The core holds no value between calls. A value is fetched from its
//! provider for one operation, used, and zeroed when it is dropped at the
//! end of the call.

use std::collections::BTreeMap;
use std::fmt;

use ed25519_dalek::Signer;
use teamlog::TeamId;

use crate::audit::{Audit, Outcome, Record};
use crate::item::{Draft, ItemRef, Kind, Meta, Scope, Value};
use crate::policy::{Action, Decision, Policy, Reason, Where, Who, bound_to};
use crate::provider::{Provider, ProviderError, Put};
use crate::totp;

/// Who asks, and their time. The core reads no clock.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ask {
    pub who: Who,
    pub now: u64,
}

impl Ask {
    pub fn new(who: Who, now: u64) -> Self {
        Self { who, now }
    }
}

/// What the sealed prompt is asked.
#[derive(Debug)]
pub struct Question<'a> {
    pub who: &'a Who,
    pub action: Action,
    pub item: &'a Meta,
    pub target: Option<&'a Where>,
    /// The value would be shown: say so louder.
    pub reveal: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    Approve,
    Decline,
}

/// The only place a person approves the use of a key. Installed by the
/// root of a shell (on eDE: drawn outside every capture, no agent can click
/// it); nothing else may implement it.
pub trait SealedPrompt: Send {
    fn ask(&mut self, question: &Question<'_>) -> Answer;
}

/// A named consumer a value can be presented to: a CI job's environment,
/// the Secret Service, a browser's autofill.
pub trait Sink: Send {
    fn receive(&mut self, meta: &Meta, value: &Value) -> Result<(), String>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    Denied(Reason),
    /// The provider failed for another reason than a missing item.
    Provider(ProviderError),
    /// The audit record could not be written; nothing was used.
    Audit(String),
    /// No sink of that name, or the sink refused.
    Sink(String),
    /// The value cannot do what was asked (a seed that is no key, a TOTP
    /// with impossible parameters).
    Value,
}

impl Error {
    pub fn reason(&self) -> Option<Reason> {
        match self {
            Error::Denied(reason) => Some(*reason),
            _ => None,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Denied(reason) => write!(f, "denied: {reason}"),
            Error::Provider(error) => write!(f, "provider: {error}"),
            Error::Audit(why) => write!(f, "the audit record was not written: {why}"),
            Error::Sink(why) => write!(f, "sink: {why}"),
            Error::Value => f.write_str("the value cannot do that"),
        }
    }
}

impl std::error::Error for Error {}

fn provider_error(error: ProviderError) -> Error {
    match error {
        ProviderError::NotFound => Error::Denied(Reason::NotFound),
        ProviderError::ReadOnly => Error::Denied(Reason::ReadOnly),
        other => Error::Provider(other),
    }
}

/// The kinds each action works on.
fn kinds_of(action: Action) -> &'static [Kind] {
    match action {
        Action::Use => &[Kind::Login, Kind::Token],
        Action::Sign => &[Kind::SshKey, Kind::SigningKey],
        Action::Totp => &[Kind::Totp],
        Action::Present => &[Kind::Login, Kind::Token, Kind::Note],
        _ => &Kind::ALL,
    }
}

/// A checked request: the provider's index and the item.
struct Granted {
    provider: usize,
    meta: Meta,
}

pub struct Keys {
    providers: Vec<Box<dyn Provider>>,
    policy: Policy,
    audit: Box<dyn Audit>,
    prompt: Option<Box<dyn SealedPrompt>>,
    sinks: BTreeMap<String, Box<dyn Sink>>,
}

impl Keys {
    pub fn new(policy: Policy, audit: Box<dyn Audit>) -> Self {
        Self {
            providers: Vec::new(),
            policy,
            audit,
            prompt: None,
            sinks: BTreeMap::new(),
        }
    }

    /// Adds a provider after those added before: lookup order is the order
    /// of adding. A provider whose id is taken replaces nothing and is
    /// refused.
    pub fn add_provider(&mut self, provider: Box<dyn Provider>) -> bool {
        let id = provider.info().id;
        if self.providers.iter().any(|held| held.info().id == id) {
            return false;
        }
        self.providers.push(provider);
        true
    }

    pub fn set_policy(&mut self, policy: Policy) {
        self.policy = policy;
    }

    pub fn policy(&self) -> &Policy {
        &self.policy
    }

    pub fn set_prompt(&mut self, prompt: Option<Box<dyn SealedPrompt>>) {
        self.prompt = prompt;
    }

    pub fn add_sink(&mut self, name: &str, sink: Box<dyn Sink>) {
        self.sinks.insert(name.to_owned(), sink);
    }

    fn provider_index(&self, id: &str) -> Option<usize> {
        self.providers
            .iter()
            .position(|provider| provider.info().id == id)
    }

    /// Every item of every provider, in lookup order, by name within one.
    /// A provider that cannot list (locked, unreachable) is left out.
    fn all(&self) -> Vec<Meta> {
        let mut all = Vec::new();
        for provider in &self.providers {
            let Ok(mut items) = provider.list() else {
                continue;
            };
            items.sort_by(|a, b| (&a.name, &a.id).cmp(&(&b.name, &b.id)));
            all.extend(items);
        }
        all
    }

    /// Metadata of the items `ask.who` may see. Never a value.
    pub fn list(&self, ask: &Ask) -> Vec<Meta> {
        self.all()
            .into_iter()
            .filter(|meta| self.policy.lists(&ask.who, meta))
            .collect()
    }

    /// The first item, in lookup order, of one of `kinds`, bound to
    /// `target` and not denied to `ask.who` for `action` there.
    pub fn find(&self, ask: &Ask, action: Action, target: &Where, kinds: &[Kind]) -> Option<Meta> {
        self.all().into_iter().find(|meta| {
            kinds.contains(&meta.kind)
                && bound_to(meta, target)
                && !matches!(
                    self.policy.decide(&ask.who, action, meta, Some(target)),
                    Decision::Deny(_)
                )
        })
    }

    fn write(&mut self, record: Record, scope: Option<Scope>) -> Result<(), Error> {
        self.audit.record(&record, scope).map_err(Error::Audit)
    }

    /// Records a denial and returns it as the error.
    fn deny(
        &mut self,
        ask: &Ask,
        action: Action,
        item: Option<ItemRef>,
        target: Option<&Where>,
        scope: Option<Scope>,
        reason: Reason,
    ) -> Error {
        let record = Record {
            at: ask.now,
            who: ask.who.clone(),
            action,
            item,
            target: target.cloned(),
            outcome: Outcome::Denied(reason),
        };
        match self.write(record, scope) {
            Ok(()) => Error::Denied(reason),
            Err(error) => error,
        }
    }

    /// The policy, the binding and the prompt for a request on `meta`.
    fn decide(
        &mut self,
        ask: &Ask,
        action: Action,
        meta: &Meta,
        target: Option<&Where>,
        kinds: &[Kind],
    ) -> Result<Outcome, Reason> {
        if !kinds.contains(&meta.kind) {
            return Err(Reason::WrongKind);
        }
        let reveal = action == Action::Reveal;
        if reveal && !ask.who.is_person() {
            return Err(Reason::RevealNeedsPerson);
        }
        let decision = self.policy.decide(&ask.who, action, meta, target);
        if let Decision::Deny(reason) = decision {
            return Err(reason);
        }
        if matches!(action, Action::Use | Action::Present)
            && let Some(target) = target
            && !bound_to(meta, target)
        {
            return Err(Reason::NotBound);
        }
        if decision == Decision::Allow && !reveal {
            return Ok(Outcome::Allowed);
        }
        let prompt = self.prompt.as_mut().ok_or(Reason::NoPrompt)?;
        let question = Question {
            who: &ask.who,
            action,
            item: meta,
            target,
            reveal,
        };
        match prompt.ask(&question) {
            Answer::Approve => Ok(Outcome::Approved),
            Answer::Decline => Err(Reason::Declined),
        }
    }

    /// Checks a request on an existing item and writes its record.
    fn check(
        &mut self,
        ask: &Ask,
        action: Action,
        item: &ItemRef,
        target: Option<&Where>,
        kinds: &[Kind],
    ) -> Result<Granted, Error> {
        let found = self.provider_index(&item.provider).and_then(|index| {
            let meta = self.providers[index].meta(&item.id).ok()?;
            Some((index, meta))
        });
        let Some((provider, meta)) = found else {
            return Err(self.deny(
                ask,
                action,
                Some(item.clone()),
                target,
                None,
                Reason::NotFound,
            ));
        };
        let decided = if action == Action::Rotate && !self.providers[provider].info().writable {
            Err(Reason::ReadOnly)
        } else {
            self.decide(ask, action, &meta, target, kinds)
        };
        match decided {
            Ok(outcome) => {
                let record = Record {
                    at: ask.now,
                    who: ask.who.clone(),
                    action,
                    item: Some(item.clone()),
                    target: target.cloned(),
                    outcome,
                };
                self.write(record, Some(meta.scope))?;
                Ok(Granted { provider, meta })
            }
            Err(reason) => Err(self.deny(
                ask,
                action,
                Some(item.clone()),
                target,
                Some(meta.scope),
                reason,
            )),
        }
    }

    fn value(&self, granted: &Granted) -> Result<Value, Error> {
        self.providers[granted.provider]
            .get(&granted.meta.id)
            .map_err(provider_error)
    }

    /// Runs `f` with a login's or token's value, for `target` only. The
    /// value is dropped, and zeroed, when `f` returns.
    pub fn use_secret<R>(
        &mut self,
        ask: &Ask,
        item: &ItemRef,
        target: &Where,
        f: impl FnOnce(&Meta, &Value) -> R,
    ) -> Result<R, Error> {
        let granted = self.check(ask, Action::Use, item, Some(target), kinds_of(Action::Use))?;
        let value = self.value(&granted)?;
        Ok(f(&granted.meta, &value))
    }

    /// Signs `data` with an SSH or signing key. The seed stays here.
    pub fn sign(
        &mut self,
        ask: &Ask,
        item: &ItemRef,
        target: Option<&Where>,
        data: &[u8],
    ) -> Result<[u8; 64], Error> {
        let granted = self.check(ask, Action::Sign, item, target, kinds_of(Action::Sign))?;
        let value = self.value(&granted)?;
        let key = value.signing_key().ok_or(Error::Value)?;
        Ok(key.sign(data).to_bytes())
    }

    /// The TOTP code at `ask.now`.
    pub fn totp(&mut self, ask: &Ask, item: &ItemRef) -> Result<String, Error> {
        let granted = self.check(ask, Action::Totp, item, None, kinds_of(Action::Totp))?;
        let value = self.value(&granted)?;
        let params = granted.meta.totp.unwrap_or_default();
        totp::code(value.expose(), params, ask.now).ok_or(Error::Value)
    }

    /// Hands the value to the sink registered as `sink`.
    pub fn present(&mut self, ask: &Ask, item: &ItemRef, sink: &str) -> Result<(), Error> {
        if !self.sinks.contains_key(sink) {
            return Err(Error::Sink(format!("no sink {sink}")));
        }
        let target = Where::sink(sink);
        let granted = self.check(
            ask,
            Action::Present,
            item,
            Some(&target),
            kinds_of(Action::Present),
        )?;
        let value = self.value(&granted)?;
        let sink = self.sinks.get_mut(sink).expect("checked above");
        sink.receive(&granted.meta, &value).map_err(Error::Sink)
    }

    /// The value itself, for a person, behind the sealed prompt.
    pub fn reveal(&mut self, ask: &Ask, item: &ItemRef) -> Result<Value, Error> {
        let granted = self.check(ask, Action::Reveal, item, None, kinds_of(Action::Reveal))?;
        self.value(&granted)
    }

    /// Writes a new item into the provider `provider`.
    pub fn put(&mut self, ask: &Ask, provider: &str, draft: Draft) -> Result<Meta, Error> {
        let Some(index) = self.provider_index(provider) else {
            return Err(self.deny(ask, Action::Put, None, None, None, Reason::NotFound));
        };
        // The policy reads the item as it would be.
        let preview = draft.meta(provider, crate::item::ItemId(String::new()), 1, ask.now);
        let outcome = match self.decide(ask, Action::Put, &preview, None, &Kind::ALL) {
            Ok(outcome) => outcome,
            Err(reason) => {
                return Err(self.deny(ask, Action::Put, None, None, Some(draft.scope), reason));
            }
        };
        let scope = draft.scope;
        let put = Put {
            id: None,
            draft,
            now: ask.now,
        };
        let meta = match self.providers[index].put(put) {
            Ok(meta) => meta,
            Err(error) => {
                let error = provider_error(error);
                if let Some(reason) = error.reason() {
                    return Err(self.deny(ask, Action::Put, None, None, Some(scope), reason));
                }
                return Err(error);
            }
        };
        self.write(
            Record {
                at: ask.now,
                who: ask.who.clone(),
                action: Action::Put,
                item: Some(meta.item()),
                target: None,
                outcome,
            },
            Some(meta.scope),
        )?;
        Ok(meta)
    }

    /// Replaces an item's value. Without a value, an SSH or signing key
    /// gets a new seed and a login a new password; other kinds need one.
    pub fn rotate(
        &mut self,
        ask: &Ask,
        item: &ItemRef,
        value: Option<Value>,
    ) -> Result<Meta, Error> {
        let kinds: &[Kind] = match value {
            Some(_) => &Kind::ALL,
            None => &[Kind::SshKey, Kind::SigningKey, Kind::Login],
        };
        let granted = self.check(ask, Action::Rotate, item, None, kinds)?;
        let value = match value {
            Some(value) => value,
            None if granted.meta.kind.is_key() => Value::generate_seed(),
            None => Value::generate_password(),
        };
        let put = Put {
            id: Some(granted.meta.id.clone()),
            draft: Draft::from_meta(&granted.meta, value),
            now: ask.now,
        };
        self.providers[granted.provider]
            .put(put)
            .map_err(provider_error)
    }

    /// Copies an item into the team `team`, in the first writable provider
    /// that holds that team's scope.
    pub fn share(&mut self, ask: &Ask, item: &ItemRef, team: TeamId) -> Result<Meta, Error> {
        let scope = Scope::Team(team);
        let granted = self.check(ask, Action::Share, item, None, &Kind::ALL)?;
        let target = self
            .providers
            .iter()
            .position(|provider| {
                let info = provider.info();
                info.writable && info.scopes.holds(&scope)
            })
            .ok_or(Error::Provider(ProviderError::Scope))?;
        let value = self.value(&granted)?;
        let mut draft = Draft::from_meta(&granted.meta, value);
        draft.scope = scope;
        let put = Put {
            id: None,
            draft,
            now: ask.now,
        };
        self.providers[target].put(put).map_err(provider_error)
    }
}
