//! The KeePassXC provider against a real KeePassXC, fully isolated: a
//! throwaway database in a temporary directory, its own `HOME`, XDG
//! directories, `TMPDIR` and user name, no display (`offscreen`), no
//! session bus. It never sees the person's KeePassXC, config or socket.
//!
//! Ignored by default (it starts a KeePassXC for some seconds), and skipped
//! when `keepassxc` or `keepassxc-cli` is missing:
//!
//!     cargo test -p ekeys --test keepassxc_real -- --ignored
//!
//! `associate` needs a person to confirm a dialog, which no headless run
//! can click. The association is seeded instead: KeePassXC keeps it in the
//! database's custom data as `KPXC_BROWSER_<id>` = the id key, so the
//! database is imported from XML that already holds it. Access to entries
//! is confirmed by the config (`AlwaysAllowAccess`). KeePassXC starts
//! `--minimized`: showing its window crashes it on the offscreen platform.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ekeys::keepassxc::{Association, Config, KeePassXc, Socket, socket_path};
use ekeys::{Draft, ItemId, Kind, Provider, ProviderError, Put, Scope, Value};

const PASSWORD: &str = "throwaway-database-password";

/// The KeePassXC this test started, and its directory: killed and removed
/// when dropped.
struct Throwaway {
    dir: PathBuf,
    child: Option<Child>,
}

impl Drop for Throwaway {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn found(program: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(program).is_file()))
}

/// A command with nothing of this user's environment but `PATH`.
fn isolated(program: &str, dir: &Path) -> Command {
    let mut command = Command::new(program);
    command.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    command
        .env("HOME", dir.join("home"))
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .env("XDG_RUNTIME_DIR", dir.join("run"))
        .env("XDG_DATA_HOME", dir.join("data"))
        .env("XDG_CACHE_HOME", dir.join("cache"))
        .env("TMPDIR", dir.join("tmp"))
        .env("USER", "ekeys-test")
        .env("LANG", "C")
        .env("QT_QPA_PLATFORM", "offscreen")
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path={}", dir.join("no-bus").display()),
        )
        .current_dir(dir);
    command
}

fn uuid(byte: u8) -> String {
    STANDARD.encode([byte; 16])
}

fn database_xml(association: &Association) -> String {
    let entry = |uuid_byte: u8, title: &str, user: &str, password: &str, url: &str| {
        format!(
            "<Entry><UUID>{}</UUID>\
             <String><Key>Title</Key><Value>{title}</Value></String>\
             <String><Key>UserName</Key><Value>{user}</Value></String>\
             <String><Key>Password</Key><Value>{password}</Value></String>\
             <String><Key>URL</Key><Value>{url}</Value></String></Entry>",
            uuid(uuid_byte)
        )
    };
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\" standalone=\"yes\"?>\
         <KeePassFile><Meta><Generator>ekeys-test</Generator><DatabaseName>throwaway</DatabaseName>\
         <CustomData><Item><Key>KPXC_BROWSER_{}</Key><Value>{}</Value></Item></CustomData></Meta>\
         <Root><Group><UUID>{}</UUID><Name>Root</Name>{}{}</Group></Root></KeePassFile>",
        association.id,
        STANDARD.encode(association.key),
        uuid(1),
        entry(
            0xa1,
            "Example login",
            "alice",
            "fake-password-1",
            "https://login.example.test/sign-in"
        ),
        entry(
            0xb2,
            "Elsewhere",
            "bob",
            "fake-password-2",
            "https://elsewhere.example.test"
        ),
    )
}

