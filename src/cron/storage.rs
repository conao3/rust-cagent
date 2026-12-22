use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use rand::RngExt;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CronJob {
    pub id: String,
    pub cron: String,
    pub prompt: String,
}

#[derive(Debug, Serialize, Deserialize, Default)]
struct CronStore {
    jobs: Vec<CronJob>,
}

fn storage_path() -> anyhow::Result<PathBuf> {
    Ok(dirs::config_dir()
        .ok_or_else(|| anyhow::anyhow!("config dir not found"))?
        .join("cagent")
        .join("cron.json"))
}

fn load_at(path: &Path) -> anyhow::Result<CronStore> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|err| anyhow::anyhow!("invalid cron store at {}: {err}", path.display())),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(CronStore::default()),
        Err(err) => Err(anyhow::anyhow!("failed to read {}: {err}", path.display())),
    }
}

fn save_at(path: &Path, store: &CronStore) -> anyhow::Result<()> {
    crate::state_file::write_json(path, store)
}

fn generate_id(store: &CronStore) -> String {
    let mut rng = rand::rng();
    loop {
        let id = format!("{:08x}", rng.random::<u32>());
        if !store.jobs.iter().any(|j| j.id == id) {
            return id;
        }
    }
}

pub fn add_at(path: &Path, cron_expr: &str, prompt: &str) -> anyhow::Result<String> {
    let mut store = load_at(path)?;
    let id = generate_id(&store);
    store.jobs.push(CronJob {
        id: id.clone(),
        cron: cron_expr.to_string(),
        prompt: prompt.to_string(),
    });
    save_at(path, &store)?;
    Ok(id)
}

pub fn add(cron_expr: &str, prompt: &str) -> anyhow::Result<String> {
    add_at(&storage_path()?, cron_expr, prompt)
}

pub fn list_at(path: &Path) -> anyhow::Result<Vec<CronJob>> {
    Ok(load_at(path)?.jobs)
}

pub fn list() -> anyhow::Result<Vec<CronJob>> {
    list_at(&storage_path()?)
}

pub fn remove_at(path: &Path, job_id: &str) -> anyhow::Result<()> {
    let mut store = load_at(path)?;
    let len_before = store.jobs.len();
    store.jobs.retain(|j| j.id != job_id);
    if store.jobs.len() == len_before {
        anyhow::bail!("job not found: {}", job_id);
    }
    save_at(path, &store)?;
    Ok(())
}

pub fn remove(job_id: &str) -> anyhow::Result<()> {
    remove_at(&storage_path()?, job_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_list_remove_roundtrip_with_8_digit_hex_id() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("cagent/cron.json");

        let id = add_at(&path, "*/5 * * * *", "hello").expect("add");
        assert_eq!(id.len(), 8);
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()));

        let jobs = list_at(&path).expect("list");
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].id, id);
        assert_eq!(jobs[0].cron, "*/5 * * * *");
        assert_eq!(jobs[0].prompt, "hello");

        remove_at(&path, &id).expect("remove");
        let jobs = list_at(&path).expect("list after remove");
        assert!(jobs.is_empty());
    }

    #[test]
    fn remove_missing_job_returns_error() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("cagent/cron.json");

        let err = remove_at(&path, "no-such-job").expect_err("must fail");
        assert!(err.to_string().contains("job not found"));
    }

    #[test]
    fn corrupt_cron_json_returns_error_and_preserves_original_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("cron.json");
        let damaged = b"{corrupt json without closing brace";
        fs::write(&path, damaged).unwrap();

        assert!(list_at(&path).is_err());
        assert!(add_at(&path, "*/5 * * * *", "status").is_err());
        assert!(remove_at(&path, "12345678").is_err());
        assert_eq!(fs::read(&path).unwrap(), damaged);
    }
}
