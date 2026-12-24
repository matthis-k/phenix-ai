//! Advanced is an explicit host composition. Only the project environment
//! gets a directory handle. History search sees this session's completed text.
use super::{BTreeMap, Conversation, Environment, Error, File, LocalFiles, Tool, io};
use phenix_agent::model::context::ContextSource;
use phenix_frontend_acp::ToolApproval;
use serde_json::{Value, json};

const RECENT: usize = 12;
const SEARCH: &str = "history-search";
const PROJECT: &str = "project";
type LaunchError = Box<dyn Error + Send + Sync>;

pub struct ChatTools {
    pub local: Environment,
    pub additional: BTreeMap<String, Environment>,
    pub context_turns: Option<usize>,
}

impl ChatTools {
    pub fn basic(files: &LocalFiles) -> Result<Self, LaunchError> {
        Ok(Self {
            local: files.environment()?,
            additional: BTreeMap::new(),
            context_turns: None,
        })
    }
}

pub fn capabilities() -> Value {
    json!({"environment": PROJECT, "contextTurns": RECENT,
        "tools": [SEARCH, "workspace-list", "workspace-read"], "approval": "once"})
}

#[cfg(target_os = "linux")]
pub fn project(grants: &[String]) -> io::Result<File> {
    use std::os::unix::fs::MetadataExt;
    if !matches!(grants, [one] if one.starts_with("workspace=")) {
        return Err(io::Error::other(
            "Advanced requires only --workspace pointing at the launcher directory",
        ));
    }
    let root = LocalFiles::parse(grants)?
        .workspace
        .ok_or_else(|| io::Error::other("missing workspace"))?;
    let granted = root.metadata()?;
    let cwd = std::fs::metadata(".")?;
    if (granted.dev(), granted.ino()) != (cwd.dev(), cwd.ino()) {
        return Err(io::Error::other(
            "workspace differs from launcher directory",
        ));
    }
    Ok(root)
}

#[cfg(not(target_os = "linux"))]
pub fn project(_: &[String]) -> io::Result<File> {
    Err(io::Error::other(
        "Advanced project reads require Linux openat2",
    ))
}

pub fn context(source: ContextSource, keep: Option<usize>) -> ContextSource {
    let Some(keep) = keep else { return source };
    ContextSource::new(move || {
        let mut snapshot = source.load()?;
        let skip = snapshot.history.len().saturating_sub(keep);
        snapshot.history.drain(..skip);
        Ok(snapshot)
    })
}

fn search(history: &Conversation, query: String) -> Result<String, String> {
    if query.trim().is_empty() || query.len() > 256 {
        return Err("expected a nonempty search string up to 256 bytes".into());
    }
    let turns = history.load().map_err(|_| "history unavailable")?;
    let mut hits = Vec::new();
    for (index, turn) in turns.iter().enumerate().rev() {
        for (role, text) in [("user", &turn.prompt), ("assistant", &turn.assistant)] {
            if let Some(offset) = text.find(&query) {
                let start = text.ceil_char_boundary(offset.saturating_sub(96));
                let end = text.floor_char_boundary((offset + query.len() + 192).min(text.len()));
                hits.push(json!({"turn": index+1, "role": role, "excerpt": &text[start..end]}));
                if hits.len() == 6 {
                    return Ok(Value::Array(hits).to_string());
                }
            }
        }
    }
    Ok(Value::Array(hits).to_string())
}

#[cfg(target_os = "linux")]
pub fn extend(
    mut base: ChatTools,
    root: &File,
    conversation: &Conversation,
    destination: String,
) -> Result<(ChatTools, ToolApproval), LaunchError> {
    use phenix_agent::local::workspace::{LIST, READ, ReadWorkspace, WORKSPACE, Workspace};
    use phenix_graph::{ResourceGrant, ValidatedResourceSet};
    let project = std::env::current_dir()?;
    let approval = ToolApproval::new(PROJECT, format!("{destination} · root {project:?}"));
    let gate = approval.clone();
    let workspace = Workspace::new(root.try_clone()?)
        .map_err(io::Error::other)?
        .with_approval(move |tool, value| gate.consume(tool, value));
    let resources = ValidatedResourceSet::try_new(vec![ResourceGrant::new(WORKSPACE, workspace)])?;
    let project = Environment::new().with_plugin(
        "phenix-tools.env.project.workspace",
        ReadWorkspace,
        BTreeMap::from([(READ.into(), resources.clone()), (LIST.into(), resources)]),
    );
    let history = conversation.clone();
    base.local = base.local.with_tool(
        Tool::new(SEARCH, move |query: String| search(&history, query))
            .description("Search completed user and assistant messages in this session by literal text. Returns up to six recent excerpts."),
    );
    if base.additional.insert(PROJECT.into(), project).is_some() {
        return Err(io::Error::other("duplicate project environment").into());
    }
    base.context_turns = Some(RECENT);
    Ok((base, approval))
}

#[cfg(not(target_os = "linux"))]
pub fn extend(
    _: ChatTools,
    _: &File,
    _: &Conversation,
    _: String,
) -> Result<(ChatTools, ToolApproval), LaunchError> {
    Err(io::Error::other("Advanced project reads require Linux openat2").into())
}

