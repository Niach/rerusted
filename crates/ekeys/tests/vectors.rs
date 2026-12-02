//! The sealing of the local vault against vectors computed outside the
//! crate (`vectors/vault-v1.txt`).

use ekeys::Kind;
use ekeys::Value;
use ekeys::vault::seal::{self, NO_TEAM, Sealed};

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).unwrap())
        .collect()
}

#[test]
fn vault_v1() {
    let text = include_str!("vectors/vault-v1.txt");
    let epoch: [u8; 32] = std::array::from_fn(|i| 0x40 + i as u8);
    let device_seed: [u8; 32] = std::array::from_fn(|i| 0x20 + i as u8);
    let team = [1u8; 32];
    let id = "00112233445566778899aabbccddeeff";
    let nonce: [u8; 24] = std::array::from_fn(|i| 0x80 + i as u8);
    let mut count = 0;
    for line in text
        .lines()
        .filter(|line| !line.starts_with('#') && !line.is_empty())
    {
        let fields: Vec<&str> = line.split(" | ").collect();
        let revision: u64 = fields[1].parse().unwrap();
        let kind = Kind::ALL
            .into_iter()
            .find(|kind| kind.byte() == fields[2].parse::<u8>().unwrap())
            .unwrap();
        let plain = unhex(fields[3]);
        let (key, team) = match fields[0] {
            "item" => (seal::item_key(&epoch, &team, id, revision), &team),
            "local" => (seal::local_key(&device_seed, id, revision), &NO_TEAM),
            other => panic!("unknown vector {other}"),
        };
        assert_eq!(key.to_vec(), unhex(fields[4]), "{line}");
        let sealed = Sealed {
            team,
            id,
            revision,
            kind,
        };
        let text = sealed.seal(&key, &nonce, &Value::new(plain.clone()));
        assert_eq!(text, unhex(fields[5]), "{line}");
        assert_eq!(sealed.open(&key, &nonce, &text).unwrap().expose(), plain);
        // Another revision or kind does not open it.
        let moved = Sealed {
            revision: revision + 1,
            ..sealed
        };
        assert!(moved.open(&key, &nonce, &text).is_none());
        count += 1;
    }
    assert_eq!(count, 4);
}
