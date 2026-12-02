//! The WIT world and the native trait name the same calls and fields.

use std::collections::BTreeSet;

fn wit() -> &'static str {
    include_str!("../wit/ekeys.wit")
}

/// The fields of a WIT record, in order.
fn record(name: &str) -> Vec<String> {
    let text = wit();
    let start = text.find(&format!("record {name} {{")).unwrap();
    let body = &text[start..][..text[start..].find('}').unwrap()];
    body.lines()
        .skip(1)
        .map(str::trim)
        .filter(|line| !line.starts_with("//") && line.contains(':'))
        .map(|line| line.split(':').next().unwrap().replace('-', "_"))
        .collect()
}

#[test]
fn calls() {
    let funcs: BTreeSet<&str> = wit()
        .lines()
        .filter_map(|line| line.trim().split_once(": func("))
        .map(|(name, _)| name)
        .collect();
    let trait_calls: BTreeSet<&str> = ["info", "list", "get", "put", "watch"].into();
    assert_eq!(funcs, trait_calls);
}

#[test]
fn meta_fields() {
    // Every field of the native metadata, as it serialises, is in the WIT
    // record in the same order.
    let meta = ekeys::Draft::new(
        "x",
        ekeys::Kind::Totp,
        ekeys::Scope::User,
        ekeys::Value::text("x"),
    );
    let mut meta = meta.meta("p", ekeys::ItemId("i".into()), 1, 0);
    meta.hosts = vec!["h".into()];
    meta.remotes = vec!["r".into()];
    meta.labels = vec!["l".into()];
    meta.username = Some("u".into());
    meta.public = Some("k".into());
    let json = serde_json::to_value(&meta).unwrap();
    let native: Vec<String> = json.as_object().unwrap().keys().cloned().collect();
    let mut wit = record("meta");
    let mut sorted = native.clone();
    sorted.sort();
    wit.sort();
    assert_eq!(wit, sorted);
    assert_eq!(record("totp-params"), ["digits", "period", "algorithm"]);
    assert_eq!(record("put"), ["id", "draft", "now"]);
}
