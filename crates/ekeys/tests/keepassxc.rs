//! The KeePassXC provider: the protocol fixture replayed byte for byte,
//! its behaviour against a KeePassXC in memory, and its place in the
//! lookup order behind the local vault.

mod common;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use common::keepassxc::{Db, Entry, Fake};
use common::{Tee, User, fixture, policy, put_items, who};
use ekeys::consumers::git;
use ekeys::keepassxc::{Association, Config, KeePassXc, Session, Transport};
use ekeys::{
    Action, Ask, Change, Draft, Error, ItemId, Keys, Kind, MemoryAudit, Provider, ProviderError,
    Put, Reason, Scope, Value, Where,
};
use serde_json::{Value as Json, json};

fn unhex<const N: usize>(text: &str) -> [u8; N] {
    let bytes: Vec<u8> = (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).unwrap())
        .collect();
    bytes.try_into().unwrap()
}

/// Plays the fixture's messages: checks what is sent, hands out what is
/// received.
#[derive(Clone, Default)]
struct Script(Arc<Mutex<VecDeque<Json>>>);

impl Transport for Script {
    fn send(&mut self, message: &str) -> Result<(), String> {
        let next = self
            .0
            .lock()
            .unwrap()
            .pop_front()
            .expect("a message to send");
        assert_eq!(message, next["send"].as_str().expect("a send"), "{next}");
        Ok(())
    }

    fn receive(&mut self) -> Result<String, String> {
        let next = self
            .0
            .lock()
            .unwrap()
            .pop_front()
            .expect("a message to receive");
        Ok(next["receive"].as_str().expect("a receive").to_owned())
    }
}

fn config(hosts: &[&str]) -> Config {
    Config::new(hosts)
}

fn error_name(error: &ProviderError) -> &'static str {
    match error {
        ProviderError::Unavailable(_) => "unavailable",
        ProviderError::ReadOnly => "read_only",
        ProviderError::NotFound => "not_found",
        ProviderError::Scope => "scope",
        ProviderError::Shape => "shape",
    }
}

#[test]
fn protocol_fixture() {
    let json = fixture("keepassxc");
    let hosts: Vec<&str> = json["hosts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|host| host.as_str().unwrap())
        .collect();
    let mut sessions: VecDeque<Session> = json["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|session| {
            let client_id = base64_24(session["client_id"].as_str().unwrap());
            Session::new(
                unhex(session["secret"].as_str().unwrap()),
                client_id,
                unhex(session["nonce"].as_str().unwrap()),
            )
        })
        .collect();
    let id_key: Association = serde_json::from_value(json!({
        "id": "", "key": json["id_key"],
    }))
    .unwrap();
    let script = Script::default();
    let mut provider = KeePassXc::with_sessions(config(&hosts), script.clone(), move || {
        sessions.pop_front().expect("a session for each connection")
    });
    for step in json["steps"].as_array().unwrap() {
        let about = step["about"].as_str().unwrap();
        script
            .0
            .lock()
            .unwrap()
            .extend(step["messages"].as_array().unwrap().iter().cloned());
        let got: Result<Json, ProviderError> = match step["call"].as_str().unwrap() {
            "associate" => provider
                .associate_with(id_key.key)
                .map(|association| serde_json::to_value(association).unwrap()),
            "list" => provider.list().map(|metas| {
                metas
                    .into_iter()
                    .map(|meta| {
                        assert_eq!(meta.kind, Kind::Login);
                        assert_eq!(meta.scope, Scope::Local);
                        assert_eq!(meta.provider, "keepassxc");
                        json!({
                            "id": meta.id.0, "name": meta.name, "username": meta.username,
                            "hosts": meta.hosts, "revision": meta.revision,
                        })
                    })
                    .collect()
            }),
            "get" => provider
                .get(&ItemId(step["id"].as_str().unwrap().to_owned()))
                .map(|value| json!(value.expose_str().unwrap())),
            "watch" => provider
                .watch(step["cursor"].as_u64().unwrap())
                .map(|watch| {
                    let changes: Vec<Json> = watch
                        .changes
                        .into_iter()
                        .map(|change| match change {
                            Change::Added(meta) => json!({ "added": meta.id.0 }),
                            Change::Updated(meta) => {
                                json!({ "updated": [meta.id.0, meta.revision] })
                            }
                            Change::Removed(id) => json!({ "removed": id.0 }),
                        })
                        .collect();
                    json!({ "changes": changes, "cursor": watch.cursor })
                }),
            "put" => provider
                .put(Put {
                    id: None,
                    draft: Draft::new("x", Kind::Login, Scope::Local, Value::text("x")),
                    now: 1,
                })
                .map(|_| Json::Null),
            other => panic!("unknown call {other}"),
        };
        let got = match got {
            Ok(value) => json!({ "ok": value }),
            Err(error) => json!({ "error": error_name(&error) }),
        };
        assert_eq!(got, step["expect"], "{about}");
        assert!(
            script.0.lock().unwrap().is_empty(),
            "{about}: messages left"
        );
    }
    assert_eq!(provider.association().unwrap().id, "ekeys-test");
}

