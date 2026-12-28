//! 通过本机 `omp` 只读 Agent 解释代码。
//!
//! 供应商、模型与密钥都由系统 `omp` 配置管理；插件只读取模型目录、
//! 传入选中的代码和系统提示词，并解析 `--mode=json` 的流式事件。

use std::collections::HashMap;
use std::time::{Duration, Instant};

use openidea_plugin::host::{self, Command};
use openidea_plugin::{Error, Project};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 已批准的程序名；与 `plugin.toml` 的 `process:omp` 能力一致。
pub const OMP_PROGRAM: &str = "omp";
/// 只允许三个只读内置工具，不加载 MCP、LSP、扩展、技能、规则或上下文文件。
pub const READ_ONLY_TOOLS: &str = "read,grep,glob";
/// 默认系统提示词。
pub const DEFAULT_SYSTEM_PROMPT: &str = "你是一个只读的代码解释助手，读取理解代码后给出通俗易懂的解释";
/// 默认思考强度。
pub const DEFAULT_THINKING: &str = "high";
/// 不知道模型上下文窗口时，单次发送的代码字符上限。
pub const DEFAULT_CODE_CHARS: usize = 20_000;
/// 按模型上下文窗口换算代码字符上限时保留的最小值。
const MIN_CODE_CHARS: usize = 8_000;
/// 按模型上下文窗口换算代码字符上限时保留的最大值。
const MAX_CODE_CHARS: usize = 60_000;
/// 不知道模型上下文窗口时，生成压缩配置使用的默认窗口大小。
const DEFAULT_CONTEXT_WINDOW: u64 = 128_000;
/// 单次 OMP 运行的最长时间（包含自动压缩耗时）。
const MAX_RUN_DURATION: Duration = Duration::from_secs(300);
/// 轮询子进程输出的间隔，顺便用来续期宿主后台任务。
const POLL_TIMEOUT_MS: u32 = 200;
/// agent_end 后等待自动压缩续写或进程退出的宽限时间。
const FINISH_GRACE: Duration = Duration::from_secs(5);
/// OMP 支持的思考强度取值。
const THINKING_LEVELS: &[&str] = &["off", "minimal", "low", "medium", "high", "xhigh", "max", "auto"];

/// 模型返回的完整结果：正式回答与思考过程。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Completion {
    pub content: String,
    pub reasoning: String,
}

/// 调用 OMP 失败的原因。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentError {
    Cancelled,
    Failed(String),
}

/// 一个可选的 OMP 模型。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelOption {
    /// 传给 `omp --model` 的选择器（`provider/model`）。
    pub selector: String,
    /// 下拉框里显示的名称。
    pub name: String,
    /// 供应商，用于下拉框分组。
    pub provider: String,
    /// 该模型支持的思考强度；空表示不支持思考选择。
    #[serde(default)]
    pub thinking: Vec<String>,
    /// 模型上下文窗口（token）；0 表示 OMP 未提供。
    #[serde(default)]
    pub context_window: u64,
    /// 模型单次输出上限（token）；0 表示 OMP 未提供。
    #[serde(default)]
    pub max_tokens: u64,
}

/// `omp models --json` 与默认模型配置组成的模型目录。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Catalog {
    pub models: Vec<ModelOption>,
    pub default_model: String,
    pub default_thinking: String,
}

/// 根据模型目录和用户偏好解析出的实际选择。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Selection {
    pub model: String,
    pub thinking: String,
    pub thinking_options: Vec<String>,
    /// 实际选中模型的上下文窗口（token）；0 表示未知。
    pub context_window: u64,
}

