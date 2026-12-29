use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::database::Database;

pub(crate) struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

pub(crate) fn temp_dir(label: &str) -> TempDir {
    static NEXT_ID: AtomicU64 = AtomicU64::new(0);
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "omnipilot-storage-{}-{label}-{id}",
        std::process::id()
    ));
    std::fs::create_dir_all(&path).expect("test temp dir is created");
    TempDir { path }
}

pub(crate) async fn test_database(label: &str) -> (Database, TempDir) {
    let dir = temp_dir(label);
    let db_path = dir.path().join("omnipilot.db");
    let database = Database::init(&format!("sqlite://{}", db_path.display()), 1)
        .await
        .expect("test database initializes");
    (database, dir)
}
