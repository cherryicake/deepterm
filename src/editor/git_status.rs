use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// Git status code for index/worktree
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StatusCode {
    Modified,
    TypeChanged,
    Added,
    Deleted,
    Renamed,
    Copied,
    Unmodified,
}

impl StatusCode {
    fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            b'M' => Some(StatusCode::Modified),
            b'T' => Some(StatusCode::TypeChanged),
            b'A' => Some(StatusCode::Added),
            b'D' => Some(StatusCode::Deleted),
            b'R' => Some(StatusCode::Renamed),
            b'C' => Some(StatusCode::Copied),
            b' ' | b'.' => Some(StatusCode::Unmodified),
            _ => None,
        }
    }
}

/// Tracked file status (index + worktree)
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TrackedStatus {
    pub index_status: StatusCode,
    pub worktree_status: StatusCode,
}

/// Unmerged (conflict) status
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct UnmergedStatus {
    pub first_head: UnmergedStatusCode,
    pub second_head: UnmergedStatusCode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UnmergedStatusCode {
    Added,
    Deleted,
    Updated,
}

impl UnmergedStatusCode {
    fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            b'A' => Some(UnmergedStatusCode::Added),
            b'D' => Some(UnmergedStatusCode::Deleted),
            b'U' => Some(UnmergedStatusCode::Updated),
            _ => None,
        }
    }
}

/// Complete file status
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FileStatus {
    Untracked,
    Ignored,
    Unmerged(UnmergedStatus),
    Tracked(TrackedStatus),
}

impl FileStatus {
    fn from_bytes(bytes: [u8; 2]) -> Option<Self> {
        let status = match bytes {
            [b'?', b'?'] => FileStatus::Untracked,
            [b'!', b'!'] => FileStatus::Ignored,
            [b'A', b'A'] => UnmergedStatus {
                first_head: UnmergedStatusCode::Added,
                second_head: UnmergedStatusCode::Added,
            }
            .into(),
            [b'D', b'D'] => UnmergedStatus {
                first_head: UnmergedStatusCode::Deleted,
                second_head: UnmergedStatusCode::Deleted,
            }
            .into(),
            [x, b'U'] => UnmergedStatus {
                first_head: UnmergedStatusCode::from_byte(x)?,
                second_head: UnmergedStatusCode::Updated,
            }
            .into(),
            [b'U', y] => UnmergedStatus {
                first_head: UnmergedStatusCode::Updated,
                second_head: UnmergedStatusCode::from_byte(y)?,
            }
            .into(),
            [x, y] => TrackedStatus {
                index_status: StatusCode::from_byte(x)?,
                worktree_status: StatusCode::from_byte(y)?,
            }
            .into(),
        };
        Some(status)
    }

    pub fn is_conflicted(&self) -> bool {
        matches!(self, FileStatus::Unmerged { .. })
    }

    pub fn is_created(&self) -> bool {
        match self {
            FileStatus::Tracked(tracked) => matches!(
                (tracked.index_status, tracked.worktree_status),
                (StatusCode::Added, _) | (_, StatusCode::Added)
            ),
            FileStatus::Untracked => true,
            _ => false,
        }
    }

    pub fn is_modified(&self) -> bool {
        match self {
            FileStatus::Tracked(tracked) => matches!(
                (tracked.index_status, tracked.worktree_status),
                (StatusCode::Modified, _) | (_, StatusCode::Modified)
            ),
            _ => false,
        }
    }

    pub fn is_untracked(&self) -> bool {
        matches!(self, FileStatus::Untracked)
    }

    /// 文件是否被删除（仅按删除状态判断，不再被工作区新内容覆盖）。
    pub fn is_deleted(&self) -> bool {
        match self {
            FileStatus::Tracked(tracked) => {
                matches!(tracked.index_status, StatusCode::Deleted)
                    || (matches!(tracked.worktree_status, StatusCode::Deleted)
                        && !matches!(tracked.index_status, StatusCode::Added))
            }
            _ => false,
        }
    }
}

impl From<UnmergedStatus> for FileStatus {
    fn from(value: UnmergedStatus) -> Self {
        FileStatus::Unmerged(value)
    }
}

impl From<TrackedStatus> for FileStatus {
    fn from(value: TrackedStatus) -> Self {
        FileStatus::Tracked(value)
    }
}

