# Writes fixtures/ekeys/keepassxc.json: KeePassXC browser-protocol
# exchanges computed outside the crate, with PyNaCl (libsodium).
#
#   python3 -I crates/ekeys/tests/vectors/keepassxc.py > fixtures/ekeys/keepassxc.json
#
# The server side plays KeePassXC 2.8.0 as observed on a throwaway
# database: answers carry the request's nonce + 1, outside and inside.

import base64
import json

from nacl.public import Box, PrivateKey, PublicKey


def b64(data):
    return base64.b64encode(bytes(data)).decode()


def inc(nonce):
    nonce = bytearray(nonce)
    for i in range(24):
        nonce[i] = (nonce[i] + 1) & 255
        if nonce[i]:
            break
    return bytes(nonce)


def compact(obj):
    return json.dumps(obj, separators=(",", ":"))


SERVER = PrivateKey(bytes(range(0xA0, 0xC0)))
ID_KEY = PrivateKey(bytes(range(0x60, 0x80))).public_key
HASH = "015a198ef7f44f5e19aeee0c127af5e0fdc1862da849ed87f70ec7138c6055d1"
VERSION = "2.8.0"
ASSOCIATION = {"id": "ekeys-test", "key": b64(ID_KEY)}
A = "a1" * 16
B = "b2" * 16


class Client:
    def __init__(self, secret, client_id, nonce):
        self.secret = PrivateKey(secret)
        self.client_id = b64(client_id)
        self.nonce = nonce
        self.first = nonce
        self.box = Box(self.secret, SERVER.public_key)

    def session(self):
        return {
            "secret": self.secret.encode().hex(),
            "client_id": self.client_id,
            "nonce": self.first.hex(),
        }

    def take(self):
        request = self.nonce
        self.nonce = inc(inc(request))
        return request, inc(request)

    def change_public_keys(self, out):
        request, answer = self.take()
        out.append({"send": compact({
            "action": "change-public-keys",
            "publicKey": b64(self.secret.public_key),
            "nonce": b64(request),
            "clientID": self.client_id,
        })})
        out.append({"receive": compact({
            "action": "change-public-keys",
            "nonce": b64(answer),
            "publicKey": b64(SERVER.public_key),
            "success": "true",
            "version": VERSION,
        })})

    def call(self, out, message, answer=None, error=None, raw=None):
        """Sends `message`; KeePassXC answers `answer` (sealed), an `error`
        [code, text] in the clear, or `raw` as it stands."""
        request, reply = self.take()
        plain = compact(message)
        sealed = self.box.encrypt(plain.encode(), request).ciphertext
        out.append({"send": compact({
            "action": message["action"],
            "message": b64(sealed),
            "nonce": b64(request),
            "clientID": self.client_id,
        }), "plain": plain})
        if raw is not None:
            out.append({"receive": raw})
            return
        if error is not None:
            out.append({"receive": compact({
                "action": message["action"],
                "error": error[1],
                "errorCode": str(error[0]),
            })})
            return
        inner = dict(answer, nonce=b64(reply), success="true", version=VERSION)
        # KeePassXC indents what it seals.
        inner_text = json.dumps(inner, indent=4, sort_keys=True)
        sealed = Box(SERVER, self.secret.public_key).encrypt(inner_text.encode(), reply).ciphertext
        out.append({"receive": compact({
            "action": message["action"],
            "message": b64(sealed),
            "nonce": b64(reply),
        }), "plain": inner_text})


def get_logins(host):
    return {"action": "get-logins", "url": "https://" + host, "keys": [ASSOCIATION]}


def login(uuid, name, user, password):
    return {"group": "Root", "login": user, "name": name, "password": password,
            "stringFields": [], "uuid": uuid}


one = Client(bytes(range(0x01, 0x21)), bytes([9] * 24), bytes(24))
two = Client(bytes(range(0x21, 0x41)), bytes([10] * 24), bytes([0xFE, 0xFF] + [7] * 22))

steps = []

