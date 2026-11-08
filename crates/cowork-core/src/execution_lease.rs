//! 跨进程执行租约。
//!
//! `ExecutionGuard` 只在单进程内可见，而 GUI 的多项目是多进程：进程 B 启动时
//! 若仅凭「本进程无 guard」就把磁盘上 `Running` 的迭代改判为 `Paused`，会
//! 误伤进程 A 正在执行的迭代。租约把「有执行在进行」这件事落到磁盘上，
//! 供 `heal_stale_running` 判断。
//!
//! 刻意不做完美并行：租约只用于防止误伤，不提供跨进程互斥锁。排队仍是
//! 设计前提，同一时刻只允许一个执行体。

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

const LEASE_FILE: &str = "execution.lease";

/// 租约有效期。执行期间每个阶段会 `touch`；进程崩溃后超过该时长的残留租约
/// 不再阻止状态恢复，避免「永远卡在 Running」。
pub const LEASE_TTL_SECS: u64 = 30 * 60;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Lease {
    pid: u32,
    iteration_id: String,
    updated_at_unix: i64,
}

fn lease_path() -> anyhow::Result<PathBuf> {
    Ok(crate::persistence::get_cowork_dir()?.join(LEASE_FILE))
}

fn now_unix() -> i64 {
    chrono::Utc::now().timestamp()
}

fn write_lease(iteration_id: &str) {
    let Ok(path) = lease_path() else { return };
    // 项目尚未初始化时不创建任何文件；租约是 best-effort 的附加信息。
    if path.parent().is_none_or(|p| !p.exists()) {
        return;
    }
    let lease = Lease {
        pid: std::process::id(),
        iteration_id: iteration_id.to_string(),
        updated_at_unix: now_unix(),
    };
    let Ok(json) = serde_json::to_string(&lease) else { return };
    // 临时文件名带 pid，避免两个进程在同一 workspace 下互相踩踏。
    let tmp = path.with_extension(format!("lease.{}.tmp", std::process::id()));
    if std::fs::write(&tmp, json).is_err() {
        return;
    }
    let _ = std::fs::rename(&tmp, &path);
}

/// 由 `ExecutionGuard` 在取得执行槽后调用。
pub fn acquire(iteration_id: &str) {
    write_lease(iteration_id);
}

/// 每个阶段开始时刷新，保证长任务与确认门期间租约不过期。
pub fn touch(iteration_id: &str) {
    write_lease(iteration_id);
}

/// 由 `ExecutionGuard::drop` 在释放自己的执行槽时调用。
pub fn release() {
    if let Ok(path) = lease_path() {
        let _ = std::fs::remove_file(path);
    }
}

fn lease_is_active(lease: &Lease, current_pid: u32, current_unix: i64) -> bool {
    // 本进程自己的租约由 guard 管理，不代表「另一个进程」。
    if lease.pid == current_pid {
        return false;
    }
    let age = current_unix.saturating_sub(lease.updated_at_unix);
    age >= 0 && (age as u64) < LEASE_TTL_SECS
}

/// 是否存在「另一个进程仍在执行」的有效证据。
pub fn another_process_may_be_executing() -> bool {
    let Ok(path) = lease_path() else { return false };
    let Ok(text) = std::fs::read_to_string(&path) else { return false };
    let Ok(lease) = serde_json::from_str::<Lease>(&text) else { return false };
    lease_is_active(&lease, std::process::id(), now_unix())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lease(pid: u32, updated_at_unix: i64) -> Lease {
        Lease {
            pid,
            iteration_id: "iter-1".to_string(),
            updated_at_unix,
        }
    }

    #[test]
    fn fresh_foreign_lease_blocks_healing() {
        assert!(lease_is_active(&lease(9999, 1_000_000), 1, 1_000_100));
    }

    #[test]
    fn stale_or_own_lease_does_not_block_healing() {
        let ttl = LEASE_TTL_SECS as i64;
        assert!(!lease_is_active(&lease(9999, 1_000_000), 1, 1_000_000 + ttl + 1));
        assert!(!lease_is_active(&lease(1, 1_000_000), 1, 1_000_100));
    }

    #[test]
    fn clock_rollback_is_not_treated_as_active() {
        assert!(!lease_is_active(&lease(9999, 1_000_000), 1, 999_000));
    }
}
