//! An ssh-agent (draft-ietf-sshm-ssh-agent) on [`Keys::list`] and
//! [`Keys::sign`]: Ed25519 keys only. The seed stays in the core; the agent
//! sees public keys and signatures.
//!
//! Answered: `REQUEST_IDENTITIES` and `SIGN_REQUEST`. Everything else,
//! adding and removing keys included, is `FAILURE`: keys come through
//! `put`.

use std::io::{self, Read, Write};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;

use crate::item::{Kind, Meta, put_string};
use crate::keys::{Ask, Keys};
use crate::policy::{Action, Decision};

const FAILURE: u8 = 5;
const REQUEST_IDENTITIES: u8 = 11;
const IDENTITIES_ANSWER: u8 = 12;
const SIGN_REQUEST: u8 = 13;
const SIGN_RESPONSE: u8 = 14;

/// The longest message read: the protocol's own limit is 256 KiB.
const MAX_MESSAGE: usize = 256 * 1024;

/// The wire blob of an item's public key.
fn blob(meta: &Meta) -> Option<Vec<u8>> {
    let public = meta.public.as_deref()?.strip_prefix("ssh-ed25519 ")?;
    STANDARD.decode(public.split(' ').next()?).ok()
}

/// The SSH keys `ask.who` may see and sign with, in lookup order.
fn identities(keys: &Keys, ask: &Ask) -> Vec<(Meta, Vec<u8>)> {
    keys.list(ask)
        .into_iter()
        .filter(|meta| meta.kind == Kind::SshKey)
        .filter(|meta| {
            !matches!(
                keys.policy().decide(&ask.who, Action::Sign, meta, None),
                Decision::Deny(_)
            )
        })
        .filter_map(|meta| {
            let blob = blob(&meta)?;
            Some((meta, blob))
        })
        .collect()
}

fn frame(body: Vec<u8>) -> Vec<u8> {
    let mut out = (body.len() as u32).to_be_bytes().to_vec();
    out.extend(body);
    out
}

fn failure() -> Vec<u8> {
    frame(vec![FAILURE])
}

/// Reads one SSH string from the front of `bytes`.
fn string<'a>(bytes: &mut &'a [u8]) -> Option<&'a [u8]> {
    let (length, rest) = bytes.split_first_chunk::<4>()?;
    let length = u32::from_be_bytes(*length) as usize;
    let (string, rest) = rest.split_at_checked(length)?;
    *bytes = rest;
    Some(string)
}

/// Answers one message (its type and body, without the length) with one
/// framed message.
pub fn handle(keys: &mut Keys, ask: &Ask, message: &[u8]) -> Vec<u8> {
    match message.split_first() {
        Some((&REQUEST_IDENTITIES, [])) => {
            let identities = identities(keys, ask);
            let mut body = vec![IDENTITIES_ANSWER];
            body.extend((identities.len() as u32).to_be_bytes());
            for (meta, blob) in identities {
                put_string(&mut body, &blob);
                put_string(&mut body, meta.name.as_bytes());
            }
            frame(body)
        }
        Some((&SIGN_REQUEST, mut rest)) => {
            let (Some(key), Some(data)) = (string(&mut rest), string(&mut rest)) else {
                return failure();
            };
            // The flags ask for RSA hashes, which Ed25519 does not have.
            if rest.len() != 4 {
                return failure();
            }
            let Some((meta, _)) = identities(keys, ask)
                .into_iter()
                .find(|(_, blob)| blob == key)
            else {
                return failure();
            };
            let Ok(signature) = keys.sign(ask, &meta.item(), None, data) else {
                return failure();
            };
            let mut inner = Vec::new();
            put_string(&mut inner, b"ssh-ed25519");
            put_string(&mut inner, &signature);
            let mut body = vec![SIGN_RESPONSE];
            put_string(&mut body, &inner);
            frame(body)
        }
        _ => failure(),
    }
}

/// Answers a framed request with a framed response.
pub fn respond(keys: &mut Keys, ask: &Ask, request: &[u8]) -> Vec<u8> {
    match request.split_first_chunk::<4>() {
        Some((length, message)) if u32::from_be_bytes(*length) as usize == message.len() => {
            handle(keys, ask, message)
        }
        _ => failure(),
    }
}

/// Serves one connection until the other side closes it. `ask` is called
/// for every message: who is on the other side, and the time.
pub fn serve(
    keys: &mut Keys,
    mut ask: impl FnMut() -> Ask,
    mut stream: impl Read + Write,
) -> io::Result<()> {
    loop {
        let mut length = [0u8; 4];
        match stream.read_exact(&mut length) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(error) => return Err(error),
        }
        let length = u32::from_be_bytes(length) as usize;
        if length == 0 || length > MAX_MESSAGE {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "message length"));
        }
        let mut message = vec![0u8; length];
        stream.read_exact(&mut message)?;
        let response = handle(keys, &ask(), &message);
        stream.write_all(&response)?;
        stream.flush()?;
    }
}
