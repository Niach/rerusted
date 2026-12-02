//! Time-based one-time passwords, RFC 6238 over HOTP (RFC 4226).

use hmac::{Hmac, KeyInit, Mac};
use sha1::Sha1;
use sha2::{Sha256, Sha512};

use crate::item::{Algorithm, TotpParams};

fn mac<M: Mac + KeyInit>(secret: &[u8], counter: &[u8; 8]) -> Vec<u8> {
    let mut mac = <M as KeyInit>::new_from_slice(secret).expect("HMAC takes a key of any length");
    mac.update(counter);
    mac.finalize().into_bytes().to_vec()
}

/// The code of the step `now` falls in, `digits` long with leading zeros.
/// `None` for a period of 0 or more than 9 digits.
pub fn code(secret: &[u8], params: TotpParams, now: u64) -> Option<String> {
    if params.period == 0 || !(1..=9).contains(&params.digits) {
        return None;
    }
    let counter = (now / params.period).to_be_bytes();
    let mut hash = match params.algorithm {
        Algorithm::Sha1 => mac::<Hmac<Sha1>>(secret, &counter),
        Algorithm::Sha256 => mac::<Hmac<Sha256>>(secret, &counter),
        Algorithm::Sha512 => mac::<Hmac<Sha512>>(secret, &counter),
    };
    let offset = usize::from(hash[hash.len() - 1] & 0x0f);
    let binary =
        u32::from_be_bytes(hash[offset..offset + 4].try_into().expect("4 bytes")) & 0x7fff_ffff;
    hash.iter_mut().for_each(|byte| *byte = 0);
    let code = binary % 10u32.pow(params.digits);
    Some(format!("{code:0width$}", width = params.digits as usize))
}
