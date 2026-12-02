//! The fixtures in `fixtures/ekeys/`, replayed. They are the spec.

mod common;

use common::{SETUPS, Setup, World, fixture, metas, policy, value, who};
use ekeys::consumers::{git, ssh_agent};
use ekeys::item::{Algorithm, TotpParams};
use ekeys::policy::normalize_remote;
use ekeys::{Action, Answer, Ask, ItemRef, Kind, Scope, Where, totp};
use serde_json::Value as Json;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).unwrap())
        .collect()
}

#[test]
fn remotes() {
    for case in fixture("remotes")["cases"].as_array().unwrap() {
        let (url, expect) = (case[0].as_str().unwrap(), case[1].as_str().unwrap());
        assert_eq!(normalize_remote(url), expect, "{url}");
    }
}

#[test]
fn totp_vectors() {
    let json = fixture("totp");
    for case in json["cases"].as_array().unwrap() {
        let at = case["at"].as_u64().unwrap();
        for (name, algorithm) in [
            ("sha1", Algorithm::Sha1),
            ("sha256", Algorithm::Sha256),
            ("sha512", Algorithm::Sha512),
        ] {
            let params = TotpParams {
                digits: 8,
                period: 30,
                algorithm,
            };
            let secret = json["secrets"][name].as_str().unwrap().as_bytes();
            assert_eq!(
                totp::code(secret, params, at).unwrap(),
                case[name].as_str().unwrap(),
                "{name} at {at}"
            );
        }
    }
}

#[test]
fn policy_cases() {
    let json = fixture("policy");
    let policy = policy();
    let metas = metas();
    let item = |name: &str| metas.iter().find(|meta| meta.name == name).unwrap();
    for case in json["cases"].as_array().unwrap() {
        let action: Action = serde_json::from_value(case["action"].clone()).unwrap();
        let target = case
            .get("where")
            .map(|w| Where::parse(w.as_str().unwrap()).unwrap());
        let decision = policy.decide(
            &who(case["who"].as_str().unwrap()),
            action,
            item(case["item"].as_str().unwrap()),
            target.as_ref(),
        );
        assert_eq!(
            decision.as_text(),
            case["expect"].as_str().unwrap(),
            "{case}"
        );
    }
    for case in json["lists"].as_array().unwrap() {
        let asker = who(case["who"].as_str().unwrap());
        let mut listed: Vec<&str> = metas
            .iter()
            .filter(|meta| policy.lists(&asker, meta))
            .map(|meta| meta.name.as_str())
            .collect();
        listed.sort();
        let expect: Vec<&str> = case["expect"]
            .as_array()
            .unwrap()
            .iter()
            .map(|name| name.as_str().unwrap())
            .collect();
        assert_eq!(listed, expect, "{asker}");
    }
}