/// Explicit ephemeral fixture for installed ACP clients. Uses the real
/// Advanced tools and policy with deterministic model requests.
pub fn fixture(root: File, limits: super::TurnLimits) -> Result<(), LaunchError> {
    use super::{Composition, MockModel, harness};
    let workspace = LocalFiles {
        workspace: Some(root),
        ..Default::default()
    };
    phenix_frontend_acp::serve(
        false,
        |cwd| Ok(workspace.workspace_key(Some(cwd), None)?),
        |_, _, _| {
            let conversation = super::open_history(":memory:")?.1;
            let base = ChatTools::basic(&LocalFiles::default())?;
            let root = workspace
                .workspace
                .as_ref()
                .expect("granted fixture workspace");
            let (tools, gate) = extend(base, root, &conversation, "offline fixture".into())?;
            let host = harness::compose(
                |_| MockModel {
                    environment: PROJECT.into(),
                    environment_by_prompt: BTreeMap::from([("recall".into(), "local".into())]),
                    tool_by_prompt: BTreeMap::from([
                        ("read".into(), "workspace-read".into()),
                        ("list".into(), "workspace-list".into()),
                        ("link".into(), "workspace-read".into()),
                        ("recall".into(), SEARCH.into()),
                    ]),
                    arguments_by_prompt: BTreeMap::from([
                        ("read".into(), "sample.txt".to_owned().into()),
                        ("list".into(), ".".to_owned().into()),
                        ("link".into(), "link.txt".to_owned().into()),
                        ("recall".into(), "read".to_owned().into()),
                    ]),
                    ..Default::default()
                },
                tools.local,
                tools.additional,
                Composition {
                    extensions: vec![conversation.extension(), phenix_frontend_acp::extension()],
                    ..Default::default()
                },
            )?;
            Ok(
                phenix_frontend_acp::Session::new(host, conversation, limits)
                    .with_read_only_approval(gate),
            )
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use phenix_agent::{conversation::TurnRecord, model::context::ModelContext};

    #[test]
    fn only_trim_the_advanced_model_snapshot() {
        let mut snapshot = ModelContext::default();
        for index in 0..RECENT + 2 {
            snapshot.history.push(TurnRecord {
                prompt: index.to_string(),
                assistant: String::new(),
                tools: vec![],
            });
        }
        snapshot.recovery.push("reviewed".into());
        let source = ContextSource::from(snapshot.clone());
        let recent = context(source.clone(), Some(RECENT)).load().unwrap();
        assert_eq!(recent.history, snapshot.history[2..]);
        assert_eq!(recent.recovery, snapshot.recovery);
        assert_eq!(context(source, None).load().unwrap(), snapshot);
    }
}

#[test]
#[cfg(target_os = "linux")]
fn project_accepts_only_the_launch_directory_and_no_other_grants() {
    let path = std::env::current_dir().unwrap();
    let grant = format!("workspace={}", path.display());
    assert!(project(&[]).is_err());
    assert!(project(&[format!("workspace-write={}", path.display())]).is_err());
    assert!(project(&[format!("workspace={}", path.parent().unwrap().display())]).is_err());
    assert!(project(&[grant.clone(), "other=/file".into()]).is_err());
    assert!(project(&[grant]).is_ok());
}

#[test]
#[cfg(target_os = "linux")]
fn advanced_keeps_every_basic_plugin_contribution_and_codec() {
    use super::{Composition, MockModel, harness};
    use std::collections::BTreeSet;
    let compose = |advanced: bool| {
        let (_, history) = super::open_history(":memory:").unwrap();
        // Nonempty base exercises local grants, extra environments and codec binding.
        let files =
            LocalFiles::parse(&[format!("sample={}/Cargo.toml", env!("CARGO_MANIFEST_DIR"))])
                .unwrap();
        let mut base = ChatTools::basic(&files).unwrap();
        base.additional.insert(
            "other".into(),
            Environment::new().with_tool(Tool::new("echo", |text: String| Ok(text))),
        );
        let tools = if advanced {
            extend(base, &File::open(".").unwrap(), &history, "test".into())
                .unwrap()
                .0
        } else {
            base
        };
        let models = harness::Models::new().try_with_tool_contributions(
            harness::DEFAULT_MODEL_PLUGIN,
            |context, contributions| {
                let bindings = super::chat_codecs(contributions)?.bind(&context.tools)?;
                assert!(bindings.iter().any(|b| b.environment() == "other"));
                assert!(
                    bindings
                        .iter()
                        .any(|b| b.descriptor().name == super::READ_TEXT)
                );
                Ok(MockModel::default())
            },
        );
        let host = harness::compose_selected(
            models,
            Default::default(),
            tools.local,
            tools.additional,
            Composition {
                extensions: vec![history.extension(), phenix_frontend_acp::extension()],
                ..Default::default()
            },
        )
        .unwrap();
        let mut plugins = BTreeSet::new();
        for snapshot in host.plugins().snapshots() {
            plugins.insert((snapshot.name().to_owned(), String::new(), String::new()));
            for (owner, kind, id) in snapshot.keys() {
                plugins.insert((owner.to_owned(), kind.to_owned(), id.to_owned()));
            }
        }
        plugins
    };
    let basic = compose(false);
    let advanced = compose(true);
    assert!(
        basic.is_subset(&advanced),
        "lost {:?}",
        basic.difference(&advanced)
    );
    assert!(advanced.len() > basic.len());
}
