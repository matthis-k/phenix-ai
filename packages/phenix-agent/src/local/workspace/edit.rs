//! Explicit write authority, separate from the read/list grant. Existing
//! regular UTF-8 files only; exact expected text prevents ordinary stale edits.
//! Cooperating calls serialize on the inode lock. External non-cooperating
//! editors may race; I/O failures can leave partial changes.
use super::{MAX_BYTES, Workspace};
use crate::tools::Tool;
use phenix_graph::ContractValue;
use rustix::fs::OFlags;
use std::{
    fs::File,
    io::{Read, Seek, Write},
    os::unix::fs::MetadataExt,
};

pub const EDIT: &str = "workspace-edit";
pub const WRITABLE: &str = "writable-workspace";

#[derive(ContractValue)]
#[contract(schema = "agent.workspace.edit")]
pub struct Edit {
    pub path: String,
    pub old: String,
    pub new: String,
}

pub struct EditableWorkspace(Workspace);

impl EditableWorkspace {
    pub fn new(root: File) -> Result<Self, String> {
        Ok(Self(Workspace::new(root)?))
    }

    pub fn edit(&self, args: Edit) -> Result<String, String> {
        if args.old.is_empty() || args.old.len() > MAX_BYTES || args.new.len() > MAX_BYTES {
            return Err("invalid or oversized replacement".into());
        }
        let mut file = self.0.open_flags(&args.path, OFlags::RDWR)?;
        let metadata = file.metadata().map_err(|error| error.to_string())?;
        if !metadata.is_file() || metadata.nlink() != 1 || metadata.len() > MAX_BYTES as u64 {
            return Err("edit requires a bounded regular file with one hardlink".into());
        }
        file.try_lock().map_err(|_| "file busy")?;
        let mut bytes = Vec::new();
        (&mut file)
            .take(MAX_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| error.to_string())?;
        if bytes.len() > MAX_BYTES {
            return Err("file exceeds edit limit".into());
        }
        let text = String::from_utf8(bytes).map_err(|_| "file is not UTF-8")?;
        let position = text.find(&args.old).ok_or("expected text not found")?;
        // Overlapping matches are also ambiguous.
        let next = position + text[position..].chars().next().unwrap().len_utf8();
        if text[next..].contains(&args.old) {
            return Err("expected text is not unique".into());
        }
        let size = text.len() - args.old.len() + args.new.len();
        if size > MAX_BYTES {
            return Err("edited file exceeds byte limit".into());
        }
        let mut replacement = text;
        replacement.replace_range(position..position + args.old.len(), &args.new);
        // Recheck the handle before modifying it. No reopening by pathname.
        if file.metadata().map_err(|error| error.to_string())?.nlink() != 1 {
            return Err("file link count changed".into());
        }
        file.rewind().map_err(|error| error.to_string())?;
        file.write_all(replacement.as_bytes())
            .and_then(|()| file.set_len(size as u64))
            .and_then(|()| file.sync_all())
            .map_err(|error| format!("edit may be partially applied: {error}"))?;
        Ok("Replaced one exact match".into())
    }
}

pub fn edit_tool() -> Tool {
    Tool::with_resource(
        EDIT,
        WRITABLE,
        |workspace: &EditableWorkspace, args: Edit| workspace.edit(args),
    )
    .description("Replace one unique exact text match in an existing granted workspace file")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn edit_requires_exact_unique_text_and_preserves_other_bytes() {
        let parent = std::env::temp_dir().join(format!("phenix-edit-test-{}", std::process::id()));
        fs::create_dir(&parent).unwrap();
        let file = parent.join("source");
        fs::write(&file, "hello α\nworld\n").unwrap();
        let workspace = EditableWorkspace::new(File::open(&parent).unwrap()).unwrap();
        let edit = |path: &str, old: &str, new: &str| {
            workspace.edit(Edit {
                path: path.into(),
                old: old.into(),
                new: new.into(),
            })
        };
        edit("source", "α", "β").unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "hello β\nworld\n");
        assert!(edit("source", "α", "x").is_err());
        assert!(edit("source", "l", "x").is_err());
        assert!(edit("source", "", "x").is_err());
        symlink(&file, parent.join("link")).unwrap();
        assert!(edit("link", "β", "x").is_err());
        assert!(edit("../source", "β", "x").is_err());
        assert!(edit("missing", "β", "x").is_err());
        fs::hard_link(&file, parent.join("hardlink")).unwrap();
        assert!(edit("source", "β", "x").is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), "hello β\nworld\n");
        fs::remove_dir_all(parent).unwrap();
    }
}