/// 1.1 调用 `omp` 获取模型目录与默认模型。
pub fn fetch_catalog(project: &Project) -> Result<Catalog, String> {
    let models = fetch_models(project)?;

    // 1.2 读取系统 OMP 的默认模型角色，失败时退回第一个模型
    let (mut default_model, mut default_thinking) = match project.run_process(
        OMP_PROGRAM,
        &["config".into(), "get".into(), "modelRoles".into()],
        None,
    ) {
        Ok(output) if output.status == Some(0) => parse_default_model(&output.stdout),
        _ => (String::new(), DEFAULT_THINKING.to_owned()),
    };
    if default_thinking.trim().is_empty() {
        default_thinking = DEFAULT_THINKING.to_owned();
    }
    if !models.iter().any(|model| model.selector == default_model) {
        default_model = models.first().map(|model| model.selector.clone()).unwrap_or_default();
    }
    Ok(Catalog { models, default_model, default_thinking })
}

fn fetch_models(project: &Project) -> Result<Vec<ModelOption>, String> {
    let output = project
        .run_process(OMP_PROGRAM, &["models".into(), "--json".into(), "--no-extensions".into()], None)
        .map_err(|error| describe_omp_error(&error))?;
    if output.status != Some(0) {
        return Err(format!("omp models 退出码 {:?}：{}", output.status, summarize_text(&output.stderr)));
    }
    parse_models(&output.stdout)
}

/// 1.2 探测宿主已批准的 omp 是否可运行并返回版本信息，用于设置弹层的检测与校验。
pub fn probe_version(project: Option<&Project>) -> Result<String, String> {
    let args = ["--version".to_owned()];
    let output = match project {
        Some(project) => project.run_process(OMP_PROGRAM, &args, None),
        None => host::run_process(OMP_PROGRAM, &args, None),
    }
    .map_err(|error| describe_omp_error(&error))?;
    if output.status != Some(0) {
        let status = output.status.unwrap_or(-1);
        // 1.1 优先展示 stderr，没有时退回 stdout
        let detail = summarize_text(&output.stderr);
        let detail = if detail.is_empty() { summarize_text(&output.stdout) } else { detail };
        let summary = if detail.is_empty() {
            format!("omp --version 退出码 {status}")
        } else {
            format!("omp --version 退出码 {status}：{detail}")
        };
        return Err(probe_failure(&summary));
    }
    // 1.2 版本信息通常在 stdout，个别构建写到 stderr，统一兜底
    let mut version = summarize_text(&output.stdout);
    if version.is_empty() {
        version = summarize_text(&output.stderr);
    }
    if version.is_empty() {
        return Err(probe_failure("omp --version 没有输出版本信息"));
    }
    Ok(version)
}

/// 1.3 探测失败（退出码非 0 或没有版本输出）时统一带不可用前缀和权限页指引。
fn probe_failure(detail: &str) -> String {
    format!(
        "{UNAVAILABLE_PREFIX}{detail}。\
         请到 设置 › 插件 › 已安装 › AI 代码解释 › 权限 里重新选择 omp 可执行文件。"
    )
}

/// OMP 进程无法启动时统一使用的前缀，供 [`is_unavailable`] 判断。
pub const UNAVAILABLE_PREFIX: &str = "OMP 不可用：";

/// 是否是“进程没有任何机会启动”的错误（权限未授予、可执行文件为空、项目未信任）。
pub fn is_unavailable(error: &str) -> bool {
    error.starts_with(UNAVAILABLE_PREFIX)
}

/// 把宿主返回的进程错误转换成可操作的中文提示。
pub fn describe_omp_error(error: &Error) -> String {
    match error {
        Error::Denied(capability) if capability.starts_with("process:omp:") => format!(
            "{UNAVAILABLE_PREFIX}已批准的 omp 可执行文件不可用：{capability}。\
             请到 设置 › 插件 › 已安装 › AI 代码解释 › 权限 里重新选择 omp 可执行文件。"
        ),
        Error::Denied(capability) => format!(
            "{UNAVAILABLE_PREFIX}调用本机 omp 需要 process:omp 权限（当前未授予：{capability}）。\
             请到 设置 › 插件 › 已安装 › AI 代码解释 › 权限 中允许 process:omp，并为它选择 omp 可执行文件。"
        ),
        Error::NotFound(message) => format!(
            "{UNAVAILABLE_PREFIX}找不到 omp 可执行文件（{message}）。\
             请确认 omp 已安装并在 PATH 中，或在 设置 › 插件 › 已安装 › AI 代码解释 › 权限 里为 process:omp 选择 omp 可执行文件。"
        ),
        Error::Cancelled => "调用 omp 已取消。".to_owned(),
        Error::Stale => "调用 omp 失败：状态已过期，请重试。".to_owned(),
        Error::Failed(message) | Error::Invalid(message) => describe_process_failure(message),
    }
}

