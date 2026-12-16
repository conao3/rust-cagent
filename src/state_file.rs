use std::fs;
use std::io::Write;
use std::path::Path;

use anyhow::Context;
use serde::Serialize;

/// Replace the file atomically, leaving the previous snapshot intact on write failure.
pub fn write_json(path: &Path, snapshot: &impl Serialize) -> anyhow::Result<()> {
    let parent = path.parent().context("missing state file parent")?;
    fs::create_dir_all(parent)?;
    let mut staged = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer_pretty(staged.as_file_mut(), snapshot)?;
    staged.write_all(b"\n")?;
    staged.as_file().sync_all()?;
    staged.persist(path)?;
    Ok(())
}
