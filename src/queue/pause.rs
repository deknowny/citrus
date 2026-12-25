//! The queue on hold. Whoever looks at the queue starts its processor (`status`, `queue wait`,
//! `queue add`), so one stopped by hand came back within minutes: on 24.12 a script's `status`
//! revived an old build of it, which failed 27 PRs. A paused queue starts none.

use std::fs;
use std::path::{Path, PathBuf};

use crate::error::{Context as _, Result};

fn path(state_dir: &Path) -> PathBuf {
    state_dir.join("queue.paused")
}

/// Why the queue of this clone is paused. A mark that cannot be read still pauses it.
pub fn reason(state_dir: &Path) -> Option<String> {
    match fs::read_to_string(path(state_dir)) {
        Ok(text) => Some(text.trim().to_owned()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => Some(format!("its mark cannot be read: {error}")),
    }
}

pub fn set(state_dir: &Path, reason: &str) -> Result<()> {
    crate::repo::private_dir(state_dir)?;
    let path = path(state_dir);
    fs::write(&path, format!("{reason}\n")).with_context(|| format!("write {}", path.display()))
}

/// False: it was not paused.
pub fn clear(state_dir: &Path) -> Result<bool> {
    let path = path(state_dir);
    match fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("remove {}", path.display())),
    }
}