fn describe_process_failure(message: &str) -> String {
    let lower = message.to_ascii_lowercase();
    // 1.1 权限已勾选但可执行文件为空或未绑定（宿主批准时没找到程序，没有 pin）
    if lower.contains("was not found on path when this permission was allowed")
        || lower.contains("no program was confirmed")
        || lower.contains("was not found on path")
        || lower.contains("no such program")
    {
        return format!(
            "{UNAVAILABLE_PREFIX}process:omp 权限已勾选，但没有绑定可用的 omp 可执行文件。\
             请到 设置 › 插件 › 已安装 › AI 代码解释 › 权限 里清除 process:omp 后重新勾选以自动查找 PATH 中的 omp，\
             或手动选择 omp 的完整可执行文件路径。（原始错误：{message}）"
        );
    }
    // 1.2 已批准的 omp 被删除或内容变化
    if lower.contains("changed since it was approved")
        || lower.contains("changed or is missing")
        || lower.contains("confirm the plugin's permissions again")
    {
        return format!(
            "{UNAVAILABLE_PREFIX}已批准的 omp 可执行文件缺失或被修改。\
             请到 设置 › 插件 › 已安装 › AI 代码解释 › 权限 里重新选择 omp 可执行文件。（原始错误：{message}）"
        );
    }
    // 1.3 项目未受信任
    if lower.contains("not trusted for process execution") {
        return format!(
            "{UNAVAILABLE_PREFIX}当前项目未信任，OpenIDEA 不允许运行外部程序；\
             请先信任该项目后重试。（原始错误：{message}）"
        );
    }
    // 1.4 可执行文件启动失败（选错文件、无执行权限、架构不匹配等）
    format!(
        "{UNAVAILABLE_PREFIX}无法启动 omp 可执行文件：{message}。\
         请到 设置 › 插件 › 已安装 › AI 代码解释 › 权限 里重新选择正确的 omp 可执行文件（或点“重置可执行文件”）。"
    )
}

/// 2.1 解析 `omp models --json` 输出。
pub fn parse_models(stdout: &str) -> Result<Vec<ModelOption>, String> {
    #[derive(Deserialize)]
    struct RawResponse {
        #[serde(default)]
        models: Vec<RawModel>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct RawModel {
        selector: String,
        #[serde(default)]
        name: Option<String>,
        provider: String,
        #[serde(default)]
        kind: Option<String>,
        #[serde(default)]
        thinking: Option<Vec<String>>,
        #[serde(default)]
        context_window: Option<u64>,
        #[serde(default)]
        max_tokens: Option<u64>,
    }

    let response: RawResponse =
        serde_json::from_str(stdout).map_err(|error| format!("解析 OMP 模型列表失败：{error}"))?;
    Ok(response
        .models
        .into_iter()
        .filter(|model| model.kind.as_deref().is_none_or(|kind| kind == "chat"))
        .map(|model| {
            let name = model
                .name
                .map(|name| name.trim().to_owned())
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| model.selector.rsplit('/').next().unwrap_or(&model.selector).to_owned());
            let thinking = model
                .thinking
                .unwrap_or_default()
                .into_iter()
                .filter(|level| THINKING_LEVELS.contains(&level.as_str()))
                .collect();
            ModelOption {
                selector: model.selector,
                name,
                provider: model.provider,
                thinking,
                context_window: model.context_window.unwrap_or(0),
                max_tokens: model.max_tokens.unwrap_or(0),
            }
        })
        .collect())
}

