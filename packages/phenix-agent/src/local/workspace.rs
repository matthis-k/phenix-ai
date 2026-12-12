//! Linux workspace reads use the kernel's single-operation beneath-root
//! resolution, not canonicalize followed by open. The host grants a root
//! directory handle; no client cwd or model-supplied absolute path is used.
use crate::tools::Tool;
use phenix_plugin::{Failure, PluginInstance, Registrar};
use rustix::fs::{Dir, Mode, OFlags, ResolveFlags, openat2};

pub mod edit;
use std::{
    fs::File,
    io::Read,
    path::{Component, Path},
};

pub const WORKSPACE: &str = "readable-workspace";
pub const READ: &str = "workspace-read";
pub const LIST: &str = "workspace-list";

const MAX_BYTES: usize = 128 * 1024;
const MAX_ENTRIES: usize = 512;

type Approval = std::sync::Arc<dyn Fn(&str, &str) -> bool + Send + Sync>;

pub struct Workspace {
    root: File,
    approval: Option<Approval>,
}

impl Workspace {
    pub fn new(root: File) -> Result<Self, String> {
        if !root.metadata().map_err(|e| e.to_string())?.is_dir() {
            return Err("workspace grant must be a directory".into());
        }
        Ok(Self {
            root,
            approval: None,
        })
    }

    /// Require a host decision for each read or listing. The host can
    /// consume a single-use permit for the exact operation and argument.
    pub fn with_approval(
        mut self,
        check: impl Fn(&str, &str) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.approval = Some(std::sync::Arc::new(check));
        self
    }

    fn open(&self, path: &str, directory: bool) -> Result<File, String> {
        if self
            .approval
            .as_ref()
            .is_some_and(|check| !check(if directory { LIST } else { READ }, path))
        {
            return Err("project access denied".into());
        }
        let flags = if directory {
            OFlags::RDONLY | OFlags::DIRECTORY
        } else {
            OFlags::RDONLY
        };
        self.open_flags(path, flags)
    }

    fn open_flags(&self, path: &str, flags: OFlags) -> Result<File, String> {
        if path.is_empty()
            || path.len() > 4096
            || path.chars().any(char::is_control)
            || (path != "."
                && !Path::new(path)
                    .components()
                    .all(|c| matches!(c, Component::Normal(_))))
        {
            return Err("expected a relative workspace path".into());
        }
        let flags = flags | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let fd = openat2(
            &self.root,
            path,
            flags,
            Mode::empty(),
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
        )
        .map_err(|e| format!("workspace open failed: {e}"))?;
        Ok(File::from(fd))
    }

    pub fn read(&self, path: &str) -> Result<String, String> {
        let file = self.open(path, false)?;
        let metadata = file.metadata().map_err(|e| e.to_string())?;
        if !metadata.is_file() || metadata.len() > MAX_BYTES as u64 {
            return Err("expected a bounded regular file".into());
        }
        let mut bytes = Vec::new();
        file.take(MAX_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| e.to_string())?;
        if bytes.len() > MAX_BYTES {
            return Err("workspace file exceeds byte limit".into());
        }
        String::from_utf8(bytes).map_err(|_| "workspace file is not UTF-8".into())
    }

    pub fn list(&self, path: &str) -> Result<String, String> {
        let dir = Dir::new(self.open(path, true)?).map_err(|e| e.to_string())?;
        let mut names = Vec::new();
        let mut bytes = 0;
        for entry in dir {
            let entry = entry.map_err(|e| e.to_string())?;
            let name = entry.file_name().to_str().map_err(|_| "non-UTF8 entry")?;
            if matches!(name, "." | "..") {
                continue;
            }
            let name = format!("{name:?}");
            bytes += name.len() + 1;
            if names.len() >= MAX_ENTRIES || bytes > MAX_BYTES {
                return Err("workspace directory exceeds listing limit".into());
            }
            names.push(name);
        }
        names.sort_unstable();
        Ok(names.join("\n"))
    }
}

/// Both tools use the same capability without exposing its directory handle.
/// This plugin can be placed in any host-selected environment.
pub struct ReadWorkspace;

impl PluginInstance for ReadWorkspace {
    fn contribute(&self, registrar: &mut Registrar) -> Result<(), Failure> {
        Tool::with_resource(READ, WORKSPACE, |workspace: &Workspace, path: String| {
            workspace.read(&path)
        })
        .description("Read a UTF-8 file relative to the granted workspace root (128 KiB max)")
        .register(registrar)?;
        Tool::with_resource(LIST, WORKSPACE, |workspace: &Workspace, path: String| {
            workspace.list(&path)
        })
        .description("List sorted quoted names in a workspace directory; use . for root")
        .register(registrar)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn reads_and_lists_beneath_granted_handle_without_following_links() {
        let parent =
            std::env::temp_dir().join(format!("phenix-workspace-test-{}", std::process::id()));
        let root = parent.join("root");
        fs::create_dir(&parent).unwrap();
        fs::create_dir(&root).unwrap();
        fs::create_dir(root.join("nested")).unwrap();
        fs::write(root.join("nested/text"), "contents").unwrap();
        fs::write(parent.join("outside"), "private").unwrap();
        symlink(parent.join("outside"), root.join("link")).unwrap();
        symlink(&parent, root.join("escape")).unwrap();
        let workspace = Workspace::new(File::open(&root).unwrap()).unwrap();
        assert_eq!(workspace.read("nested/text").unwrap(), "contents");
        assert_eq!(
            workspace.list(".").unwrap(),
            "\"escape\"\n\"link\"\n\"nested\""
        );
        for path in [
            "../outside",
            "/etc/passwd",
            "link",
            "escape/outside",
            "nested",
            "",
        ] {
            assert!(workspace.read(path).is_err(), "{path}");
        }
        assert!(workspace.list("escape").is_err());
        fs::write(root.join("large"), vec![b'x'; MAX_BYTES + 1]).unwrap();
        assert!(workspace.read("large").is_err());
        fs::rename(&root, parent.join("renamed")).unwrap();
        fs::create_dir(&root).unwrap();
        assert_eq!(workspace.read("nested/text").unwrap(), "contents");
        fs::remove_dir_all(parent).unwrap();
    }
}
