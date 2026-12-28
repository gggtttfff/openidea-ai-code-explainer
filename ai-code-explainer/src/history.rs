//! 按项目隔离的历史会话，保存在插件数据目录。

use std::time::{SystemTime, UNIX_EPOCH};

use openidea_plugin::host::{self, fs};
use openidea_plugin::LogLevel;
use serde::{Deserialize, Serialize};

use crate::{Thread, ThreadStatus, Turn};

/// 每个项目最多保留多少条历史会话。
const MAX_ENTRIES: usize = 30;
/// 历史摘要里预览文本的最大字符数。
const PREVIEW_CHARS: usize = 72;

/// 一条完整的历史会话。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryEntry {
    #[serde(default)]
    pub id: u64,
    #[serde(default)]
    pub created_at: u64,
    #[serde(default)]
    pub updated_at: u64,
    pub path: String,
    #[serde(default)]
    pub language: String,
    pub start_line: u32,
    pub end_line: u32,
    pub code: String,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub turns: Vec<Turn>,
    #[serde(default)]
    pub omp_session_id: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub thinking: String,
}

/// 发给侧边栏历史列表的摘要。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HistorySummary {
    pub id: u64,
    pub created_at: u64,
    pub updated_at: u64,
    pub path: String,
    pub start_line: u32,
    pub end_line: u32,
    pub preview: String,
}

/// 1.1 计算项目对应的历史文件路径：对规范化后的项目根做 FNV-1a 哈希。
pub fn file_path(project_root: &str) -> Result<String, openidea_plugin::Error> {
    let dir = fs::plugin_dir()?;
    let normalized = project_root.replace('\\', "/").trim_end_matches('/').to_lowercase();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in normalized.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let separator = if dir.contains('\\') { '\\' } else { '/' };
    Ok(format!("{}{}history-{hash:016x}.json", dir.trim_end_matches(['/', '\\']), separator))
}

/// 1.2 读取某项目的历史会话，按最近更新倒序。
pub fn list(project_root: &str) -> Vec<HistoryEntry> {
    let path = match file_path(project_root) {
        Ok(path) => path,
        Err(error) => {
            host::log(LogLevel::Warn, &format!("AI 代码解释：无法定位历史目录：{error}"));
            return Vec::new();
        }
    };
    let text = match fs::read_file(&path) {
        Ok(text) => text,
        Err(_) => return Vec::new(),
    };
    let mut entries: Vec<HistoryEntry> = match serde_json::from_str(&text) {
        Ok(entries) => entries,
        Err(error) => {
            host::log(LogLevel::Warn, &format!("AI 代码解释：历史文件解析失败：{error}"));
            return Vec::new();
        }
    };
    entries.sort_by(|left, right| right.updated_at.cmp(&left.updated_at).then(right.id.cmp(&left.id)));
    entries
}

/// 1.3 写入某项目的历史会话。
fn write_entries(project_root: &str, entries: &[HistoryEntry]) -> Result<(), openidea_plugin::Error> {
    let path = file_path(project_root)?;
    let text = serde_json::to_string(entries).map_err(|error| openidea_plugin::Error::Invalid(error.to_string()))?;
    fs::write_file(&path, &text)
}

/// 1.4 新增或更新一条历史会话；`entry.id == 0` 表示新建，返回实际 id。
pub fn upsert(
    project_root: &str,
    mut entry: HistoryEntry,
) -> Result<(u64, Vec<HistoryEntry>), openidea_plugin::Error> {
    let mut entries = list(project_root);
    let now = now_millis();
    if entry.id == 0 {
        let max_id = entries.iter().map(|item| item.id).max().unwrap_or(0);
        entry.id = now.max(max_id + 1);
        entry.created_at = now;
        entry.updated_at = now;
        entries.insert(0, entry.clone());
    } else {
        entry.updated_at = now;
        if let Some(existing) = entries.iter_mut().find(|item| item.id == entry.id) {
            entry.created_at = existing.created_at;
            *existing = entry.clone();
        } else {
            // 1.1 原条目已被上限挤出：保留会话原有创建时间，不重置为当前时间
            if entry.created_at == 0 {
                entry.created_at = now;
            }
            // 1.2 复活条目排到所有并列时间之前，避免插入后被上限截断
            let latest_updated_at = entries.iter().map(|item| item.updated_at).max().unwrap_or(0);
            entry.updated_at = now.max(latest_updated_at.saturating_add(1));
            entries.insert(0, entry.clone());
        }
    }
    entries.sort_by(|left, right| right.updated_at.cmp(&left.updated_at).then(right.id.cmp(&left.id)));
    entries.truncate(MAX_ENTRIES);
    write_entries(project_root, &entries)?;
    Ok((entry.id, entries))
}

/// 1.5 按 id 查找一条历史会话。
pub fn find(project_root: &str, id: u64) -> Option<HistoryEntry> {
    list(project_root).into_iter().find(|entry| entry.id == id)
}

/// 1.6 转成给侧边栏展示的摘要列表。
pub fn summaries(entries: &[HistoryEntry]) -> Vec<HistorySummary> {
    entries
        .iter()
        .map(|entry| HistorySummary {
            id: entry.id,
            created_at: entry.created_at,
            updated_at: entry.updated_at,
            path: entry.path.clone(),
            start_line: entry.start_line,
            end_line: entry.end_line,
            preview: preview_text(entry),
        })
        .collect()
}

/// 把会话线程转换成历史记录；`thread.history_id` 为空表示新建。
pub fn entry_from_thread(thread: &Thread) -> HistoryEntry {
    HistoryEntry {
        id: thread.history_id.unwrap_or(0),
        created_at: thread.created_at,
        updated_at: 0,
        path: thread.path.clone(),
        language: thread.language.clone(),
        start_line: thread.start_line,
        end_line: thread.end_line,
        code: thread.code.clone(),
        truncated: thread.truncated,
        turns: thread.turns.clone(),
        omp_session_id: thread.omp_session_id.clone(),
        model: thread.model.clone(),
        thinking: thread.thinking.clone(),
    }
}

/// 把历史记录还原成可展示、可追问的会话线程。
pub fn thread_from_entry(id: u64, entry: HistoryEntry, fallback_session_id: String) -> Thread {
    Thread {
        id,
        path: entry.path,
        language: entry.language,
        start_line: entry.start_line,
        end_line: entry.end_line,
        code: entry.code,
        truncated: entry.truncated,
        status: ThreadStatus::Done,
        error: None,
        turns: entry.turns,
        omp_session_id: if entry.omp_session_id.is_empty() { fallback_session_id } else { entry.omp_session_id },
        history_id: Some(entry.id),
        created_at: entry.created_at,
        model: entry.model,
        thinking: entry.thinking,
    }
}

fn preview_text(entry: &HistoryEntry) -> String {
    let source = entry
        .turns
        .iter()
        .rev()
        .find_map(|turn| {
            let answer = turn.answer.trim();
            if answer.is_empty() { None } else { Some(answer) }
        })
        .unwrap_or("");
    let line = source
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with("```"))
        .unwrap_or("");
    let cleaned: String = line
        .trim_start_matches(['#', '*', '>', '-', ' ', '`'])
        .chars()
        .take(PREVIEW_CHARS)
        .collect();
    cleaned.trim().to_owned()
}

pub fn now_millis() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|duration| duration.as_millis() as u64).unwrap_or(0)
}
