use std::path::Path;
use std::process::Command;

/// Writes an executable script that the calling test is about to spawn.
///
/// The file is written by a child process on purpose. If this process opened it for writing, a
/// child forked concurrently by another test thread would inherit the descriptor until its own
/// `exec`, and spawning the script in that window fails with `ETXTBSY` ("Text file busy").
pub fn write_executable(path: &Path, contents: &str) {
    let status = Command::new("/bin/sh")
        .args(["-c", r#"printf '%s' "$2" > "$1" && chmod 755 "$1""#, "sh"])
        .arg(path)
        .arg(contents)
        .status()
        .expect("run /bin/sh to write script");
    assert!(status.success(), "failed to write {}", path.display());
}