out = []
one.change_public_keys(out)
one.call(out, {"action": "associate", "key": b64(one.secret.public_key), "idKey": b64(ID_KEY)},
         {"hash": HASH, "id": "ekeys-test"})
steps.append({"about": "associate: change-public-keys, then associate; the person confirmed and named it",
              "call": "associate", "messages": out, "expect": {"ok": ASSOCIATION}})

out = []
one.call(out, get_logins("login.example.test"), {
    "count": 2, "hash": HASH, "id": "",
    "entries": [login(A.upper(), "Example login", "alice", "fake-password-1"),
                login(B, "Shared login", "bob", "fake-password-2")]})
second = []
one.call(second, get_logins("other.example.test"), {
    "count": 1, "hash": HASH, "id": "", "entries": [login(B, "Shared login", "bob", "fake-password-2")]})
# A notification comes before the answer and is skipped.
out.append(second[0])
out.append({"receive": compact({"action": "database-unlocked"})})
out.append(second[1])
steps.append({"about": "list: the session is open, one get-logins per host; a UUID is lower-cased; B on both hosts",
              "call": "list", "messages": out, "expect": {"ok": [
                  {"id": A, "name": "Example login", "username": "alice", "hosts": ["login.example.test"], "revision": 1},
                  {"id": B, "name": "Shared login", "username": "bob",
                   "hosts": ["login.example.test", "other.example.test"], "revision": 1}]}})

out = []
one.call(out, get_logins("login.example.test"), {
    "count": 2, "hash": HASH, "id": "",
    "entries": [login(A, "Example login", "alice", "fake-password-1"),
                login(B, "Shared login", "bob", "fake-password-2")]})
steps.append({"about": "get: asks the item's first host again", "call": "get", "id": B,
              "messages": out, "expect": {"ok": "fake-password-2"}})

out = []
one.call(out, get_logins("login.example.test"), error=[1, "Database not opened"])
steps.append({"about": "list while locked: unavailable, and the session is dropped", "call": "list",
              "messages": out, "expect": {"error": "unavailable"}})

out = []
two.change_public_keys(out)
two.call(out, {"action": "test-associate", "id": "ekeys-test", "key": b64(ID_KEY)},
         {"hash": HASH, "id": "ekeys-test"})
two.call(out, get_logins("login.example.test"), {
    "count": 2, "hash": HASH, "id": "",
    "entries": [login(A, "Example login", "alice", "fake-password-1b"),
                login(B, "Shared login", "bob", "fake-password-2")]})
two.call(out, get_logins("other.example.test"), error=[15, "No logins found"])
stale = out[-3]["receive"]
steps.append({"about": "watch from 0: a new session, test-associate; A's password changed, B left other.example.test",
              "call": "watch", "cursor": 0, "messages": out, "expect": {"ok": {
                  "changes": [{"added": A}, {"added": B}, {"updated": [A, 2]}, {"updated": [B, 2]}],
                  "cursor": 4}}})

steps.append({"about": "put: read-only, nothing is sent", "call": "put", "messages": [],
              "expect": {"error": "read_only"}})

out = []
two.call(out, get_logins("login.example.test"), raw=stale)
steps.append({"about": "get with a replayed answer: its nonce is not this request's, refused",
              "call": "get", "id": A, "messages": out, "expect": {"error": "unavailable"}})

print(json.dumps({
    "about": "KeePassXC browser-protocol exchanges, in order, for a provider configured with the hosts below. "
             "`sessions` are the client keys of each new connection, in order; the server's key is "
             "a0 a1 … bf. Each step is one provider call: `messages` are what the provider must send "
             "(`send`, exactly) and what KeePassXC answers (`receive`); `plain` is the sealed part, for reading. "
             "Computed with PyNaCl by crates/ekeys/tests/vectors/keepassxc.py.",
    "hosts": ["login.example.test", "other.example.test"],
    "sessions": [one.session(), two.session()],
    "id_key": b64(ID_KEY),
    "steps": steps,
}, indent=2, ensure_ascii=False))
