//! A KeePassXC in memory: the server side of the browser protocol over a
//! few entries, behind the provider's `Transport`. For the tests that are
//! about the provider's behaviour; the bytes of the protocol are fixed by
//! `fixtures/ekeys/keepassxc.json`.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use crypto_box::aead::Aead;
use crypto_box::aead::generic_array::GenericArray;
use crypto_box::{PublicKey, SalsaBox, SecretKey};
use ekeys::keepassxc::Transport;
use ekeys::keepassxc::protocol::increment;
use serde_json::{Value as Json, json};

#[derive(Clone, Debug)]
pub struct Entry {
    pub uuid: String,
    pub name: String,
    pub login: String,
    pub password: String,
    pub host: String,
}

impl Entry {
    pub fn new(uuid: &str, name: &str, login: &str, password: &str, host: &str) -> Self {
        Self {
            uuid: uuid.into(),
            name: name.into(),
            login: login.into(),
            password: password.into(),
            host: host.into(),
        }
    }
}

/// What the fake holds; shared so a test can change it between calls.
#[derive(Default)]
pub struct Db {
    pub entries: Vec<Entry>,
    pub locked: bool,
    /// Whether the person confirms an `associate`.
    pub approve: bool,
    /// Associations by id: the id key in base64.
    pub associations: BTreeMap<String, String>,
    /// Every action asked for, in order.
    pub asked: Vec<String>,
}

pub struct Fake {
    pub db: Arc<Mutex<Db>>,
    server: SecretKey,
    clients: BTreeMap<String, SalsaBox>,
    outbox: VecDeque<String>,
}

impl Fake {
    pub fn new(db: Arc<Mutex<Db>>) -> Self {
        Self {
            db,
            server: SecretKey::from_bytes([0x5a; 32]),
            clients: BTreeMap::new(),
            outbox: VecDeque::new(),
        }
    }

    fn error(action: &str, code: u32, text: &str) -> String {
        json!({ "action": action, "error": text, "errorCode": code.to_string() }).to_string()
    }

    fn answer(&mut self, request: &Json) -> String {
        let action = request["action"].as_str().unwrap().to_owned();
        self.db.lock().unwrap().asked.push(action.clone());
        let client = request["clientID"].as_str().unwrap().to_owned();
        let nonce: [u8; 24] = STANDARD
            .decode(request["nonce"].as_str().unwrap())
            .unwrap()
            .try_into()
            .unwrap();
        let mut reply = nonce;
        increment(&mut reply);
        if action == "change-public-keys" {
            let key: [u8; 32] = STANDARD
                .decode(request["publicKey"].as_str().unwrap())
                .unwrap()
                .try_into()
                .unwrap();
            self.clients.insert(
                client,
                SalsaBox::new(&PublicKey::from_bytes(key), &self.server),
            );
            return json!({
                "action": action,
                "nonce": STANDARD.encode(reply),
                "publicKey": STANDARD.encode(self.server.public_key().to_bytes()),
                "success": "true",
                "version": "2.8.0",
            })
            .to_string();
        }
        let shared = &self.clients[&client];
        let sealed = STANDARD
            .decode(request["message"].as_str().unwrap())
            .unwrap();
        let plain = shared
            .decrypt(GenericArray::from_slice(&nonce), sealed.as_slice())
            .unwrap();
        let message: Json = serde_json::from_slice(&plain).unwrap();
        assert_eq!(message["action"], action);
        let mut db = self.db.lock().unwrap();
        if db.locked {
            return Self::error(&action, 1, "Database not opened");
        }
        let known = |db: &Db, id: &Json, key: &Json| {
            id.as_str()
                .and_then(|id| db.associations.get(id))
                .is_some_and(|held| Some(held.as_str()) == key.as_str())
        };
        let mut inner = match action.as_str() {
            "associate" => {
                if !db.approve {
                    return Self::error(&action, 6, "Action cancelled or denied");
                }
                let id = format!("fake-{}", db.associations.len() + 1);
                db.associations
                    .insert(id.clone(), message["idKey"].as_str().unwrap().to_owned());
                json!({ "id": id, "hash": "00" })
            }
            "test-associate" => {
                if !known(&db, &message["id"], &message["key"]) {
                    return Self::error(&action, 8, "KeePassXC association failed, try again");
                }
                json!({ "id": message["id"], "hash": "00" })
            }
            "get-logins" => {
                let key = &message["keys"][0];
                if !known(&db, &key["id"], &key["key"]) {
                    return Self::error(&action, 8, "KeePassXC association failed, try again");
                }
                let url = message["url"].as_str().unwrap();
                let host = url.strip_prefix("https://").unwrap();
                let entries: Vec<Json> = db
                    .entries
                    .iter()
                    .filter(|entry| entry.host == host)
                    .map(|entry| {
                        json!({
                            "uuid": entry.uuid, "name": entry.name, "login": entry.login,
                            "password": entry.password, "group": "Root", "stringFields": [],
                        })
                    })
                    .collect();
                if entries.is_empty() {
                    return Self::error(&action, 15, "No logins found");
                }
                json!({ "count": entries.len(), "entries": entries, "hash": "00", "id": "" })
            }
            other => return Self::error(other, 12, "Incorrect action"),
        };
        drop(db);
        inner["nonce"] = json!(STANDARD.encode(reply));
        inner["success"] = json!("true");
        let sealed = shared
            .encrypt(
                GenericArray::from_slice(&reply),
                inner.to_string().as_bytes(),
            )
            .unwrap();
        json!({
            "action": action,
            "message": STANDARD.encode(sealed),
            "nonce": STANDARD.encode(reply),
        })
        .to_string()
    }
}

impl Transport for Fake {
    fn send(&mut self, message: &str) -> Result<(), String> {
        let request: Json = serde_json::from_str(message).map_err(|e| e.to_string())?;
        let answer = self.answer(&request);
        self.outbox.push_back(answer);
        Ok(())
    }

    fn receive(&mut self) -> Result<String, String> {
        self.outbox
            .pop_front()
            .ok_or_else(|| "nothing to read".into())
    }

    fn reset(&mut self) {
        self.outbox.clear();
    }
}
