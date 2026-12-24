//! 通过本机 `omp` 只读 Agent 解释代码。
//!
//! 供应商、模型与密钥都由系统 `omp` 配置管理；插件只读取模型目录、
//! 传入选中的代码和系统提示词，并解析 `--mode=json` 的流式事件。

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
pub const DEFAULT_SYSTEM_PROMPT: &str = "你是一个只读的代码解释助手，读取理解代码后给出专业冷静的解释";
/// 默认思考强度。
pub const DEFAULT_THINKING: &str = "high";
/// 单次 OMP 运行的最长时间。
const MAX_RUN_DURATION: Duration = Duration::from_secs(180);
/// 轮询子进程输出的间隔，顺便用来续期宿主后台任务。
const POLL_TIMEOUT_MS: u32 = 200;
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
        .map_err(map_process_error)?;
    if output.status != Some(0) {
        return Err(format!("omp models 退出码 {:?}：{}", output.status, summarize_text(&output.stderr)));
    }
    parse_models(&output.stdout)
}

fn map_process_error(error: Error) -> String {
    match error {
        Error::Denied(capability) => format!(
            "需要 process:omp 权限（当前未授予：{capability}）。请在 设置 › 插件 › AI 代码解释 中允许该权限。"
        ),
        Error::NotFound(message) => format!("找不到 omp 可执行文件（{message}）。请确认 omp 已安装并在 PATH 中。"),
        other => format!("调用 omp 失败：{other}"),
    }
}

/// 2.1 解析 `omp models --json` 输出。
pub fn parse_models(stdout: &str) -> Result<Vec<ModelOption>, String> {
    #[derive(Deserialize)]
    struct RawResponse {
        #[serde(default)]
        models: Vec<RawModel>,
    }
    #[derive(Deserialize)]
    struct RawModel {
        selector: String,
        #[serde(default)]
        name: Option<String>,
        provider: String,
        #[serde(default)]
        kind: Option<String>,
        #[serde(default)]
        thinking: Option<Vec<String>>,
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
            ModelOption { selector: model.selector, name, provider: model.provider, thinking }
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
    Selection { model, thinking, thinking_options }
}

/// 4.1 构造 OMP 命令：只读工具 + 系统提示词 + 模型/思考 + JSON 事件流。
pub fn build_command(
    model: &str,
    thinking: &str,
    system_prompt: &str,
    session_id: &str,
    prompt: &str,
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
         当前会话由用户在 OpenIDEA 编辑器中选中代码后交互式发起，只用于只读的代码解释与问答。\n\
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
    mut on_delta: impl FnMut(&str, &str) -> bool,
) -> Result<Completion, AgentError> {
    let command = build_command(model, thinking, system_prompt, session_id, prompt);
    let child = host::start(&command, Some(project)).map_err(map_start_error)?;
    // omp 在 stdin 是管道时会等待 EOF 才处理 -p；立即关闭 stdin，避免一直卡在生成中
    let _ = child.close_stdin();
    let started = Instant::now();
    let mut stream = OmpStream::new();
    let mut stderr = String::new();
    let mut exit_status: Option<i32> = None;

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
        if !content_delta.is_empty() || !reasoning_delta.is_empty() {
            if !on_delta(&content_delta, &reasoning_delta) {
                let _ = child.kill();
                return Err(AgentError::Cancelled);
            }
        } else if !on_delta("", "") {
            let _ = child.kill();
            return Err(AgentError::Cancelled);
        }

        // 5.3 进程退出后处理尾部残行并结束
        if let Some(status) = chunk.status {
            exit_status = Some(status);
            let (tail_content, tail_reasoning) = stream.finish();
            if !tail_content.is_empty() || !tail_reasoning.is_empty() {
                if !on_delta(&tail_content, &tail_reasoning) {
                    return Err(AgentError::Cancelled);
                }
            }
            break;
        }
        if stream.finished {
            let _ = child.kill();
            break;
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

fn map_start_error(error: Error) -> AgentError {
    match error {
        Error::Denied(capability) => AgentError::Failed(format!(
            "调用本机 OMP 只读 Agent 需要 process:omp 权限（当前未授予：{capability}）。\
             请到 设置 › 插件 › AI 代码解释 的权限里允许 process:omp。"
        )),
        Error::NotFound(message) => AgentError::Failed(format!(
            "找不到 omp 可执行文件（{message}）。请确认 omp 已安装并在 PATH 中，\
             或在 设置 › 插件 › AI 代码解释 的权限里为 process:omp 指定可执行文件。"
        )),
        other => AgentError::Failed(format!("启动 omp 失败：{other}")),
    }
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

/// `omp --mode=json` 的事件流解析器。
#[derive(Default)]
pub struct OmpStream {
    pending: String,
    pub completion: Completion,
    pub error: Option<String>,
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
        match value.get("type").and_then(Value::as_str).unwrap_or("") {
            "message_update" => {
                let Some(event) = value.get("assistantMessageEvent") else {
                    return;
                };
                let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
                let delta = event.get("delta").and_then(Value::as_str).unwrap_or("");
                match kind {
                    "text_delta" => {
                        content.push_str(delta);
                        self.completion.content.push_str(delta);
                    }
                    "thinking_delta" => {
                        reasoning.push_str(delta);
                        self.completion.reasoning.push_str(delta);
                    }
                    _ => {}
                }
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