fn base64_24(text: &str) -> [u8; 24] {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD
        .decode(text)
        .unwrap()
        .try_into()
        .unwrap()
}

fn db(entries: Vec<Entry>) -> Arc<Mutex<Db>> {
    Arc::new(Mutex::new(Db {
        entries,
        approve: true,
        ..Db::default()
    }))
}

const INTRANET: &str = "c0ffee00c0ffee00c0ffee00c0ffee00";

fn entries() -> Vec<Entry> {
    vec![
        Entry::new(
            INTRANET,
            "Intranet",
            "alice",
            "fake-intranet-1",
            "intranet.example.test",
        ),
        Entry::new(
            "0badc0de0badc0de0badc0de0badc0de",
            "GitHub (KeePassXC)",
            "alice",
            "fake-github-kp",
            "github.com",
        ),
    ]
}

#[test]
fn associates_once_and_the_caller_keeps_it() {
    let db = db(entries());
    let hosts = ["intranet.example.test", "github.com"];
    let provider = KeePassXc::new(config(&hosts), Fake::new(db.clone()));
    let info = provider.info();
    assert!(!info.writable);
    // Without an association nothing is asked for.
    let error = provider.list().unwrap_err();
    assert!(matches!(&error, ProviderError::Unavailable(why) if why.contains("not associated")));
    assert!(db.lock().unwrap().asked.is_empty());

    let association = provider.associate().unwrap();
    assert_eq!(association.id, "fake-1");
    assert_eq!(provider.list().unwrap().len(), 2);

    // A later run: the caller hands the association back; one
    // test-associate on the new connection.
    let kept: Association =
        serde_json::from_str(&serde_json::to_string(&association).unwrap()).unwrap();
    db.lock().unwrap().asked.clear();
    let again = KeePassXc::new(config(&hosts), Fake::new(db.clone())).with_association(kept);
    let value = again.get(&ItemId(INTRANET.into())).unwrap();
    assert_eq!(value.expose_str(), Some("fake-intranet-1"));
    assert_eq!(
        db.lock().unwrap().asked,
        [
            "change-public-keys",
            "test-associate",
            "get-logins",
            "get-logins",
            "get-logins"
        ]
    );

    // An association KeePassXC does not know.
    let forged = Association {
        id: "fake-1".into(),
        key: [1; 32],
    };
    let stranger = KeePassXc::new(config(&hosts), Fake::new(db.clone())).with_association(forged);
    assert!(
        matches!(stranger.list(), Err(ProviderError::Unavailable(why)) if why.contains("not associated"))
    );

    // A declined association.
    db.lock().unwrap().approve = false;
    let declined = KeePassXc::new(config(&hosts), Fake::new(db));
    assert!(declined.associate().is_err());
    assert!(declined.association().is_none());
}

