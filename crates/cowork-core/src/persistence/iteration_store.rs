use std::path::PathBuf;

use crate::domain::{Iteration, IterationSummary};

use super::{from_versioned_json, get_cowork_dir, to_versioned_json};

/// Iteration store for persistence
pub struct IterationStore;

impl IterationStore {
    pub fn new() -> Self {
        Self
    }

    /// Load iteration by ID
    pub fn load(&self, iteration_id: &str) -> anyhow::Result<Iteration> {
        let path = self.iteration_file_path(iteration_id)?;
        if !path.exists() {
            anyhow::bail!("Iteration not found: {}", iteration_id);
        }
        let content = std::fs::read_to_string(&path)?;
        let iteration: Iteration = from_versioned_json(&content, &path.display().to_string())?;
        Ok(iteration)
    }

    /// Save iteration to disk
    pub fn save(&self, iteration: &Iteration) -> anyhow::Result<()> {
        let path = self.iteration_file_path(&iteration.id)?;
        
        // Ensure parent directory exists before writing
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        
        let content = to_versioned_json(iteration)?;
        std::fs::write(&path, content)?;
        Ok(())
    }

    /// Check if iteration exists
    pub fn exists(&self, iteration_id: &str) -> bool {
        self.iteration_file_path(iteration_id)
            .map(|p| p.exists())
            .unwrap_or(false)
    }

    /// Delete iteration
    pub fn delete(&self, iteration_id: &str) -> anyhow::Result<()> {
        let path = self.iteration_file_path(iteration_id)?;
        if path.exists() {
            std::fs::remove_file(&path)?;
        }
        Ok(())
    }

    /// Load all iterations
    pub fn load_all(&self) -> anyhow::Result<Vec<Iteration>> {
        let dir = get_cowork_dir()?.join("iterations");
        if !dir.exists() {
            return Ok(Vec::new());
        }

        let mut iterations = Vec::new();
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            if entry
                .path()
                .extension()
                .map(|e| e == "json")
                .unwrap_or(false)
            {
                // 显式报错而非静默跳过：无法解析或版本无法识别的迭代文件必须暴露问题
                let path = entry.path();
                let content = std::fs::read_to_string(&path)?;
                let iteration: Iteration =
                    from_versioned_json(&content, &path.display().to_string())?;
                iterations.push(iteration);
            }
        }

