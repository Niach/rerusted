//! The policy: key × who × where. Default deny; a deny rule beats every
//! allow; an allow without a prompt beats one with. Pure: no clock, no I/O.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::item::{Kind, Meta};

/// Who asks, written `kind:id`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Who {
    /// A coding or chat agent's session.
    Agent(String),
    /// A widget or app.
    App(String),
    /// A CI job: `<owner>/<repo>/<job>`.
    Ci(String),
    /// A repository's own automation: `<owner>/<repo>`.
    Repo(String),
    /// The person at this device.
    Device(String),
}

impl Who {
    pub fn kind(&self) -> &'static str {
        match self {
            Who::Agent(_) => "agent",
            Who::App(_) => "app",
            Who::Ci(_) => "ci",
            Who::Repo(_) => "repo",
            Who::Device(_) => "device",
        }
    }

    pub fn id(&self) -> &str {
        match self {
            Who::Agent(id) | Who::App(id) | Who::Ci(id) | Who::Repo(id) | Who::Device(id) => id,
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        let (kind, id) = text.split_once(':')?;
        let id = id.to_owned();
        Some(match kind {
            "agent" => Who::Agent(id),
            "app" => Who::App(id),
            "ci" => Who::Ci(id),
            "repo" => Who::Repo(id),
            "device" => Who::Device(id),
            _ => return None,
        })
    }

    /// Whether this is a person rather than software acting on its own.
    pub fn is_person(&self) -> bool {
        matches!(self, Who::Device(_))
    }
}

impl fmt::Display for Who {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.kind(), self.id())
    }
}

/// Where a value goes, written `kind:value`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Where {
    /// A host, lower case.
    Host(String),
    /// A normalised git remote, `host/path`.
    Remote(String),
    /// A named sink: a consumer registered with the core.
    Sink(String),
}

impl Where {
    pub fn host(host: &str) -> Self {
        Where::Host(host.to_ascii_lowercase())
    }

    pub fn remote(url: &str) -> Self {
        Where::Remote(normalize_remote(url))
    }

    pub fn sink(name: &str) -> Self {
        Where::Sink(name.to_owned())
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Where::Host(_) => "host",
            Where::Remote(_) => "remote",
            Where::Sink(_) => "sink",
        }
    }

    pub fn value(&self) -> &str {
        match self {
            Where::Host(value) | Where::Remote(value) | Where::Sink(value) => value,
        }
    }

    /// `host:…`, `remote:…` (normalised here) or `sink:…`.
    pub fn parse(text: &str) -> Option<Self> {
        let (kind, value) = text.split_once(':')?;
        match kind {
            "host" => Some(Where::host(value)),
            "remote" => Some(Where::remote(value)),
            "sink" => Some(Where::sink(value)),
            _ => None,
        }
    }

    /// The host of a host or a remote.
    pub fn host_part(&self) -> Option<&str> {
        match self {
            Where::Host(host) => Some(host),
            Where::Remote(remote) => Some(remote.split('/').next().unwrap_or(remote)),
            Where::Sink(_) => None,
        }
    }
}

impl fmt::Display for Where {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.kind(), self.value())
    }
}

macro_rules! text_serde {
    ($type:ty, $what:literal) => {
        impl Serialize for $type {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.collect_str(self)
            }
        }

        impl<'de> Deserialize<'de> for $type {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let text = String::deserialize(deserializer)?;
                Self::parse(&text)
                    .ok_or_else(|| serde::de::Error::custom(format!("not {}: {text}", $what)))
            }
        }
    };
}

text_serde!(Who, "kind:id");
text_serde!(Where, "host:, remote: or sink:");

/// A git remote as `host/path`: no scheme, user, port, `.git` or trailing
/// slash; the host in lower case.
pub fn normalize_remote(url: &str) -> String {
    let url = url.trim();
    let (rest, scp) = match url.split_once("://") {
        Some((_, rest)) => (rest, false),
        // `user@host:path`, the scp-like form, when the colon comes before
        // any slash.
        None => (
            url,
            url.find(':')
                .is_some_and(|colon| url.find('/').is_none_or(|slash| colon < slash)),
        ),
    };
    let (authority, path) = if scp {
        rest.split_once(':').unwrap_or((rest, ""))
    } else {
        rest.split_once('/').unwrap_or((rest, ""))
    };
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let host = if scp {
        host
    } else {
        host.split_once(':').map_or(host, |(host, _)| host)
    };
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let host = host.to_ascii_lowercase();
    if path.is_empty() {
        host
    } else {
        format!("{host}/{path}")
    }
}