/// Stage status derived from index/worktree combination
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum StageStatus {
    Staged,
    Unstaged,
    PartiallyStaged,
}

impl StageStatus {
    pub fn has_staged(&self) -> bool {
        matches!(self, StageStatus::Staged | StageStatus::PartiallyStaged)
    }
}

impl FileStatus {
    pub fn staging(&self) -> StageStatus {
        match self {
            FileStatus::Untracked | FileStatus::Ignored | FileStatus::Unmerged { .. } => {
                StageStatus::Unstaged
            }
            FileStatus::Tracked(tracked) => match (tracked.index_status, tracked.worktree_status) {
                (StatusCode::Unmodified, _) => StageStatus::Unstaged,
                (_, StatusCode::Unmodified) => StageStatus::Staged,
                _ => StageStatus::PartiallyStaged,
            },
        }
    }

    /// 右侧单字母徽标（VSCode 风格）：M 修改 / A 新增 / D 删除 / U 冲突 / R 改名 / T 类型变更。
    pub fn badge_letter(&self) -> char {
        self.badge_letter_for_section(Section::Changes)
    }

    /// 按所在分组返回单字母徽标：
    /// - `Section::Staged` 优先展示暂存区状态（`index_status`）；
    /// - `Section::Changes` 优先展示工作区状态（`worktree_status`）；
    /// - `Section::Conflict` 展示 `'C'`。
    pub fn badge_letter_for_section(&self, section: Section) -> char {
        match self {
            FileStatus::Untracked => 'U',
            FileStatus::Ignored => 'I',
            FileStatus::Unmerged { .. } => 'C',
            FileStatus::Tracked(t) => {
                let code = match section {
                    Section::Staged => {
                        if t.index_status != StatusCode::Unmodified {
                            t.index_status
                        } else {
                            t.worktree_status
                        }
                    }
                    Section::Changes => {
                        if t.worktree_status != StatusCode::Unmodified {
                            t.worktree_status
                        } else {
                            t.index_status
                        }
                    }
                    Section::Conflict => return 'C',
                };
                match code {
                    StatusCode::Modified => 'M',
                    StatusCode::Added => 'A',
                    StatusCode::Deleted => 'D',
                    StatusCode::Renamed => 'R',
                    StatusCode::Copied => 'C',
                    StatusCode::TypeChanged => 'T',
                    StatusCode::Unmodified => 'M',
                }
            }
        }
    }

    /// 该文件是否还有可暂存的工作区改动（含未跟踪文件）。
    pub fn has_unstaged_changes(&self) -> bool {
        match self {
            FileStatus::Untracked => true,
            FileStatus::Ignored | FileStatus::Unmerged { .. } => false,
            FileStatus::Tracked(t) => t.worktree_status != StatusCode::Unmodified,
        }
    }

    /// 该文件是否有已暂存的改动。
    pub fn has_staged_changes(&self) -> bool {
        match self {
            FileStatus::Tracked(t) => t.index_status != StatusCode::Unmodified,
            _ => false,
        }
    }
}

/// Section for grouping files in the git panel (VSCode 模型)。
/// 排序：合并冲突 < 已暂存 < 更改（未跟踪文件也归入更改，U 徽标区分）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Section {
    Conflict,
    Staged,
    Changes,
}

impl Section {
    pub fn title(&self) -> &'static str {
        match self {
            Section::Conflict => "合并更改",
            Section::Staged => "已暂存的更改",
            Section::Changes => "更改",
        }
    }

    /// 分组排序键（VSCode 顺序）。
    pub fn order(&self) -> u8 {
        match self {
            Section::Conflict => 0,
            Section::Staged => 1,
            Section::Changes => 2,
        }
    }
}

/// 一个仓库的状态快照（文件树着色/多仓库面板使用）。
#[derive(Clone, Debug, Default)]
pub struct RepoStatusSnapshot {
    /// 仓库根（本地绝对路径或远端绝对路径）。
    pub root: String,
    /// 仓库相对路径 → 文件状态。
    pub by_path: Arc<HashMap<String, FileStatus>>,
    /// 仓库相对路径（目录带尾部 `/`）→ 被 `.gitignore` 忽略。
    pub ignored: Arc<HashSet<String>>,
    /// 当前分支与上游信息（多仓库列表展示分支名用）。
    pub branch: BranchInfo,
}

