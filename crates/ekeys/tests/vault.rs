//! The local vault across devices: sync, scopes, removal and rotation,
//! what a relay sees, restore, watch, concurrent revisions.

mod common;

use common::{User, sync, sync_all};
use ekeys::{Change, Draft, ItemId, Kind, LocalVault, Provider, ProviderError, Put, Scope, Value};

fn put(vault: &mut LocalVault, name: &str, scope: Scope, text: &str) -> ekeys::Meta {
    vault
        .put(Put {
            id: None,
            draft: Draft::new(name, Kind::Token, scope, Value::text(text)),
            now: 10,
        })
        .unwrap()
}

fn read(vault: &LocalVault, id: &ItemId) -> Option<String> {
    let value = vault.get(id).ok()?;
    Some(value.expose_str().unwrap().to_owned())
}

fn update(vault: &mut LocalVault, meta: &ekeys::Meta, text: &str) -> ekeys::Meta {
    vault
        .put(Put {
            id: Some(meta.id.clone()),
            draft: Draft::from_meta(meta, Value::text(text)),
            now: 20,
        })
        .unwrap()
}

/// Two devices of one user, both in the user space.
fn pair() -> (User, LocalVault, LocalVault) {
    let mut user = User::new();
    let a = user.device().vault;
    let b = user.device().vault;
    let space = a.create_user_space().unwrap();
    sync(&a, &b);
    a.admit_device(b.device()).unwrap();
    sync(&a, &b);
    b.join_user_space(space);
    (user, a, b)
}

#[test]
fn user_items_sync_and_local_items_stay() {
    let (_, mut a, mut b) = pair();
    let user = put(&mut a, "github-token", Scope::User, "ghp_one");
    let local = put(&mut a, "wifi", Scope::Local, "hunter2");
    sync(&a, &b);
    assert_eq!(read(&b, &user.id).as_deref(), Some("ghp_one"));
    assert_eq!(b.meta(&user.id).unwrap().name, "github-token");
    assert_eq!(b.meta(&local.id), Err(ProviderError::NotFound));
    // And back: an update on the second device reaches the first.
    let held = b.meta(&user.id).unwrap();
    let updated = update(&mut b, &held, "ghp_two");
    assert_eq!(updated.revision, 2);
    sync(&a, &b);
    assert_eq!(read(&a, &user.id).as_deref(), Some("ghp_two"));
    assert_eq!(a.list().unwrap().len(), 2);
    assert_eq!(b.list().unwrap().len(), 1);
}

#[test]
fn a_relay_sees_neither_names_nor_values() {
    let (_, mut a, b) = pair();
    put(&mut a, "very-secret-name", Scope::User, "very-secret-value");
    sync(&a, &b);
    let needle = |hay: &[u8], needle: &[u8]| hay.windows(needle.len()).any(|w| w == needle);
    for entry in a.entries() {
        assert!(!needle(&entry.bytes, b"very-secret-name"));
        assert!(!needle(&entry.bytes, b"very-secret-value"));
        assert!(!needle(&entry.bytes, b"github"));
    }
}

#[test]
fn revoking_a_device_rotates_and_reseals() {
    let mut user = User::new();
    let mut a = user.device().vault;
    let b = user.device().vault;
    let c = user.device().vault;
    let space = a.create_user_space().unwrap();
    sync_all(&[&a, &b, &c]);
    a.admit_device(b.device()).unwrap();
    a.admit_device(c.device()).unwrap();
    sync_all(&[&a, &b, &c]);
    b.join_user_space(space);
    c.join_user_space(space);
    let before = put(&mut a, "deploy-token", Scope::User, "before");
    sync_all(&[&a, &b, &c]);
    assert_eq!(read(&c, &before.id).as_deref(), Some("before"));

    let resealed = a.revoke_device(c.device()).unwrap();
    assert_eq!(resealed, vec![before.id.clone()]);
    assert_eq!(a.exposed(), vec![before.id.clone()]);
    let after = put(&mut a, "new-token", Scope::User, "after");
    sync_all(&[&a, &b, &c]);

    // The remaining device reads the re-sealed and the new item.
    assert_eq!(read(&b, &before.id).as_deref(), Some("before"));
    assert_eq!(b.meta(&before.id).unwrap().revision, 2);
    assert_eq!(read(&b, &after.id).as_deref(), Some("after"));
    // The revoked device reads nothing written under the new epoch: neither
    // the new item nor the re-sealed revision. It keeps what it had.
    assert_eq!(c.meta(&after.id), Err(ProviderError::NotFound));
    assert_eq!(c.meta(&before.id).unwrap().revision, 1);
    // What it writes from now on counts nowhere.
    let mut c = c;
    let _ = c.put(Put {
        id: None,
        draft: Draft::new("planted", Kind::Token, Scope::User, Value::text("x")),
        now: 30,
    });
    sync_all(&[&a, &b, &c]);
    assert!(a.list().unwrap().iter().all(|meta| meta.name != "planted"));
}