        // Sort by iteration number
        iterations.sort_by_key(|i| i.number);
        Ok(iterations)
    }

    /// Load iterations as summaries
    pub fn load_summaries(&self) -> anyhow::Result<Vec<IterationSummary>> {
        let iterations = self.load_all()?;
        Ok(iterations.into_iter().map(|i| i.to_summary()).collect())
    }

    /// Downgrade `Running` iterations to `Paused`.
    ///
    /// A run that was killed — crash, `SIGKILL`, machine sleep — leaves its
    /// iteration marked `Running` on disk with nothing actually executing. The
    /// UI then has no way forward: "Start" does not apply to a running
    /// iteration, "Continue" does not either, and `continue_iteration` refuses
    /// it, so the only escape is deleting the iteration.
    ///
    /// Called at startup, when this process provably holds no execution guard,
    /// so "Running" cannot be true. Returns the ids that were healed.
    pub fn heal_stale_running(&self) -> anyhow::Result<Vec<String>> {
        if crate::execution_guard::is_execution_in_progress() {
            return Ok(Vec::new());
        }
        // 本进程无 guard 只证明本进程空闲。多项目是多进程，另一个进程
        // 可能正持有执行槽；有有效租约时不得把它的 Running 改判为 Paused。
        if crate::execution_lease::another_process_may_be_executing() {
            tracing::warn!(
                "[Persistence] skipped healing: another process holds an active execution lease"
            );
            return Ok(Vec::new());
        }

        let mut healed = Vec::new();
        for mut iteration in self.load_all()? {
            if iteration.status == crate::domain::IterationStatus::Running {
                iteration.pause();
                self.save(&iteration)?;
                healed.push(iteration.id.clone());
            }
        }

        if !healed.is_empty() {
            tracing::warn!(
                "[Persistence] Marked {} iteration(s) as Paused — they were left Running by an interrupted run: {:?}",
                healed.len(),
                healed
            );
        }

        Ok(healed)
    }

    /// Get workspace path for iteration (V2 architecture: iteration-specific workspace)
    /// Uses get_cowork_dir() which respects the global workspace path set by GUI
    pub fn workspace_path(&self, iteration_id: &str) -> anyhow::Result<PathBuf> {
        let cowork_dir = get_cowork_dir()?;
        Ok(cowork_dir
            .join("iterations")
            .join(iteration_id)
            .join("workspace"))
    }

    /// Ensure workspace exists for iteration (V2 architecture: iteration-specific workspace)
    pub fn ensure_workspace(&self, iteration_id: &str) -> anyhow::Result<PathBuf> {
        let workspace = self.workspace_path(iteration_id)?;
        std::fs::create_dir_all(&workspace)?;

        // Also ensure memory directory exists for this iteration
        let memory_dir = get_cowork_dir()?.join("memory/iterations");
        std::fs::create_dir_all(&memory_dir)?;

        Ok(workspace)
    }

    /// Get iteration directory path (contains artifacts subdirectory)
    /// Uses get_cowork_dir() which respects the global workspace path set by GUI
    pub fn iteration_path(&self, iteration_id: &str) -> anyhow::Result<PathBuf> {
        let cowork_dir = get_cowork_dir()?;
        Ok(cowork_dir.join("iterations").join(iteration_id))
    }

    fn iteration_file_path(&self, iteration_id: &str) -> anyhow::Result<PathBuf> {
        let cowork_dir = get_cowork_dir()?;
        Ok(cowork_dir
            .join("iterations")
            .join(format!("{}.json", iteration_id)))
    }
}

impl Default for IterationStore {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod heal_tests {
    use super::*;
    use crate::domain::{Iteration, IterationStatus, Project};

    /// The workspace path is process-global, so these tests take a lock.
    static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn running_iterations_are_downgraded_to_paused() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = tempfile::TempDir::new().unwrap();
        crate::persistence::set_workspace_path(dir.path().to_path_buf());

        let store = IterationStore::new();
        let project = Project::new("temp");
        let mut iteration =
            Iteration::create_genesis(&project, "Interrupted".into(), "d".into());
        iteration.resume(); // what a killed run leaves behind
        store.save(&iteration).unwrap();

        let healed = store.heal_stale_running().unwrap();
        assert_eq!(healed, vec![iteration.id.clone()]);
        assert_eq!(store.load(&iteration.id).unwrap().status, IterationStatus::Paused);

        // Idempotent: a second pass finds nothing to do.
        assert!(store.heal_stale_running().unwrap().is_empty());
    }

    #[test]
    fn completed_and_draft_iterations_are_left_alone() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = tempfile::TempDir::new().unwrap();
        crate::persistence::set_workspace_path(dir.path().to_path_buf());

        let store = IterationStore::new();
        let project = Project::new("temp");

        let draft = Iteration::create_genesis(&project, "Draft".into(), "d".into());
        store.save(&draft).unwrap();

        // Iteration ids are timestamp-based, so build the second one from a copy
        // with an explicit id rather than racing another `create_genesis`.
        let mut completed = draft.clone();
        completed.id = format!("{}-done", draft.id);
        completed.complete();
        store.save(&completed).unwrap();

        assert!(store.heal_stale_running().unwrap().is_empty());
        assert_eq!(store.load(&draft.id).unwrap().status, IterationStatus::Draft);
        assert_eq!(
            store.load(&completed.id).unwrap().status,
            IterationStatus::Completed
        );
    }
}