/// A single file status entry
#[derive(Clone, Debug)]
pub struct StatusEntry {
    /// 相对仓库根的路径（改名时为改后的路径）。
    pub path: String,
    /// 改名/复制前的原路径（仅 R/C 状态存在）。
    pub orig_path: Option<String>,
    pub status: FileStatus,
    pub section: Section,
}

/// Diff stat for a file (added/deleted lines)
#[derive(Clone, Copy, Debug, Default)]
pub struct DiffStat {
    pub added: u32,
    pub deleted: u32,
}

/// 分支信息，来自 `git status --porcelain=v2 --branch` 的头部。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BranchInfo {
    /// 当前分支名；分离 HEAD 或尚未提交时为空。
    pub name: Option<String>,
    /// 当前 HEAD 指向的提交号；尚未提交时为空。
    pub oid: Option<String>,
    /// HEAD 处于分离状态。
    pub detached: bool,
    /// 上游分支名（如 `origin/main`）。
    pub upstream: Option<String>,
    /// 领先上游的提交数。
    pub ahead: u32,
    /// 落后上游的提交数。
    pub behind: u32,
}

impl BranchInfo {
    /// 展示用分支名：分离 HEAD 回退到短提交号，无 HEAD 时返回 `None`。
    pub fn display_name(&self) -> Option<String> {
        if let Some(name) = self.name.as_deref().filter(|n| !n.is_empty()) {
            return Some(name.to_string());
        }
        if self.detached {
            return self.oid.as_ref().map(|oid| oid.chars().take(7).collect());
        }
        None
    }
}

/// Parsed git status output
#[derive(Clone, Debug, Default)]
pub struct GitStatus {
    pub entries: Arc<[StatusEntry]>,
    pub branch: BranchInfo,
}

impl GitStatus {
    /// Parse `git status --porcelain=v2 --branch -z` output.
    ///
    /// 记录以 NUL 分隔；改名/复制条目（`2 ...`）的 `<path>` 与 `<origPath>`
    /// 也由 NUL 分隔，因此解析时按 token 推进而不是按行切。
    pub fn parse(output: &str) -> Self {
        let mut entries: Vec<StatusEntry> = Vec::new();
        let mut branch = BranchInfo::default();
        let mut tokens = output.split('\0');
        while let Some(record) = tokens.next() {
            if record.is_empty() {
                continue;
            }
            if let Some(header) = record.strip_prefix("# ") {
                if let Some(oid) = header.strip_prefix("branch.oid ") {
                    if oid != "(initial)" {
                        branch.oid = Some(oid.to_string());
                    }
                } else if let Some(head) = header.strip_prefix("branch.head ") {
                    if head == "(detached)" {
                        branch.detached = true;
                        branch.name = None;
                    } else {
                        branch.name = Some(head.to_string());
                    }
                } else if let Some(upstream) = header.strip_prefix("branch.upstream ") {
                    branch.upstream = Some(upstream.to_string());
                } else if let Some(ab) = header.strip_prefix("branch.ab ") {
                    let mut parts = ab.split_whitespace();
                    branch.ahead = parts
                        .next()
                        .and_then(|s| s.strip_prefix('+'))
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0);
                    branch.behind = parts
                        .next()
                        .and_then(|s| s.strip_prefix('-'))
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0);
                }
                continue;
            }
            let status = match record.as_bytes()[0] {
                b'1' => {
                    // 1 <XY> <sub> <mH> <mI> <mW> <hH> <hI> <path>
                    let Some((xy, path)) = v2_fields(record, 8) else {
                        continue;
                    };
                    let Some(status) = parse_xy(xy) else {
                        continue;
                    };
                    status_entry(path.to_string(), None, status)
                }
                b'2' => {
                    // 2 <XY> <sub> <mH> <mI> <mW> <hH> <hI> <X><score> <path>\0<origPath>
                    let Some((xy, path)) = v2_fields(record, 9) else {
                        continue;
                    };
                    let orig_path = tokens.next().filter(|p| !p.is_empty()).map(str::to_string);
                    let Some(status) = parse_xy(xy) else {
                        continue;
                    };
                    status_entry(path.to_string(), orig_path, status)
                }
                b'u' => {
                    // u <XY> <sub> <m1> <m2> <m3> <mW> <h1> <h2> <h3> <path>
                    let Some((xy, path)) = v2_fields(record, 10) else {
                        continue;
                    };
                    let Some(status) = parse_xy(xy) else {
                        continue;
                    };
                    status_entry(path.to_string(), None, status)
                }
                b'?' => {
                    let Some(path) = record.strip_prefix("? ") else {
                        continue;
                    };
                    status_entry(path.to_string(), None, FileStatus::Untracked)
                }
                b'!' => {
                    let Some(path) = record.strip_prefix("! ") else {
                        continue;
                    };
                    status_entry(path.to_string(), None, FileStatus::Ignored)
                }
                _ => continue,
            };
            entries.push(status);
        }

        entries.sort_by(|a, b| a.path.cmp(&b.path));

        Self {
            entries: entries.into(),
            branch,
        }
    }
}