/// 2.2 解析 `omp config get modelRoles`，取出默认模型和附带思考强度。
pub fn parse_default_model(stdout: &str) -> (String, String) {
    let value: Value = match serde_json::from_str(stdout) {
        Ok(value) => value,
        Err(_) => return (String::new(), DEFAULT_THINKING.to_owned()),
    };
    let Some(default) = value.get("default").and_then(Value::as_str).map(str::trim).filter(|text| !text.is_empty())
    else {
        return (String::new(), DEFAULT_THINKING.to_owned());
    };
    if let Some((selector, level)) = default.rsplit_once(':') {
        if THINKING_LEVELS.contains(&level) {
            return (selector.to_owned(), level.to_owned());
        }
    }
    (default.to_owned(), DEFAULT_THINKING.to_owned())
}

/// 3.1 根据目录和偏好决定模型、思考强度与可选思考档位。
pub fn resolve_selection(catalog: &Catalog, preferred_model: &str, preferred_thinking: &str) -> Selection {
    let exists = |selector: &str| catalog.models.iter().any(|model| model.selector == selector);
    let model = if !preferred_model.is_empty() && exists(preferred_model) {
        preferred_model.to_owned()
    } else if !catalog.default_model.is_empty() && exists(&catalog.default_model) {
        catalog.default_model.clone()
    } else if let Some(first) = catalog.models.first() {
        first.selector.clone()
    } else {
        preferred_model.to_owned()
    };
    let thinking_options =
        catalog.models.iter().find(|option| option.selector == model).map(|option| option.thinking.clone()).unwrap_or_default();
    let context_window =
        catalog.models.iter().find(|option| option.selector == model).map(|option| option.context_window).unwrap_or(0);
    let wanted = if !preferred_thinking.is_empty() { preferred_thinking } else { &catalog.default_thinking };
    // 模型不能选思考时默认 high；能选但当前值无效时也尽量回到 high
    let thinking = if thinking_options.iter().any(|level| level == wanted) {
        wanted.to_owned()
    } else if thinking_options.iter().any(|level| level == DEFAULT_THINKING) {
        DEFAULT_THINKING.to_owned()
    } else if let Some(level) = thinking_options.last() {
        level.clone()
    } else {
        DEFAULT_THINKING.to_owned()
    };
    Selection { model, thinking, thinking_options, context_window }
}

/// 3.2 按模型上下文窗口估算单次发送的代码字符上限：窗口的三分之一，限制在 8k–60k。
pub fn code_char_limit(context_window: u64) -> usize {
    if context_window == 0 {
        return DEFAULT_CODE_CHARS;
    }
    ((context_window / 3) as usize).clamp(MIN_CODE_CHARS, MAX_CODE_CHARS)
}

/// 3.3 生成 OMP 覆盖配置：为长对话和小上下文模型开启自动压缩，并预留输出与摘要 token。
pub fn compaction_overlay(context_window: u64) -> String {
    let window = if context_window == 0 { DEFAULT_CONTEXT_WINDOW } else { context_window };
    let reserve_tokens = (window / 8).clamp(2_048, 16_384);
    let summary_tokens = (window / 24).clamp(512, 4_096);
    let keep_recent_tokens = (window / 10).clamp(1_500, 16_000);
    format!(
        "# 由 AI 代码解释插件生成：开启上下文压缩，避免长对话或小窗口模型请求失败。
compaction:
  enabled: true
  thresholdPercent: 70
  reserveTokens: {reserve_tokens}
  summaryMaxTokens: {summary_tokens}
  keepRecentTokens: {keep_recent_tokens}
  autoContinue: true
  midTurnEnabled: true
  supersedeReads: true
  dropUseless: true
"
    )
}

