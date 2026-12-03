//! Provider-facing JSON for the Linux workspace tools. Selecting these
//! codecs describes values; it never creates or grants access to a tool.
use crate::{Codec, CodecContribution};
use phenix_plugin::{Failure, PluginInstance, Registrar};

pub const CODECS: [&str; 2] = ["workspace-edit", "workspace-create"];

/// Optional JSON companion to the native writable workspace tools.
pub struct WorkspaceCodecs;

impl PluginInstance for WorkspaceCodecs {
    fn contribute(&self, registrar: &mut Registrar) -> Result<(), Failure> {
        registrar.add(CodecContribution::new(CODECS[0], workspace_edit_codec()))?;
        registrar.add(CodecContribution::new(CODECS[1], workspace_create_codec()))
    }
}

fn workspace_edit_codec() -> Codec {
    use phenix_agent::local::workspace::edit::Edit;
    use serde_json::{Value, json};
    Codec::new::<Edit>(
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "old": {"type": "string"},
                "new": {"type": "string"}
            },
            "required": ["path", "old", "new"],
            "additionalProperties": false
        }),
        |value: Value| {
            let field = |name: &str| {
                value[name].as_str().map(str::to_owned).ok_or_else(|| {
                    phenix_graph::Failure::application_message("invalid workspace edit arguments")
                })
            };
            if value.as_object().is_none_or(|object| object.len() != 3) {
                return Err(phenix_graph::Failure::application_message(
                    "invalid workspace edit arguments",
                ));
            }
            Ok(Edit {
                path: field("path")?,
                old: field("old")?,
                new: field("new")?,
            })
        },
        |edit| Ok(json!({"path": edit.path, "old": edit.old, "new": edit.new})),
    )
}

fn workspace_create_codec() -> Codec {
    use phenix_agent::local::workspace::edit::Create;
    use serde_json::json;
    Codec::new::<Create>(
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "text": {"type": "string"}
            },
            "required": ["path", "text"],
            "additionalProperties": false
        }),
        |value| {
            let failure = || phenix_graph::Failure::application_message("invalid create arguments");
            if value.as_object().is_none_or(|object| object.len() != 2) {
                return Err(failure());
            }
            Ok(Create {
                path: value["path"].as_str().ok_or_else(failure)?.to_owned(),
                text: value["text"].as_str().ok_or_else(failure)?.to_owned(),
            })
        },
        |args| Ok(json!({"path": args.path, "text": args.text})),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_codec_round_trips_native_arguments_and_rejects_extra_fields() {
        use serde_json::json;
        let codec = workspace_edit_codec();
        let value = json!({"path": "source", "old": "α", "new": "β"});
        let native = codec.decode(value.clone()).unwrap();
        assert_eq!(codec.encode(&native).unwrap(), value);
        assert!(
            codec
                .decode(json!({"path": "source", "old": "α", "new": 1}))
                .is_err()
        );
        assert!(
            codec
                .decode(json!({"path": "source", "old": "α", "new": "β", "extra": true}))
                .is_err()
        );
    }
    #[test]
    fn create_codec_preserves_text_and_rejects_noncanonical_shapes() {
        use serde_json::json;
        let codec = workspace_create_codec();
        let value = json!({"path": "source", "text": "α\nβ"});
        let native = codec.decode(value.clone()).unwrap();
        assert_eq!(codec.encode(&native).unwrap(), value);
        assert!(codec.decode(json!({"path": "source"})).is_err());
        assert!(
            codec
                .decode(json!({"path": "source", "text": true}))
                .is_err()
        );
        assert!(codec.decode(json!(["source", "text"])).is_err());
        assert!(
            codec
                .decode(json!({"path": "source", "text": "", "extra": true}))
                .is_err()
        );
    }
}