/// What a step returned, in the fixture's terms.
fn outcome(world: &mut World, step: &Json) -> Json {
    let ask = Ask::new(
        who(step["who"].as_str().unwrap()),
        step["now"].as_u64().unwrap(),
    );
    let names = world.names();
    let item = || -> ItemRef { names[step["item"].as_str().unwrap()].clone() };
    let target = || Where::parse(step["where"].as_str().unwrap()).unwrap();
    let denied = |error: ekeys::Error| -> Json {
        let reason = error
            .reason()
            .unwrap_or_else(|| panic!("{error} at {step}"));
        serde_json::json!({ "denied": reason.as_str() })
    };
    let ok = |value: Json| serde_json::json!({ "ok": value });
    let meta_json = |meta: ekeys::Meta, step: &Json, before: Option<&ekeys::Meta>| -> Json {
        let mut out = serde_json::json!({ "revision": meta.revision, "updated": meta.updated });
        let expect = &step["expect"]["ok"];
        if expect.get("public_changed").is_some() {
            out["public_changed"] = Json::Bool(before.unwrap().public != meta.public);
        }
        if expect.get("scope").is_some() {
            out["scope"] = Json::String(meta.scope.name().to_owned());
        }
        out
    };
    match step["call"].as_str().unwrap() {
        "use" => match world.keys.use_secret(&ask, &item(), &target(), |_, value| {
            value.expose_str().unwrap().to_owned()
        }) {
            Ok(text) => ok(Json::String(text)),
            Err(error) => denied(error),
        },
        "sign" => {
            let data = step["data"].as_str().unwrap().as_bytes();
            match world.keys.sign(&ask, &item(), None, data) {
                Ok(signature) => ok(Json::String(hex(&signature))),
                Err(error) => denied(error),
            }
        }
        "totp" => match world.keys.totp(&ask, &item()) {
            Ok(code) => ok(Json::String(code)),
            Err(error) => denied(error),
        },
        "present" => {
            let sink = target();
            let before = world.sink.0.lock().unwrap().len();
            match world.keys.present(&ask, &item(), sink.value()) {
                Ok(()) => {
                    let got = world.sink.0.lock().unwrap();
                    assert_eq!(got.len(), before + 1);
                    ok(Json::String(format!("env received {}", got[before])))
                }
                Err(error) => denied(error),
            }
        }
        "reveal" => match world.keys.reveal(&ask, &item()) {
            Ok(value) => ok(Json::String(value.expose_str().unwrap().to_owned())),
            Err(error) => denied(error),
        },
        "find" => {
            let action: Action = serde_json::from_value(step["action"].clone()).unwrap();
            let kinds: Vec<Kind> = serde_json::from_value(step["kinds"].clone()).unwrap();
            match world.keys.find(&ask, action, &target(), &kinds) {
                Some(meta) => ok(Json::String(meta.name)),
                None => serde_json::json!({ "denied": "not_found" }),
            }
        }
        "list" => ok(Json::Array(
            world
                .keys
                .list(&ask)
                .into_iter()
                .map(|meta| Json::String(meta.name))
                .collect(),
        )),
        "rotate" => {
            let item = item();
            let before = world
                .keys
                .list(&Ask::new(who("device:mint"), 0))
                .into_iter()
                .find(|meta| meta.item() == item);
            match world.keys.rotate(&ask, &item, step.get("value").map(value)) {
                Ok(meta) => ok(meta_json(meta, step, before.as_ref())),
                Err(error) => denied(error),
            }
        }
        "put" => {
            let provider = names.values().next().unwrap().provider.clone();
            match world
                .keys
                .put(&ask, &provider, common::draft(&step["draft"]))
            {
                Ok(meta) => ok(meta_json(meta, step, None)),
                Err(error) => denied(error),
            }
        }
        "share" => {
            assert_eq!(step["team"], "$team");
            match world.keys.share(&ask, &item(), world.team) {
                Ok(meta) => {
                    assert_eq!(meta.scope, Scope::Team(world.team));
                    ok(meta_json(meta, step, None))
                }
                Err(error) => denied(error),
            }
        }
        other => panic!("unknown call {other}"),
    }
}