/// 4.1 构造 OMP 命令：只读工具 + 系统提示词 + 模型/思考 + JSON 事件流 + 压缩配置。
pub fn build_command(
    model: &str,
    thinking: &str,
    system_prompt: &str,
    session_id: &str,
    prompt: &str,
    overlay_path: Option<&str>,
) -> Command {
    let thinking = if thinking.trim().is_empty() { DEFAULT_THINKING } else { thinking.trim() };
    let mut command = Command::new(OMP_PROGRAM)
        .arg("--mode=json")
        .arg("--no-tools")
        .arg(&tools_argument())
        .arg("--no-lsp")
        .arg("--no-extensions")
        .arg("--no-skills")
        .arg("--no-rules")
        .arg("--no-context-files")
        .arg("--no-title")
        .arg("--offline")
        .arg("--auto-approve")
        .arg("--thinking")
        .arg(thinking)
        .arg("--session-id")
        .arg(session_id)
        .arg("--append-system-prompt")
        .arg(&append_system_prompt(system_prompt));
    if let Some(path) = overlay_path.map(str::trim).filter(|path| !path.is_empty()) {
        command = command.arg("--config").arg(path);
    }
    if !model.trim().is_empty() {
        command = command.arg("--model").arg(model.trim());
    }
    command.arg("-p").arg(prompt)
}

fn tools_argument() -> String {
    format!("--tools={READ_ONLY_TOOLS}")
}

/// 4.2 把用户系统提示词和固定的只读约束拼在一起。
pub fn append_system_prompt(system_prompt: &str) -> String {
    let base = system_prompt.trim();
    let base = if base.is_empty() { DEFAULT_SYSTEM_PROMPT } else { base };
    format!(
        "{base}\n\n\
         当前会话由用户在 OpenIDEA 的 AI 代码解释面板中交互式发起，可能附带选中的代码，也可能是直接提问。\n\
         你只能使用 read、grep、glob 三个只读工具查看项目内文件来补充上下文；不要修改、创建或删除文件，也不要尝试执行命令。\n\
         回答使用 Markdown：先用一两句话概括整体目的，再分点解释关键逻辑、边界条件和潜在风险，不要大段复述原代码。"
    )
}

/// 4.3 启动一次 OMP 只读会话并流式读取输出。
pub fn run_chat(
    project: &Project,
    model: &str,
    thinking: &str,
    system_prompt: &str,
    session_id: &str,
    prompt: &str,
    overlay_path: Option<&str>,
    mut on_delta: impl FnMut(&str, &str, &[ToolUpdate], Option<&str>) -> bool,
) -> Result<Completion, AgentError> {
    let command = build_command(model, thinking, system_prompt, session_id, prompt, overlay_path);
    let child = host::start(&command, Some(project))
        .map_err(|error| AgentError::Failed(describe_omp_error(&error)))?;
    // omp 在 stdin 是管道时会等待 EOF 才处理 -p；立即关闭 stdin，避免一直卡在生成中
    let _ = child.close_stdin();
    let started = Instant::now();
    let mut stream = OmpStream::new();
    let mut stderr = String::new();
    let mut exit_status: Option<i32> = None;
    let mut finished_at: Option<Instant> = None;

    // 5.1 轮询子进程输出，直到 agent_end 或进程退出
    loop {
        if started.elapsed() > MAX_RUN_DURATION {
            let _ = child.kill();
            return Err(AgentError::Failed(format!("OMP 超过 {} 秒未完成，已终止。", MAX_RUN_DURATION.as_secs())));
        }
        let chunk = match child.wait(POLL_TIMEOUT_MS) {
            Ok(chunk) => chunk,
            Err(error) => {
                let _ = child.kill();
                return Err(AgentError::Failed(format!("等待 OMP 输出失败：{error}")));
            }
        };
        if !chunk.stderr.is_empty() {
            push_stderr(&mut stderr, &chunk.stderr);
        }

        // 5.2 解析本批 stdout 事件并推给页面
        let (content_delta, reasoning_delta) = stream.feed(&chunk.stdout);
        let tool_updates = std::mem::take(&mut stream.tool_updates);
        let notice = stream.status.take();
        if !content_delta.is_empty() || !reasoning_delta.is_empty() || !tool_updates.is_empty() || notice.is_some() {
            if !on_delta(&content_delta, &reasoning_delta, &tool_updates, notice.as_deref()) {
                let _ = child.kill();
                return Err(AgentError::Cancelled);
            }
        } else if !on_delta("", "", &[], None) {
            let _ = child.kill();
            return Err(AgentError::Cancelled);
        }

        // 5.3 进程退出后处理尾部残行并结束
        if let Some(status) = chunk.status {
            exit_status = Some(status);
            let (tail_content, tail_reasoning) = stream.finish();
            let tail_tools = std::mem::take(&mut stream.tool_updates);
            let tail_notice = stream.status.take();
            if !tail_content.is_empty() || !tail_reasoning.is_empty() || !tail_tools.is_empty() || tail_notice.is_some() {
                if !on_delta(&tail_content, &tail_reasoning, &tail_tools, tail_notice.as_deref()) {
                    return Err(AgentError::Cancelled);
                }
            }
            break;
        }
        // 自动压缩续写可能在 agent_end 后稍晚开始，给一个短宽限期再结束进程
        if stream.finished {
            let since = *finished_at.get_or_insert_with(Instant::now);
            if since.elapsed() > FINISH_GRACE {
                let _ = child.kill();
                break;
            }
        } else {
            finished_at = None;
        }
    }

    // 5.4 汇总错误
    if let Some(error) = stream.error.take() {
        return Err(AgentError::Failed(format!("OMP 模型调用失败：{error}")));
    }
    if let Some(status) = exit_status {
        if status != 0 {
            let detail = summarize_stderr(&stderr, status);
            return Err(AgentError::Failed(format!("OMP 执行失败：{detail}")));
        }
    }
    Ok(stream.completion)
}