#[test]
fn team_items_reach_members_only_and_rotate_on_removal() {
    let (mut user, mut a, b) = pair();
    let mut other = User::new();
    let teammate = other.device().vault;
    let outsider = user.device().vault;
    let team = a.create_team_space().unwrap();
    sync_all(&[&a, &b, &teammate, &outsider]);
    a.add_member(team, teammate.device()).unwrap();
    sync_all(&[&a, &b, &teammate, &outsider]);
    teammate.add_team_space(team);
    outsider.add_team_space(team);
    let shared = put(&mut a, "staging-db", Scope::Team(team), "pw-1");
    sync_all(&[&a, &b, &teammate, &outsider]);
    assert_eq!(read(&teammate, &shared.id).as_deref(), Some("pw-1"));
    assert_eq!(teammate.meta(&shared.id).unwrap().scope, Scope::Team(team));
    // The user's second device is no member of that team, nor is a
    // stranger: they hold the entries and read nothing.
    assert_eq!(read(&b, &shared.id), None);
    assert_eq!(read(&outsider, &shared.id), None);

    let resealed = a.remove_member(team, teammate.device()).unwrap();
    assert_eq!(resealed, vec![shared.id.clone()]);
    let later = put(&mut a, "prod-db", Scope::Team(team), "pw-2");
    sync_all(&[&a, &b, &teammate, &outsider]);
    assert_eq!(read(&teammate, &later.id), None);
    assert_eq!(teammate.meta(&shared.id).unwrap().revision, 1);
}

#[test]
fn restore_gives_the_same_items() {
    let (_, mut a, _) = pair();
    let one = put(&mut a, "one", Scope::User, "1");
    let two = put(&mut a, "two", Scope::User, "2");
    update(&mut a, &one, "1b");
    let restored = LocalVault::restore(
        a.seed(),
        a.entries(),
        a.proofs(),
        a.user_space(),
        a.team_spaces(),
    )
    .unwrap();
    assert_eq!(restored.list().unwrap(), a.list().unwrap());
    assert_eq!(read(&restored, &one.id).as_deref(), Some("1b"));
    assert_eq!(read(&restored, &two.id).as_deref(), Some("2"));
}

#[test]
fn watch_reports_puts_and_synced_changes() {
    let (_, mut a, mut b) = pair();
    let start = b.watch(0).unwrap().cursor;
    let meta = put(&mut a, "token", Scope::User, "v1");
    sync(&a, &b);
    let watch = b.watch(start).unwrap();
    assert_eq!(watch.changes.len(), 1);
    assert!(matches!(&watch.changes[0], Change::Added(added) if added.id == meta.id));
    update(&mut a, &meta, "v2");
    sync(&a, &b);
    let next = b.watch(watch.cursor).unwrap();
    assert!(matches!(&next.changes[..], [Change::Updated(updated)] if updated.revision == 2));
    assert!(b.watch(next.cursor).unwrap().changes.is_empty());
}

#[test]
fn concurrent_revisions_agree() {
    let (_, mut a, mut b) = pair();
    let meta = put(&mut a, "token", Scope::User, "v1");
    sync(&a, &b);
    // Both write revision 2 without having seen the other.
    update(&mut a, &meta, "from-a");
    update(&mut b, &meta, "from-b");
    sync(&a, &b);
    let winner = read(&a, &meta.id).unwrap();
    assert_eq!(read(&b, &meta.id).unwrap(), winner);
    let lower = if a.device() < b.device() {
        "from-a"
    } else {
        "from-b"
    };
    assert_eq!(winner, lower);
}

#[test]
fn puts_are_checked() {
    let (_, mut a, _) = pair();
    let bad_seed = a.put(Put {
        id: None,
        draft: Draft::new("key", Kind::SshKey, Scope::User, Value::text("short")),
        now: 1,
    });
    assert_eq!(bad_seed, Err(ProviderError::Shape));
    let unknown_team = a.put(Put {
        id: None,
        draft: Draft::new(
            "x",
            Kind::Token,
            Scope::Team(teamlog::TeamId([9; 32])),
            Value::text("x"),
        ),
        now: 1,
    });
    assert_eq!(unknown_team, Err(ProviderError::Scope));
    let missing = a.put(Put {
        id: Some(ItemId("nope".into())),
        draft: Draft::new("x", Kind::Token, Scope::User, Value::text("x")),
        now: 1,
    });
    assert_eq!(missing, Err(ProviderError::NotFound));
}