#[test]
fn watch_diffs_polls_and_survives_a_lock() {
    let db = db(entries());
    let mut provider = KeePassXc::new(
        config(&["intranet.example.test", "github.com"]),
        Fake::new(db.clone()),
    );
    provider.associate().unwrap();
    let first = provider.watch(0).unwrap();
    assert_eq!(first.changes.len(), 2);
    assert!(first.changes.iter().all(|c| matches!(c, Change::Added(_))));
    // Nothing changed: nothing to report.
    let same = provider.watch(first.cursor).unwrap();
    assert!(same.changes.is_empty());
    // A new password is a new revision; a deleted entry is removed.
    {
        let mut db = db.lock().unwrap();
        db.entries[0].password = "fake-intranet-2".into();
        db.entries.remove(1);
    }
    let next = provider.watch(same.cursor).unwrap();
    assert_eq!(next.changes.len(), 2, "{:?}", next.changes);
    assert!(
        next.changes.iter().any(
            |c| matches!(c, Change::Removed(id) if id.0 == "0badc0de0badc0de0badc0de0badc0de")
        )
    );
    assert!(
        next.changes
            .iter()
            .any(|c| matches!(c, Change::Updated(meta) if meta.revision == 2))
    );
    // Locked: unavailable; unlocked: back, on a new session.
    db.lock().unwrap().locked = true;
    assert!(matches!(
        provider.watch(next.cursor),
        Err(ProviderError::Unavailable(_))
    ));
    db.lock().unwrap().locked = false;
    let after = provider.watch(next.cursor).unwrap();
    assert!(after.changes.is_empty());
    assert_eq!(
        provider.get(&ItemId(INTRANET.into())).unwrap().expose_str(),
        Some("fake-intranet-2")
    );
}

/// Keys with the local vault first, then KeePassXC: the vault answers what
/// it holds, KeePassXC what the vault lacks.
#[test]
fn lookup_order_vault_then_keepassxc() {
    let mut user = User::new();
    let mut vault = user.device().vault;
    vault.create_user_space().unwrap();
    put_items(&mut vault, true, true);
    let db = db(entries());
    let keepassxc = KeePassXc::new(
        config(&["github.com", "intranet.example.test"]),
        Fake::new(db),
    );
    keepassxc.associate().unwrap();
    let audit = MemoryAudit::default();
    let mut keys = Keys::new(policy(), Box::new(Tee(audit.clone(), Some(vault.clone()))));
    assert!(keys.add_provider(Box::new(vault)));
    assert!(keys.add_provider(Box::new(keepassxc)));

    let person = Ask::new(who("device:mint"), 7000);
    let listed: Vec<(String, String)> = keys
        .list(&person)
        .into_iter()
        .map(|meta| (meta.provider, meta.name))
        .collect();
    let first_keepassxc = listed.iter().position(|(p, _)| p == "keepassxc").unwrap();
    assert!(listed[..first_keepassxc].iter().all(|(p, _)| p == "vault"));
    assert_eq!(listed.len(), 6 + 2);

    let kinds = [Kind::Login, Kind::Token];
    // Both hold a github.com secret: the vault's comes first.
    let github = keys
        .find(&person, Action::Use, &Where::host("github.com"), &kinds)
        .unwrap();
    assert_eq!(
        (github.provider.as_str(), github.name.as_str()),
        ("vault", "github-token")
    );
    // Only KeePassXC knows the intranet.
    let intranet = keys
        .find(
            &person,
            Action::Use,
            &Where::host("intranet.example.test"),
            &kinds,
        )
        .unwrap();
    assert_eq!(intranet.provider, "keepassxc");
    let password = keys
        .use_secret(
            &person,
            &intranet.item(),
            &Where::host("intranet.example.test"),
            |_, value| value.expose_str().unwrap().to_owned(),
        )
        .unwrap();
    assert_eq!(password, "fake-intranet-1");
    assert_eq!(
        audit.records().last().unwrap().outcome.to_string(),
        "allowed"
    );
    // A KeePassXC item is bound to the hosts it was found for.
    let elsewhere = keys.use_secret(
        &person,
        &intranet.item(),
        &Where::host("github.com"),
        |_, _| (),
    );
    assert_eq!(elsewhere.unwrap_err(), Error::Denied(Reason::NotBound));
    // git asks the same way.
    let out = git::run(
        &mut keys,
        &person,
        "get",
        "protocol=https\nhost=intranet.example.test\n\n",
    );
    assert_eq!(out, "username=alice\npassword=fake-intranet-1\n");
    // Read-only: no put, no rotate.
    let draft = Draft::new("new", Kind::Login, Scope::Local, Value::text("x"));
    assert_eq!(
        keys.put(&person, "keepassxc", draft).unwrap_err(),
        Error::Denied(Reason::ReadOnly)
    );
    assert_eq!(
        keys.rotate(&person, &intranet.item(), None).unwrap_err(),
        Error::Denied(Reason::ReadOnly)
    );
}