fn push_stderr(buffer: &mut String, text: &str) {
    buffer.push_str(text);
    if buffer.len() > 4096 {
        let mut start = buffer.len() - 4096;
        while start < buffer.len() && !buffer.is_char_boundary(start) {
            start += 1;
        }
        buffer.drain(..start);
    }
}

fn summarize_stderr(stderr: &str, status: i32) -> String {
    let text = summarize_text(stderr);
    if text.is_empty() {
        format!("退出码 {status}")
    } else {
        format!("退出码 {status}：{text}")
    }
}

fn summarize_text(text: &str) -> String {
    let trimmed = text.trim();
    let single_line: String = trimmed.chars().map(|ch| if ch.is_control() { ' ' } else { ch }).collect();
    let single_line = single_line.trim();
    if single_line.chars().count() > 400 {
        single_line.chars().rev().take(400).collect::<Vec<_>>().into_iter().rev().collect()
    } else {
        single_line.to_owned()
    }
}

/// 一次工具调用的开始或结束更新。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolUpdate {
    pub id: String,
    pub name: String,
    /// 工具结束时计算的耗时毫秒；开始时为 `None`。
    pub duration_ms: Option<u64>,
    /// 开始为 `None`，结束为是否成功。
    pub success: Option<bool>,
}

/// `omp --mode=json` 的事件流解析器。
#[derive(Default)]
pub struct OmpStream {
    pending: String,
    pub completion: Completion,
    pub error: Option<String>,
    /// 自动压缩上下文时给页面的状态提示，读取后清空。
    pub status: Option<String>,
    /// 本批解析出的工具调用更新，调用方读取后清空。
    pub tool_updates: Vec<ToolUpdate>,
    /// 正在执行的工具：调用 ID → (工具名, 开始时间)。
    tool_starts: HashMap<String, (String, Instant)>,
    pub finished: bool,
}

impl OmpStream {
    pub fn new() -> Self {
        Self::default()
    }