fn start(association: &Association) -> Throwaway {
    // Short: the socket's path must fit `sun_path` (108 bytes).
    let mut random = [0u8; 4];
    getrandom::fill(&mut random).unwrap();
    let name: String = random.iter().map(|b| format!("{b:02x}")).collect();
    let dir = std::env::temp_dir().join(format!("ekx-{name}"));
    let mut throwaway = Throwaway {
        dir: dir.clone(),
        child: None,
    };
    for sub in ["home", "config/keepassxc", "run", "data", "cache", "tmp"] {
        std::fs::create_dir_all(dir.join(sub)).unwrap();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.join("run"), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let config = dir.join("config/keepassxc/keepassxc.ini");
    std::fs::write(
        &config,
        "[General]\nConfigVersion=2\nSingleInstance=false\n\
         [Browser]\nEnabled=true\nAlwaysAllowAccess=true\nUpdateBinaryPath=false\n\
         [GUI]\nCheckForUpdates=false\nShowTrayIcon=false\n",
    )
    .unwrap();
    std::fs::write(dir.join("db.xml"), database_xml(association)).unwrap();

    let mut import = isolated("keepassxc-cli", &dir)
        .args(["import", "-q", "-p", "-t", "100", "db.xml", "db.kdbx"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    writeln!(import.stdin.take().unwrap(), "{PASSWORD}\n{PASSWORD}").unwrap();
    assert!(import.wait().unwrap().success(), "keepassxc-cli import");

    let log = std::fs::File::create(dir.join("keepassxc.log")).unwrap();
    let mut child = isolated("keepassxc", &dir)
        .arg("--config")
        .arg(&config)
        .arg("--localconfig")
        .arg(dir.join("cache/keepassxc-local.ini"))
        // Showing the main window crashes KeePassXC 2.8.0 on the offscreen
        // platform (SIGSEGV in QWidgetPrivate::showChildren); minimized it
        // does not show it.
        .args(["--minimized", "--pw-stdin", "db.kdbx"])
        .stdin(Stdio::piped())
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .spawn()
        .unwrap();
    writeln!(child.stdin.take().unwrap(), "{PASSWORD}").unwrap();
    throwaway.child = Some(child);
    throwaway
}

#[test]
#[ignore = "starts a throwaway KeePassXC; run with --ignored"]
fn real_keepassxc() {
    if !found("keepassxc") || !found("keepassxc-cli") {
        eprintln!("skipped: keepassxc or keepassxc-cli is not installed");
        return;
    }
    let association = Association {
        id: "ekeys-test".into(),
        key: ekeys::keepassxc::protocol::new_id_key(),
    };
    // KeePassXC 2.8.0 sometimes crashes on start without a display
    // (SIGSEGV while showing its widgets); start a fresh one then.
    let mut attempt = 0;
    let (throwaway, mut provider, listed) = loop {
        attempt += 1;
        let mut throwaway = start(&association);
        // Only the socket in the throwaway runtime directory.
        let socket = socket_path(&throwaway.dir.join("run"));
        assert!(socket.starts_with(&throwaway.dir));
        assert!(socket.as_os_str().len() < 108, "{}", socket.display());
        let provider = KeePassXc::new(
            Config::new(&["login.example.test"]),
            Socket::new(socket, Duration::from_secs(10)),
        )
        .with_association(association.clone());
        // KeePassXC listens a moment after it starts: retry for a while.
        let deadline = Instant::now() + Duration::from_secs(30);
        let listed = loop {
            match provider.list() {
                Ok(listed) => break Some(listed),
                Err(error) => {
                    let child = throwaway.child.as_mut().unwrap();
                    let log = || std::fs::read_to_string(throwaway.dir.join("keepassxc.log"));
                    if let Some(status) = child.try_wait().unwrap() {
                        assert!(
                            attempt < 5,
                            "keepassxc exited ({status}): {error}\n{:?}",
                            log()
                        );
                        break None;
                    }
                    assert!(Instant::now() < deadline, "no answer: {error}\n{:?}", log());
                    std::thread::sleep(Duration::from_millis(250));
                }
            }
        };
        if let Some(listed) = listed {
            break (throwaway, provider, listed);
        }
    };
    assert_eq!(listed.len(), 1, "{listed:?}");
    let meta = &listed[0];
    assert_eq!(meta.id, ItemId("a1".repeat(16)));
    assert_eq!(meta.name, "Example login");
    assert_eq!(meta.username.as_deref(), Some("alice"));
    assert_eq!(meta.hosts, ["login.example.test"]);
    assert_eq!(meta.kind, Kind::Login);

    let value = provider.get(&meta.id).unwrap();
    assert_eq!(value.expose_str(), Some("fake-password-1"));

    let watch = provider.watch(0).unwrap();
    assert_eq!(watch.changes.len(), 1);
    assert!(provider.watch(watch.cursor).unwrap().changes.is_empty());

    let put = Put {
        id: None,
        draft: Draft::new("x", Kind::Login, Scope::Local, Value::text("x")),
        now: 1,
    };
    assert_eq!(provider.put(put), Err(ProviderError::ReadOnly));

    // An id key KeePassXC was never given is refused.
    let stranger = KeePassXc::new(
        Config::new(&["login.example.test"]),
        Socket::new(
            socket_path(&throwaway.dir.join("run")),
            Duration::from_secs(10),
        ),
    )
    .with_association(Association {
        id: "ekeys-test".into(),
        key: [1; 32],
    });
    assert!(
        matches!(stranger.list(), Err(ProviderError::Unavailable(why)) if why.contains("not associated"))
    );
}