fn status_entry(path: String, orig_path: Option<String>, status: FileStatus) -> StatusEntry {
    // 子模块/嵌套仓库在 porcelain v2 中一般不带 `/`；仍防御性剥掉尾部
    // 斜杠，与文件树/暂存操作的路径保持一致。
    let path = path.strip_suffix('/').unwrap_or(&path).to_string();
    let section = classify_section(&status);
    StatusEntry {
        path,
        orig_path,
        status,
        section,
    }
}

/// 把 `1`/`2`/`u` 记录的 `XY` 与路径分开。
///
/// `prefix_len` 是 `XY` 之后到 `<path>` 之前的字段数（含 `XY` 本身）。
fn v2_fields(record: &str, prefix_len: usize) -> Option<(&str, &str)> {
    let mut parts = record.splitn(prefix_len + 1, ' ');
    let kind = parts.next()?;
    if kind.is_empty() {
        return None;
    }
    let xy = parts.next()?;
    for _ in 0..prefix_len.saturating_sub(2) {
        parts.next()?;
    }
    let path = parts.next()?;
    Some((xy, path))
}

fn parse_xy(xy: &str) -> Option<FileStatus> {
    let bytes = xy.as_bytes();
    if bytes.len() < 2 {
        return None;
    }
    FileStatus::from_bytes([bytes[0], bytes[1]])
}

fn classify_section(status: &FileStatus) -> Section {
    if status.is_conflicted() {
        Section::Conflict
    } else {
        // VSCode 模型：未跟踪文件同样归入“更改”（U 徽标区分），
        // 不再单独分组。
        match status.staging() {
            StageStatus::Staged => Section::Staged,
            // 部分暂存（MM/AM 等）同时有已暂存与未暂存改动：
            // 列表中只出现一次，归入“更改”，避免同一文件在两组重复出现
            // 导致暂存/取消暂存按钮语义混乱。
            StageStatus::Unstaged | StageStatus::PartiallyStaged => Section::Changes,
        }
    }
}