fn replay(setup: Setup) {
    let mut world = World::new(setup);
    let steps = fixture("consumer")["steps"].as_array().unwrap().clone();
    for (index, step) in steps.iter().enumerate() {
        let answer = step
            .get("prompt")
            .map(|answer| match answer.as_str().unwrap() {
                "approve" => Answer::Approve,
                "decline" => Answer::Decline,
                other => panic!("unknown answer {other}"),
            });
        world.prompt(answer);
        let records = world.audit.records().len();
        let got = outcome(&mut world, step);
        assert_eq!(got, step["expect"], "{setup:?}, step {index}: {step}");
        let written = &world.audit.records()[records..];
        match step.get("audit") {
            None => assert!(written.is_empty(), "{setup:?}, step {index}: {written:?}"),
            Some(expect) => {
                assert_eq!(written.len(), 1, "{setup:?}, step {index}");
                let record = &written[0];
                assert_eq!(record.outcome.to_string(), expect.as_str().unwrap());
                assert_eq!(record.who, who(step["who"].as_str().unwrap()));
                assert_eq!(record.at, step["now"].as_u64().unwrap());
                if let Some(name) = step.get("item").and_then(Json::as_str) {
                    let item = record.item.as_ref().expect("the record names the item");
                    assert_eq!(world.name_of(item), name, "{setup:?}, step {index}");
                }
                if let Some(target) = step.get("where").and_then(Json::as_str) {
                    assert_eq!(record.target, Where::parse(target));
                }
            }
        }
    }
    // In the vault setups the records are in the signed log as well: those
    // of the user's items in the user space, of local items on the device.
    if let Some(vault) = &world.vault {
        let in_log = vault.audit_log(Scope::User).len()
            + vault.audit_log(Scope::Local).len()
            + vault.audit_log(Scope::Team(world.team)).len();
        assert_eq!(in_log, world.audit.records().len(), "{setup:?}");
        // And the first device reads the second's records after a sync.
        if let Some(origin) = &world.origin {
            common::sync(origin, vault);
            assert_eq!(
                origin.audit_log(Scope::User),
                vault.audit_log(Scope::User),
                "{setup:?}"
            );
        }
    }
}

#[test]
fn consumer_memory() {
    replay(SETUPS[0]);
}

#[test]
fn consumer_vault() {
    replay(SETUPS[1]);
}

#[test]
fn consumer_vault_synced() {
    replay(SETUPS[2]);
}

#[test]
fn consumer_vault_restored() {
    replay(SETUPS[3]);
}

#[test]
fn git_credential() {
    for setup in common::SETUPS {
        let mut world = World::new(setup);
        for case in fixture("git-credential")["cases"].as_array().unwrap() {
            let input = case["input"].as_str().unwrap();
            let (operation, attributes) = input.split_once('\n').unwrap();
            let ask = Ask::new(who(case["who"].as_str().unwrap()), 5000);
            let output = git::run(&mut world.keys, &ask, operation, attributes);
            assert_eq!(
                output,
                case["output"].as_str().unwrap(),
                "{setup:?}: {case}"
            );
        }
    }
}

#[test]
fn ssh_agent_exchanges() {
    for setup in common::SETUPS {
        let mut world = World::new(setup);
        let ask = Ask::new(who("device:mint"), 6000);
        let json = fixture("ssh-agent");
        for exchange in json["exchanges"].as_array().unwrap() {
            let response = ssh_agent::respond(
                &mut world.keys,
                &ask,
                &unhex(exchange["request"].as_str().unwrap()),
            );
            assert_eq!(
                hex(&response),
                exchange["response"].as_str().unwrap(),
                "{setup:?}: {}",
                exchange["about"]
            );
        }
        // An agent that may sign only after a prompt sees the key, and the
        // signature waits for the person.
        let agent = Ask::new(who("agent:s1"), 6001);
        let identities = ssh_agent::respond(&mut world.keys, &agent, &unhex("000000010b"));
        assert_eq!(
            hex(&identities),
            json["exchanges"][0]["response"].as_str().unwrap()
        );
        let sign = unhex(json["exchanges"][1]["request"].as_str().unwrap());
        assert_eq!(
            hex(&ssh_agent::respond(&mut world.keys, &agent, &sign)),
            "0000000105"
        );
        world.prompt(Some(Answer::Approve));
        assert_eq!(
            hex(&ssh_agent::respond(&mut world.keys, &agent, &sign)),
            json["exchanges"][1]["response"].as_str().unwrap()
        );
        // An untrusted agent sees no key at all.
        let untrusted = Ask::new(who("agent:untrusted-1"), 6002);
        assert_eq!(
            hex(&ssh_agent::respond(
                &mut world.keys,
                &untrusted,
                &unhex("000000010b")
            )),
            "000000050c00000000"
        );
    }
}