/// Whether `text` matches `pattern`, where `*` matches any run of
/// characters.
pub fn glob(pattern: &str, text: &str) -> bool {
    let pattern = pattern.as_bytes();
    let text = text.as_bytes();
    // Iterative matching with one backtrack point, linear in practice.
    let (mut p, mut t) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        if p < pattern.len() && pattern[p] == b'*' {
            star = Some((p, t));
            p += 1;
        } else if p < pattern.len() && pattern[p] == text[t] {
            p += 1;
            t += 1;
        } else if let Some((star_p, star_t)) = star {
            p = star_p + 1;
            t = star_t + 1;
            star = Some((star_p, star_t + 1));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|&c| c == b'*')
}

/// What a consumer does with an item.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Use,
    Sign,
    Totp,
    Present,
    Reveal,
    Put,
    Rotate,
    Share,
    List,
}

/// Why something was denied.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Reason {
    NoRule,
    DeniedByRule,
    NotBound,
    WrongKind,
    RevealNeedsPerson,
    NoPrompt,
    Declined,
    NotFound,
    ReadOnly,
}

impl Reason {
    pub const ALL: [Reason; 9] = [
        Reason::NoRule,
        Reason::DeniedByRule,
        Reason::NotBound,
        Reason::WrongKind,
        Reason::RevealNeedsPerson,
        Reason::NoPrompt,
        Reason::Declined,
        Reason::NotFound,
        Reason::ReadOnly,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Reason::NoRule => "no_rule",
            Reason::DeniedByRule => "denied_by_rule",
            Reason::NotBound => "not_bound",
            Reason::WrongKind => "wrong_kind",
            Reason::RevealNeedsPerson => "reveal_needs_person",
            Reason::NoPrompt => "no_prompt",
            Reason::Declined => "declined",
            Reason::NotFound => "not_found",
            Reason::ReadOnly => "read_only",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|reason| reason.as_str() == text)
    }
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What the policy says about one request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Allow,
    /// Allowed once the person approves on the sealed prompt.
    Prompt,
    Deny(Reason),
}

impl Decision {
    /// `allow`, `prompt` or `deny:<reason>`, as in the fixtures.
    pub fn as_text(&self) -> String {
        match self {
            Decision::Allow => "allow".to_owned(),
            Decision::Prompt => "prompt".to_owned(),
            Decision::Deny(reason) => format!("deny:{reason}"),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    #[default]
    Allow,
    Deny,
}

/// One rule. See the spec (09-keys.md, "Policy").
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rule {
    #[serde(default)]
    pub effect: Effect,
    /// Item selectors: `*`, `name:<glob>`, `label:<label>`, `kind:<kind>`,
    /// `scope:<local|user|team>`, `provider:<id>`.
    pub items: Vec<String>,
    /// `*` or `kind:<glob>`.
    pub who: Vec<String>,
    /// Target patterns; empty: anywhere, no target included.
    #[serde(default, rename = "where", skip_serializing_if = "Vec::is_empty")]
    pub targets: Vec<String>,
    /// Action names or `*`.
    pub actions: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub prompt: bool,
}

impl Rule {
    fn names_item(&self, meta: &Meta) -> bool {
        self.items
            .iter()
            .any(|selector| item_matches(selector, meta))
    }

    fn names_who(&self, who: &Who) -> bool {
        self.who.iter().any(|pattern| who_matches(pattern, who))
    }

    fn names_action(&self, action: Action) -> bool {
        self.actions.iter().any(|name| {
            name == "*"
                || serde_json::from_value::<Action>(serde_json::Value::String(name.clone()))
                    .is_ok_and(|named| named == action)
        })
    }

    fn names_target(&self, target: Option<&Where>) -> bool {
        if self.targets.is_empty() {
            return true;
        }
        target.is_some_and(|target| {
            self.targets
                .iter()
                .any(|pattern| target_matches(pattern, target))
        })
    }
}

fn item_matches(selector: &str, meta: &Meta) -> bool {
    if selector == "*" {
        return true;
    }
    let Some((kind, value)) = selector.split_once(':') else {
        return false;
    };
    match kind {
        "name" => glob(value, &meta.name),
        "label" => meta.labels.iter().any(|label| label == value),
        "kind" => Kind::parse(value) == Some(meta.kind),
        "scope" => meta.scope.name() == value,
        "provider" => glob(value, &meta.provider),
        "id" => meta.id.0 == value,
        _ => false,
    }
}

fn who_matches(pattern: &str, who: &Who) -> bool {
    if pattern == "*" {
        return true;
    }
    pattern
        .split_once(':')
        .is_some_and(|(kind, id)| kind == who.kind() && glob(id, who.id()))
}

/// Whether a `kind:<glob>` target pattern matches `target`. Hosts and the
/// host of a remote compare without case.
pub fn target_matches(pattern: &str, target: &Where) -> bool {
    if pattern == "*" {
        return true;
    }
    let Some((kind, value)) = pattern.split_once(':') else {
        return false;
    };
    if kind != target.kind() {
        return false;
    }
    match target {
        Where::Host(host) => glob(&value.to_ascii_lowercase(), host),
        Where::Remote(remote) => glob(&lower_host(value), remote),
        Where::Sink(sink) => glob(value, sink),
    }
}

/// A remote pattern with its host part in lower case.
fn lower_host(pattern: &str) -> String {
    match pattern.split_once('/') {
        Some((host, path)) => format!("{}/{path}", host.to_ascii_lowercase()),
        None => pattern.to_ascii_lowercase(),
    }
}

/// Whether an item's own binding lets it go to `target`: an unbound item
/// goes anywhere, a sink is never bound, a host has to match one of
/// `hosts`, a remote one of `remotes` or its host one of `hosts`.
pub fn bound_to(meta: &Meta, target: &Where) -> bool {
    if !meta.is_bound() {
        return true;
    }
    let host_ok = |host: &str| {
        meta.hosts
            .iter()
            .any(|pattern| glob(&pattern.to_ascii_lowercase(), host))
    };
    match target {
        Where::Sink(_) => true,
        Where::Host(host) => host_ok(host),
        Where::Remote(remote) => {
            meta.remotes
                .iter()
                .any(|pattern| glob(&lower_host(pattern), remote))
                || target.host_part().is_some_and(host_ok)
        }
    }
}

/// The rules, in no particular order: the decision does not depend on it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Policy {
    pub rules: Vec<Rule>,
}

impl Policy {
    pub fn new(rules: Vec<Rule>) -> Self {
        Self { rules }
    }

