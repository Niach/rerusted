//! A git credential helper (git-credential(1)) on [`Keys::use_secret`].
//!
//! `get` asks for `remote:<host>/<path>` when git sends a path (with
//! `credential.useHttpPath = true`), else for `host:<host>`; the first
//! login or token in lookup order that the asker may use there answers.
//! `store` and `erase` are ignored: Keys is changed through `put`.
//!
//! Whatever the helper writes reaches the process that ran git. Until
//! tokens are injected at the network edge, an agent allowed to `use` a
//! token can read it with `git credential fill`.

use std::collections::BTreeMap;

use crate::item::Kind;
use crate::keys::{Ask, Keys};
use crate::policy::{Action, Where};

/// The `key=value` lines git wrote, up to the first empty line.
pub fn attributes(input: &str) -> BTreeMap<String, String> {
    input
        .lines()
        .take_while(|line| !line.is_empty())
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect()
}

/// The target git asks for.
pub fn target(attributes: &BTreeMap<String, String>) -> Option<Where> {
    let host = attributes.get("host")?;
    // A port is no part of the host the policy reads.
    let host = host
        .rsplit_once(':')
        .map_or(host.as_str(), |(host, _)| host);
    match attributes.get("path").map(|path| path.trim_matches('/')) {
        Some(path) if !path.is_empty() => Some(Where::remote(&format!("{host}/{path}"))),
        _ => Some(Where::host(host)),
    }
}

/// Answers one call of the helper: `operation` is its argument, `input`
/// what git wrote to it. An empty answer lets git go on without.
pub fn run(keys: &mut Keys, ask: &Ask, operation: &str, input: &str) -> String {
    if operation != "get" {
        return String::new();
    }
    let attributes = attributes(input);
    let Some(target) = target(&attributes) else {
        return String::new();
    };
    let Some(meta) = keys.find(ask, Action::Use, &target, &[Kind::Login, Kind::Token]) else {
        return String::new();
    };
    let answer = keys.use_secret(ask, &meta.item(), &target, |meta, value| {
        let password = value.expose_str()?;
        let username = meta.username.as_deref();
        // A line break would let a value write attributes of its own.
        let clean = |text: &str| !text.contains(['\n', '\r', '\0']);
        if !clean(password) || !username.is_none_or(clean) {
            return None;
        }
        let mut out = String::new();
        if let Some(username) = username {
            out.push_str(&format!("username={username}\n"));
        }
        out.push_str(&format!("password={password}\n"));
        Some(zeroize::Zeroizing::new(out))
    });
    match answer {
        Ok(Some(out)) => out.to_string(),
        _ => String::new(),
    }
}