    /// 喂入一段 stdout 文本，返回本次解析出的增量内容。
    pub fn feed(&mut self, text: &str) -> (String, String) {
        self.pending.push_str(text);
        let mut content = String::new();
        let mut reasoning = String::new();
        while let Some(position) = self.pending.find('\n') {
            let line: String = self.pending.drain(..=position).collect();
            self.process_line(line.trim(), &mut content, &mut reasoning);
        }
        (content, reasoning)
    }

    /// 处理最后一段没有换行结尾的输出。
    pub fn finish(&mut self) -> (String, String) {
        let mut content = String::new();
        let mut reasoning = String::new();
        let line = std::mem::take(&mut self.pending);
        if !line.trim().is_empty() {
            self.process_line(line.trim(), &mut content, &mut reasoning);
        }
        (content, reasoning)
    }

    fn process_line(&mut self, line: &str, content: &mut String, reasoning: &mut String) {
        if line.is_empty() {
            return;
        }
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            return;
        };
        let event_type = value.get("type").and_then(Value::as_str).unwrap_or("");
        if matches!(
            event_type,
            "agent_start" | "turn_start" | "message_start" | "message_update" | "tool_execution_start"
                | "tool_execution_end" | "auto_compaction_start" | "auto_compaction_end"
        ) {
            self.finished = false;
        }
        match event_type {
            "message_update" => {
                let Some(event) = value.get("assistantMessageEvent") else {
                    return;
                };
                let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
                let delta = event.get("delta").and_then(Value::as_str).unwrap_or("");
                match kind {
                    "text_delta" => {
                        // 上下文溢出压缩成功后继续输出，清掉中间错误
                        self.error = None;
                        content.push_str(delta);
                        self.completion.content.push_str(delta);
                    }
                    "thinking_delta" => {
                        self.error = None;
                        reasoning.push_str(delta);
                        self.completion.reasoning.push_str(delta);
                    }
                    _ => {}
                }
            }
            "tool_execution_start" => {
                let id = value.get("toolCallId").and_then(Value::as_str).unwrap_or("").to_owned();
                let name = value.get("toolName").and_then(Value::as_str).unwrap_or("").to_owned();
                self.tool_starts.insert(id.clone(), (name.clone(), Instant::now()));
                self.tool_updates.push(ToolUpdate { id, name, duration_ms: None, success: None });
            }
            "tool_execution_end" => {
                let id = value.get("toolCallId").and_then(Value::as_str).unwrap_or("").to_owned();
                let ended_name = value.get("toolName").and_then(Value::as_str).unwrap_or("").to_owned();
                let is_error = value.get("isError").and_then(Value::as_bool).unwrap_or(false);
                let (name, duration_ms) = match self.tool_starts.remove(&id) {
                    Some((started_name, started)) => {
                        let name = if ended_name.is_empty() { started_name } else { ended_name };
                        (name, Some(started.elapsed().as_millis() as u64))
                    }
                    None => (ended_name, None),
                };
                self.tool_updates.push(ToolUpdate { id, name, duration_ms, success: Some(!is_error) });
            }
            "auto_compaction_start" => {
                self.status = Some("上下文接近上限，正在自动压缩历史…".to_owned());
            }
            "auto_compaction_end" => {
                let aborted = value.get("aborted").and_then(Value::as_bool).unwrap_or(false);
                self.status = Some(if aborted {
                    "上下文压缩已中止，继续当前请求…".to_owned()
                } else {
                    "上下文已压缩，继续回答…".to_owned()
                });
            }
            "turn_end" => {
                let Some(message) = value.get("message") else {
                    return;
                };
                let stop_reason = message.get("stopReason").and_then(Value::as_str).unwrap_or("");
                if stop_reason == "error" || stop_reason == "aborted" {
                    let message = message
                        .get("errorMessage")
                        .and_then(Value::as_str)
                        .filter(|text| !text.trim().is_empty())
                        .unwrap_or("模型请求失败或已中止");
                    self.error = Some(message.to_owned());
                }
            }
            "agent_end" => {
                self.finished = true;
            }
            _ => {}
        }
    }
}
