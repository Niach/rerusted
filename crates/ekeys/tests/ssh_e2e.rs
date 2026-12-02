#![cfg(unix)]

//! The ssh-agent against OpenSSH's own tools: `ssh-add -L` lists the key,
//! `ssh-keygen -Y sign` signs through the agent and `ssh-keygen -Y verify`
//! accepts the signature. Skipped where OpenSSH is not installed.

mod common;

use std::os::unix::net::UnixListener;
use std::process::Command;

use common::{Setup, World, who};
use ekeys::Ask;
use ekeys::consumers::ssh_agent;

fn installed(tool: &str) -> bool {
    Command::new(tool).arg("-?").output().is_ok()
}

#[test]
fn openssh_signs_through_the_agent() {
    if !installed("ssh-keygen") || !installed("ssh-add") {
        eprintln!("OpenSSH is not installed: skipped");
        return;
    }
    let dir = std::env::temp_dir().join(format!("ekeys-ssh-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("agent.sock");
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket).unwrap();

    let world = World::new(Setup::Vault);
    let public = world
        .keys
        .list(&Ask::new(who("device:mint"), 0))
        .into_iter()
        .find(|meta| meta.name == "deploy-key")
        .unwrap()
        .public
        .unwrap();
    let mut keys = world.keys;
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            let _ = ssh_agent::serve(&mut keys, || Ask::new(who("device:mint"), 7000), stream);
        }
    });

    let listed = Command::new("ssh-add")
        .arg("-L")
        .env("SSH_AUTH_SOCK", &socket)
        .output()
        .unwrap();
    assert!(listed.status.success(), "{listed:?}");
    assert_eq!(
        String::from_utf8(listed.stdout).unwrap().trim(),
        format!("{public} deploy-key")
    );

    let key_file = dir.join("deploy-key.pub");
    std::fs::write(&key_file, format!("{public}\n")).unwrap();
    let data = dir.join("message");
    std::fs::write(&data, b"a commit to sign\n").unwrap();
    let signed = Command::new("ssh-keygen")
        .args(["-Y", "sign", "-n", "git", "-f"])
        .arg(&key_file)
        .arg(&data)
        .env("SSH_AUTH_SOCK", &socket)
        .output()
        .unwrap();
    assert!(signed.status.success(), "{signed:?}");

    let signers = dir.join("allowed_signers");
    std::fs::write(&signers, format!("ci@example.com {public}\n")).unwrap();
    let verified = Command::new("ssh-keygen")
        .args(["-Y", "verify", "-n", "git", "-I", "ci@example.com", "-f"])
        .arg(&signers)
        .arg("-s")
        .arg(dir.join("message.sig"))
        .stdin(std::fs::File::open(&data).unwrap())
        .output()
        .unwrap();
    assert!(verified.status.success(), "{verified:?}");
    std::fs::remove_dir_all(&dir).unwrap();
}
