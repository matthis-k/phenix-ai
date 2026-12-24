//! Plugin manifest format. The launcher's own unit tests cover loading.
#[path = "../build/manifest.rs"]
mod manifest;
use manifest::generate;

#[test]
fn an_empty_manifest_is_valid() {
    assert_eq!(generate("{}").unwrap(), "&[\n]\n");
}

#[test]
fn an_entry_can_name_any_crate() {
    let code = generate(
        r#"{"x": {"plugin": {"package": "out-of-tree", "entry": "out_of_tree::definition"}}}"#,
    )
    .unwrap();
    assert!(code.contains(r#"("x", || Ok(Box::new(::out_of_tree::definition()?)))"#));
}

#[test]
fn a_declaration_needs_no_crate() {
    let code = generate(
        r#"{"provider.x": {"provider": {
            "id": "x", "endpoint": "https://example.com/v1", "auth": {"header": "x-api-key"},
            "protocol": {"chat-completions": {"route": "chat"}}
        }}}"#,
    )
    .unwrap();
    for expected in [
        r#"provider("x", "https://example.com/v1""#,
        r#"ApiKey::header("x-api-key")?"#,
        r#"("chat-completions", "{\"route\":\"chat\"}")"#,
    ] {
        assert!(code.contains(expected), "{code}");
    }
}

#[test]
fn malformed_plugins_are_rejected() {
    for (plugin, reason) in [
        (r#"{}"#, "expected"),
        (r#"{"tool": {}}"#, "unknown variant `tool`"),
        (r#"{"provider": {}}"#, "missing field `id`"),
        (
            r#"{"plugin": {"entry": "a::b"}}"#,
            "missing field `package`",
        ),
        (
            r#"{"plugin": {"package": "a", "entry": "a::b", "id": "x"}}"#,
            "unknown field `id`",
        ),
        (
            r#"{"plugin": {"package": "a", "entry": "a::b(), evil"}}"#,
            "crate::function",
        ),
        (
            r#"{"provider": {"id": "x", "endpoint": "https://x", "auth": "none", "protocol": {}}}"#,
            "unknown variant `none`",
        ),
    ] {
        let error = generate(&format!(r#"{{"p": {plugin}}}"#)).unwrap_err();
        assert!(error.contains(reason), "{plugin}: {error}");
    }
}