    pub fn decide(
        &self,
        who: &Who,
        action: Action,
        meta: &Meta,
        target: Option<&Where>,
    ) -> Decision {
        let matching = || {
            self.rules.iter().filter(move |rule| {
                rule.names_who(who)
                    && rule.names_item(meta)
                    && rule.names_action(action)
                    && rule.names_target(target)
            })
        };
        if matching().any(|rule| rule.effect == Effect::Deny) {
            return Decision::Deny(Reason::DeniedByRule);
        }
        let mut allows = matching().filter(|rule| rule.effect == Effect::Allow);
        match allows.next() {
            None => Decision::Deny(Reason::NoRule),
            Some(first) if !first.prompt => Decision::Allow,
            Some(_) if allows.any(|rule| !rule.prompt) => Decision::Allow,
            Some(_) => Decision::Prompt,
        }
    }

    /// Whether `list` shows the item to `who`: an allow rule names both for
    /// some action and target, and no deny rule names them for `list`.
    pub fn lists(&self, who: &Who, meta: &Meta) -> bool {
        let named = |rule: &&Rule| rule.names_who(who) && rule.names_item(meta);
        let denied = self
            .rules
            .iter()
            .filter(named)
            .any(|rule| rule.effect == Effect::Deny && rule.names_action(Action::List));
        !denied
            && self
                .rules
                .iter()
                .filter(named)
                .any(|rule| rule.effect == Effect::Allow)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs() {
        assert!(glob("*", ""));
        assert!(glob("*.example.com", "a.b.example.com"));
        assert!(!glob("*.example.com", "example.com"));
        assert!(glob("github.com/Niach/*", "github.com/Niach/rerusted"));
        assert!(!glob("github.com/Niach/*", "github.com/Niacho/x"));
        assert!(glob("a*b*c", "aXbYbZc"));
        assert!(!glob("a*b*c", "aXbYbZ"));
        assert!(glob("exact", "exact"));
        assert!(!glob("exact", "exactly"));
    }

    #[test]
    fn who_and_where_round_trip() {
        for text in ["agent:s1", "app:x", "ci:o/r/j", "repo:o/r", "device:mint"] {
            assert_eq!(Who::parse(text).unwrap().to_string(), text);
        }
        assert_eq!(Who::parse("robot:x"), None);
        assert_eq!(
            Where::parse("remote:git@GitHub.com:o/r.git")
                .unwrap()
                .to_string(),
            "remote:github.com/o/r"
        );
        assert_eq!(
            Where::parse("host:GitHub.com").unwrap().to_string(),
            "host:github.com"
        );
        assert_eq!(Where::parse("file:/etc"), None);
    }
}
