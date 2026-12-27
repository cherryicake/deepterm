//! 未保存缓冲区自动备份与崩溃恢复（参考 Winc `Backup` 设计）。
//!
//! 职责：
//! - 对脏缓冲区按路径哈希原子写入恢复快照（`.tmp` -> `rename`），防止异常退出丢稿；
//! - 文件正常保存或显式放弃修改后自动清理对应备份；
//! - 启动或重新打开同路径文件时可查询并恢复未保存快照。

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// 单个备份条目的元信息。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackupMeta {
    pub original_path: String,
    pub updated_at_secs: u64,
    pub content_len: usize,
}

/// 可恢复的备份快照。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoveredBackup {
    pub meta: BackupMeta,
    pub content: String,
}

/// 备份存储管理器（可注入根目录，便于单元测试隔离）。
#[derive(Clone, Debug)]
pub struct BackupStore {
    root: PathBuf,
}

impl BackupStore {
    /// 默认存储目录：`~/.config/deepterm/editor-backups`（不可用时回退系统临时目录）。
    pub fn default_store() -> Self {
        let base = dirs::config_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("deepterm")
            .join("editor-backups");
        Self { root: base }
    }

    pub fn with_root(root: PathBuf) -> Self {
        Self { root }
    }

    /// 稳定 FNV-1a 64-bit 路径哈希，避免跨进程 `DefaultHasher` 随机种子导致重启找不到备份。
    pub fn key_for_path(path: &str) -> String {
        let mut hash: u64 = 0xcbf29ce484222325;
        for &b in path.as_bytes() {
            hash ^= b as u64;
            hash = hash.wrapping_mul(0x100000001b3);
        }
        format!("{hash:016x}")
    }

    fn data_path(&self, key: &str) -> PathBuf {
        self.root.join(format!("{key}.bak"))
    }

    fn meta_path(&self, key: &str) -> PathBuf {
        self.root.join(format!("{key}.meta.json"))
    }

    /// 原子写入脏缓冲区快照与元数据。
    pub fn write_backup(&self, original_path: &str, content: &str) -> Result<(), String> {
        std::fs::create_dir_all(&self.root)
            .map_err(|e| format!("创建备份目录失败: {e}"))?;

        let key = Self::key_for_path(original_path);
        let data_file = self.data_path(&key);
        let meta_file = self.meta_path(&key);

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let meta = BackupMeta {
            original_path: original_path.to_string(),
            updated_at_secs: now,
            content_len: content.len(),
        };
        let meta_json =
            serde_json::to_string_pretty(&meta).map_err(|e| format!("序列化备份元数据失败: {e}"))?;

        atomic_write(&data_file, content.as_bytes())?;
        atomic_write(&meta_file, meta_json.as_bytes())?;
        Ok(())
    }

    /// 清理指定路径的备份（保存成功或用户放弃修改时调用）。
    pub fn remove_backup(&self, original_path: &str) {
        let key = Self::key_for_path(original_path);
        let _ = std::fs::remove_file(self.data_path(&key));
        let _ = std::fs::remove_file(self.meta_path(&key));
    }

    /// 查询指定路径是否存在未保存备份。
    pub fn load_backup(&self, original_path: &str) -> Option<RecoveredBackup> {
        let key = Self::key_for_path(original_path);
        let meta_bytes = std::fs::read(self.meta_path(&key)).ok()?;
        let meta: BackupMeta = serde_json::from_slice(&meta_bytes).ok()?;
        if meta.original_path != original_path {
            return None;
        }
        let content = std::fs::read_to_string(self.data_path(&key)).ok()?;
        Some(RecoveredBackup { meta, content })
    }

    /// 列出所有可恢复的备份条目（按更新时间倒序）。
    pub fn list_backups(&self) -> Vec<BackupMeta> {
        let Ok(entries) = std::fs::read_dir(&self.root) else {
            return Vec::new();
        };
        let mut metas = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            if let Ok(bytes) = std::fs::read(&path) {
                if let Ok(meta) = serde_json::from_slice::<BackupMeta>(&bytes) {
                    let key = Self::key_for_path(&meta.original_path);
                    if self.data_path(&key).is_file() {
                        metas.push(meta);
                    }
                }
            }
        }
        metas.sort_by(|a, b| b.updated_at_secs.cmp(&a.updated_at_secs));
        metas
    }
}

fn atomic_write(target: &Path, bytes: &[u8]) -> Result<(), String> {
    let tmp = target.with_extension("tmp");
    std::fs::write(&tmp, bytes).map_err(|e| format!("写入临时备份失败: {e}"))?;
    std::fs::rename(&tmp, target).map_err(|e| format!("替换备份文件失败: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_load_list_and_remove_backup() {
        let root = std::env::temp_dir().join(format!(
            "deepterm_backup_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let store = BackupStore::with_root(root.clone());

        let path = "/tmp/demo/main.rs";
        store.write_backup(path, "fn main() { println!(\"draft\"); }").unwrap();

        let loaded = store.load_backup(path).expect("backup should exist");
        assert_eq!(loaded.meta.original_path, path);
        assert_eq!(loaded.content, "fn main() { println!(\"draft\"); }");

        let list = store.list_backups();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].original_path, path);

        store.remove_backup(path);
        assert!(store.load_backup(path).is_none());
        assert!(store.list_backups().is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }
}