/// Parse `git diff --numstat` output
pub fn parse_numstat(output: &str) -> Vec<(String, DiffStat)> {
    let mut entries: Vec<(String, DiffStat)> = output
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() {
                return None;
            }
            let mut parts = line.splitn(3, '\t');
            let added_str = parts.next()?;
            let deleted_str = parts.next()?;
            let path = parts.next()?;
            // Skip binary files (shown as "-\t-")
            let added = added_str.parse::<u32>().ok()?;
            let deleted = deleted_str.parse::<u32>().ok()?;
            Some((path.to_string(), DiffStat { added, deleted }))
        })
        .collect();

    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries.dedup_by(|a, b| a.0 == b.0);
    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_status_simple() {
        let input = "# branch.oid abc123\0# branch.head main\0# branch.upstream origin/main\0# branch.ab +1 -2\0\
                     \x31 M. N... 100644 100644 100644 aaa bbb src/main.rs\0\
                     ? src/new_file.rs\0";
        let status = GitStatus::parse(input);
        assert_eq!(status.entries.len(), 2);
        assert_eq!(status.entries[0].path, "src/main.rs");
        assert!(status.entries[0].status.is_modified());
        // "M." = 仅暂存区有改动 → 已暂存组
        assert_eq!(status.entries[0].section, Section::Staged);
        assert_eq!(status.entries[1].path, "src/new_file.rs");
        assert!(status.entries[1].status.is_untracked());
        // 未跟踪文件归入“更改”（VSCode 模型，U 徽标区分）。
        assert_eq!(status.entries[1].section, Section::Changes);
        assert_eq!(status.branch.name.as_deref(), Some("main"));
        assert_eq!(status.branch.upstream.as_deref(), Some("origin/main"));
        assert_eq!((status.branch.ahead, status.branch.behind), (1, 2));
    }

    #[test]
    fn test_parse_status_sections() {
        //  .M = 仅工作区修改 → 更改；MM = 部分暂存 → 更改；A. = 新增已暂存 → 已暂存
        let input = "\x31 .M N... 100644 100644 100644 aaa bbb a.rs\0\
                     \x31 MM N... 100644 100644 100644 aaa bbb b.rs\0\
                     \x31 A. N... 000000 100644 100644 aaa bbb c.rs\0";
        let status = GitStatus::parse(input);
        assert_eq!(status.entries[0].section, Section::Changes);
        assert_eq!(status.entries[1].section, Section::Changes);
        assert_eq!(status.entries[2].section, Section::Staged);
        assert_eq!(status.entries[0].status.badge_letter(), 'M');
        assert_eq!(status.entries[2].status.badge_letter(), 'A');
        assert!(status.entries[0].status.has_unstaged_changes());
        assert!(status.entries[2].status.has_staged_changes());
    }

    #[test]
    fn test_parse_status_conflict() {
        let input = "u UU N... 100644 100644 100644 100644 aaa bbb ccc conflict.txt\0";
        let status = GitStatus::parse(input);
        assert_eq!(status.entries.len(), 1);
        assert!(status.entries[0].status.is_conflicted());
        assert_eq!(status.entries[0].section, Section::Conflict);
    }

    #[test]
    fn test_parse_status_rename_consumes_orig_path_token() {
        let input = "\x32 R. N... 100644 100644 100644 aaa bbb R100 new name.rs\0old name.rs\0\
                     ? after.rs\0";
        let status = GitStatus::parse(input);
        assert_eq!(status.entries.len(), 2);
        let renamed = status
            .entries
            .iter()
            .find(|e| e.path == "new name.rs")
            .expect("renamed entry must be parsed");
        assert_eq!(renamed.orig_path.as_deref(), Some("old name.rs"));
        assert_eq!(renamed.status.badge_letter(), 'R');
        assert!(status.entries.iter().any(|e| e.path == "after.rs"));
    }

    #[test]
    fn test_parse_status_detached_initial_and_no_upstream() {
        let detached =
            GitStatus::parse("# branch.oid 0123456789abcdef\0# branch.head (detached)\0");
        assert!(detached.branch.detached);
        assert_eq!(detached.branch.display_name().as_deref(), Some("0123456"));

        let initial = GitStatus::parse("# branch.oid (initial)\0# branch.head main\0");
        assert_eq!(initial.branch.name.as_deref(), Some("main"));
        assert!(initial.branch.oid.is_none());
        assert_eq!(initial.branch.upstream, None);
    }

    /// 子模块/嵌套仓库条目保留且剥掉尾部 `/`。
    #[test]
    fn test_parse_status_submodule_kept() {
        let input = "? sub2/\0\x31 .M S.M. 160000 160000 160000 aaa bbb sub/\0";
        let status = GitStatus::parse(input);
        assert_eq!(status.entries.len(), 2);
        let sub2 = status.entries.iter().find(|e| e.path == "sub2").unwrap();
        assert!(sub2.status.is_untracked());
        assert_eq!(sub2.section, Section::Changes);
        let sub = status.entries.iter().find(|e| e.path == "sub").unwrap();
        assert!(sub.status.is_modified());
        assert_eq!(sub.section, Section::Changes);
        assert!(
            status.entries.iter().all(|e| !e.path.ends_with('/')),
            "路径后缀必须剥掉，与文件树/暂存操作的路径一致"
        );
    }

    #[test]
    fn test_parse_numstat() {
        let input = "10\t5\tsrc/main.rs\n3\t1\tREADME.md\n";
        let entries = parse_numstat(input);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].0, "README.md");
        assert_eq!(entries[0].1.added, 3);
        assert_eq!(entries[0].1.deleted, 1);
    }
}
