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
        r#"{"provider.x": {"provider": {"package": "out-of-tree", "entry": "out_of_tree::definition"}}}"#,
    )
    .unwrap();
    assert!(code.contains(r#"("provider.x", ::out_of_tree::definition)"#));
}

#[test]
fn a_declaration_needs_no_crate() {
    let code = generate(
        r#"{"provider.x": {"provider": {
            "id": "x", "endpoint": "https://example.com/v1", "auth": {"header": "x-api-key"},
            "protocol": {"chat-completions": {"route": "chat", "parallel_tool_calls_parameter": false}}
        }}}"#,
    )
    .unwrap();
    for expected in [
        r#"single("x", Endpoint::new("https://example.com/v1")?"#,
        r#"ApiKey::header("x-api-key")?"#,
        r#"with_routes("chat", None).without_parallel_tool_calls_parameter()"#,
    ] {
        assert!(code.contains(expected), "{code}");
    }
}

#[test]
fn malformed_plugins_are_rejected() {
    for (plugin, reason) in [
        (r#"{}"#, "missing field `provider`"),
        (r#"{"provider": {}, "tool": {}}"#, "unknown field `tool`"),
        (r#"{"provider": {}}"#, "missing field `id`"),
        (
            r#"{"provider": {"entry": "a::b"}}"#,
            "missing field `package`",
        ),
        (
            r#"{"provider": {"package": "a", "entry": "a::b", "id": "x"}}"#,
            "unknown field `id`",
        ),
        (
            r#"{"provider": {"package": "a", "entry": "a::b(), evil"}}"#,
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
