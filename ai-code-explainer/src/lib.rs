//! AI 代码解释插件：右键选中的代码，通过本机 OMP 只读 Agent 在右侧工具窗口流式展示解释。

mod history;
mod omp;
mod prefs;

use openidea_plugin::host::fs;
use openidea_plugin::views::{View, ViewEvent, Viewport, Views};
use openidea_plugin::{
    Context, Document, Error, Event, EventKind, Invocation, LogLevel, NotificationLevel, Plugin, Range, host,
    register_plugin,
};
use serde::{Deserialize, Serialize};

use crate::omp::{AgentError, Completion, DEFAULT_SYSTEM_PROMPT, DEFAULT_THINKING, ModelOption, ToolUpdate};

/// 与 `plugin.toml` 中 `[[contributes.views]]` 的 id 一致。
const VIEW_ID: &str = "explainer";
/// OMP 覆盖配置文件名，写在插件数据目录。
const OMP_OVERLAY_FILE: &str = "omp-config.yml";
/// 输入框引用的代码预览字符数。
const SELECTION_PREVIEW_CHARS: usize = 8;
/// 输入框为空但引用了代码时的默认问题。
const DEFAULT_REFERENCE_QUESTION: &str = "请解释这段代码";

/// 一轮回答中一次工具调用的简略记录。
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ToolUsage {
    /// 工具调用 ID，用于把开始与结束事件合并到同一条记录。
    #[serde(default)]
    pub id: String,
    /// 工具名称（read / grep / glob）。
    #[serde(default)]
    pub name: String,
    /// 耗时毫秒；尚未结束时为 `None`。
    #[serde(default)]
    pub duration_ms: Option<u64>,
    /// 是否成功；执行中为 `None`。
    #[serde(default)]
    pub success: Option<bool>,
}

/// 一次追问或一次初始解释。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Turn {
    /// 追问内容；初始解释为 `None`。
    pub question: Option<String>,
    /// 模型的正式回答。
    pub answer: String,
    /// 模型的思考过程（部分模型返回）。
    pub reasoning: String,
    /// 本轮使用的工具及耗时、结果。
    #[serde(default)]
    pub tools: Vec<ToolUsage>,
}

impl Turn {
    fn new(question: Option<String>) -> Self {
        Self { question, answer: String::new(), reasoning: String::new(), tools: Vec::new() }
    }
}

/// 当前解释会话的状态。
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ThreadStatus {
    Pending,
    Streaming,
    Done,
    Error,
    Cancelled,
}

/// 一次代码解释会话：选中的代码和对话轮次。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Thread {
    pub id: u64,
    pub path: String,
    pub language: String,
    /// 1 起始的起始行。
    pub start_line: u32,
    /// 1 起始的结束行。
    pub end_line: u32,
    /// 选中的代码（超长时已截断）。
    pub code: String,
    pub truncated: bool,
    pub status: ThreadStatus,
    pub error: Option<String>,
    pub turns: Vec<Turn>,
    /// OMP 会话 ID（追问时复用同一会话），不序列化给页面。
    #[serde(skip)]
    pub omp_session_id: String,
    /// 对应的历史会话 id；`None` 表示尚未写入历史。
    #[serde(skip)]
    pub history_id: Option<u64>,
    /// 历史会话创建时间（毫秒），不序列化给页面。
    #[serde(skip)]
    pub created_at: u64,
    /// 本次解释使用的模型与思考强度，用于写入历史。
    #[serde(skip)]
    pub model: String,
    #[serde(skip)]
    pub thinking: String,
}

/// 从编辑器选区提取出的代码和行号。
struct CapturedSelection {
    code: String,
    start_line: u32,
    end_line: u32,
    truncated: bool,
}

/// 输入框里引用的当前编辑器选区。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SelectionRef {
    pub path: String,
    pub language: String,
    pub start_line: u32,
    pub end_line: u32,
    pub code: String,
    /// 选中代码前 8 个字符，供输入框展示。
    pub preview: String,
    /// 选区签名，用于去重和取消引用。
    pub key: String,
    pub truncated: bool,
}

/// 已收到的部分流式内容。
#[derive(Default)]
struct Partial {
    content: String,
    reasoning: String,
}

impl Partial {
    fn new(content: &str, reasoning: &str) -> Self {
        Self { content: content.to_owned(), reasoning: reasoning.to_owned() }
    }
}

/// 插件主体。
#[derive(Default)]
pub struct Explainer {
    next_id: u64,
    thread: Option<Thread>,
    catalog: Option<omp::Catalog>,
    /// 最近一次读取 OMP 模型目录失败的原因，用于页面持久展示。
    catalog_error: Option<String>,
    /// 已订阅编辑器事件。
    subscribed: bool,
    /// 当前输入框引用的选区。
    live_selection: Option<SelectionRef>,
    /// 用户点 × 删除过的选区签名，选区变化后重置。
    dismissed_selection: Option<String>,
    /// 上次处理过的路径、文档版本与选区签名（含空选区），用于去重。
    last_selection_signature: Option<String>,
    /// 页面当前是否显示着引用。
    web_selection_shown: bool,
    /// 本轮追问已拼好引用上下文的提示词。
    pending_prompt: Option<String>,
}

impl Plugin for Explainer {
    fn activate(&mut self, _ctx: &Context) -> Result<(), Error> {
        self.subscribe_editor_events();
        Ok(())
    }

    fn run_command(&mut self, id: &str, ctx: &Invocation, _arg: Option<&str>) -> Result<Option<String>, Error> {
        match id {
            "explain" => {
                self.start_explanation(ctx)?;
                Ok(None)
            }
            _ => Err(Error::NotFound(format!("command {id}"))),
        }
    }

    fn handle_events(&mut self, events: &[Event], ctx: &Invocation) {
        let selection_changed = events.iter().any(|event| {
            matches!(event, Event::EditorFocused(_))
                || matches!(event, Event::Other { kind, .. } if kind == "caret-moved")
        });
        if selection_changed {
            self.refresh_live_selection(ctx);
        }
    }
}

impl Views for Explainer {
    fn render(&mut self, view: &str, _viewport: Option<Viewport>, _ctx: &Invocation) -> Result<View, Error> {
        if view != VIEW_ID {
            return Err(Error::NotFound(view.into()));
        }
        // 面板由 web/index.html 绘制，声明式主体只占位。
        Ok(View::message(""))
    }

    fn handle(&mut self, view: &str, event: ViewEvent, ctx: &Invocation) -> Result<(), Error> {
        if view != VIEW_ID {
            return Err(Error::NotFound(view.into()));
        }
        let ViewEvent::Message(text) = event else {
            return Ok(());
        };
        let Ok(message) = serde_json::from_str::<serde_json::Value>(&text) else {
            return Ok(());
        };
        let operation = message.get("op").and_then(|value| value.as_str()).unwrap_or("");
        match operation {
            "ready" => {
                self.subscribe_editor_events();
                // 1.1 先推快照与历史，页面先可用，避免读取 OMP 模型目录慢或失败时界面空白
                self.post_snapshot();
                self.post_history(ctx);
                // 1.2 再读取模型目录；加载期间显示遮罩，失败用持久错误条展示
                let loading_catalog = self.catalog.is_none();
                if loading_catalog {
                    self.post_loading(true, "正在加载 OMP…");
                }
                if let Err(message) = self.ensure_catalog(ctx) {
                    host::log(LogLevel::Warn, &format!("AI 代码解释：读取 OMP 模型列表失败：{message}"));
                }
                if loading_catalog {
                    self.post_loading(false, "");
                }
                self.post_models();
                self.post_preferences();
                self.post_catalog_error();
                // 1.3 页面重新加载后强制重推一次当前选区
                self.last_selection_signature = None;
                self.web_selection_shown = false;
                self.refresh_live_selection(ctx);
            }
            "refresh-catalog" => {
                // 1.1 页面在告警期轮询：重新探测 OMP，恢复后清除告警并补齐模型
                if self.catalog.is_some() && self.catalog_error.is_none() {
                    self.post_catalog_error();
                    return Ok(());
                }
                if self.catalog.is_some() {
                    // 1.1.1 目录缓存可能来自旧的权限配置，丢弃后重新探测
                    self.catalog = None;
                }
                if let Err(message) = self.ensure_catalog(ctx) {
                    host::log(LogLevel::Warn, &format!("AI 代码解释：重新读取 OMP 模型列表失败：{message}"));
                    self.post_catalog_error();
                    return Ok(());
                }
                self.post_models();
                self.post_preferences();
                self.post_catalog_error();
                // 1.2 可执行文件恢复后，把上次因 OMP 不可用中断的会话复位为待处理，页面会自动重新请求
                let unavailable_error = self.thread.as_ref().is_some_and(|thread| {
                    thread.status == ThreadStatus::Error
                        && thread.error.as_deref().is_some_and(omp::is_unavailable)
                });
                if unavailable_error && self.prepare_retry() {
                    self.post_snapshot();
                    return Ok(());
                }
                // 1.3 同步页面状态（例如权限变更使插件实例重启后，页面仍保留旧快照）
                let busy = self
                    .thread
                    .as_ref()
                    .is_some_and(|thread| matches!(thread.status, ThreadStatus::Streaming | ThreadStatus::Pending));
                if !busy {
                    self.post_snapshot();
                }
                self.post_history(ctx);
                return Ok(());
            }
            "probe-omp" => self.probe_omp(ctx),
            "explain" => {
                let request_id = message.get("requestId").and_then(|value| value.as_u64());
                let should_run = matches!(
                    (self.thread.as_ref(), request_id),
                    (Some(thread), Some(request_id)) if thread.id == request_id && thread.status == ThreadStatus::Pending
                );
                if should_run {
                    self.run_stream(ctx)?;
                } else {
                    self.post_snapshot();
                }
            }
            "retry" => self.retry(ctx)?,
            "ask" => {
                let question = message
                    .get("question")
                    .and_then(|value| value.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                let reference = self.live_selection.clone();
                // 1.1 空问题但有引用代码时用默认追问；两者都没有则忽略
                if !question.is_empty() || reference.is_some() {
                    let question = if question.is_empty() { DEFAULT_REFERENCE_QUESTION.to_owned() } else { question };
                    self.ask(question, reference, ctx)?;
                }
            }
            "dismiss-selection" => {
                self.dismiss_selection(message.get("key").and_then(|value| value.as_str()));
            }
            "copy" => {
                let text = message.get("text").and_then(|value| value.as_str()).unwrap_or("");
                if let Err(error) = host::copy_to_clipboard(text) {
                    self.post_toast(format!("复制失败：{error}"));
                }
            }
            "open-settings" => {
                // 1.1 所有「打开设置」入口都对应 OMP 权限/可执行文件问题：
                //     直接定位到设置 › 插件 › 已安装 › AI 代码解释 的权限区
                if let Err(error) = host::open_permissions() {
                    host::log(LogLevel::Warn, &format!("AI 代码解释：打开插件权限页失败：{error}"));
                    host::notify(
                        NotificationLevel::Info,
                        "AI 代码解释",
                        "请到 设置 › 插件 › 已安装 › AI 代码解释 的权限里调整 process:omp 可执行文件",
                    );
                }
            }
            "clear" => {
                self.thread = None;
                self.post_snapshot();
            }
            "history" => self.post_history(ctx),
            "open-history" => {
                if let Some(id) = message.get("id").and_then(|value| value.as_u64()) {
                    self.open_history(id, ctx)?;
                }
            }
            "set-model" => {
                let model = message.get("model").and_then(|value| value.as_str()).unwrap_or("");
                self.set_model(model, ctx);
            }
            "set-thinking" => {
                let thinking = message.get("thinking").and_then(|value| value.as_str()).unwrap_or("");
                self.set_thinking(thinking, ctx);
            }
            _ => {}
        }
        Ok(())
    }
}

impl Explainer {
    /// 1.1 读取选区并创建新的解释会话，然后展示右侧面板
    fn start_explanation(&mut self, ctx: &Invocation) -> Result<(), Error> {
        let editor = ctx.editor().ok_or_else(|| Error::Failed("当前没有打开的编辑器，请先打开文件并选中代码".into()))?;
        let document = editor.document()?;
        let selections = editor.selections()?;
        let limit = self.code_char_limit();
        let captured = capture_selection(&document, &selections, limit)?;

        // 1.2 创建会话并生成 OMP 会话 ID
        self.next_id += 1;
        let id = self.next_id;
        let path = editor.path();
        let language = editor.language();
        let omp_session_id = make_session_id(id, &path);
        self.thread = Some(Thread {
            id,
            path,
            language,
            start_line: captured.start_line,
            end_line: captured.end_line,
            code: captured.code,
            truncated: captured.truncated,
            status: ThreadStatus::Pending,
            error: None,
            turns: vec![Turn::new(None)],
            omp_session_id,
            history_id: None,
            created_at: 0,
            model: String::new(),
            thinking: String::new(),
        });

        // 1.3 打开右侧工具窗口并推送会话快照
        if let Err(error) = host::reveal_view(VIEW_ID) {
            host::log(LogLevel::Warn, &format!("AI 代码解释：打开侧边栏失败：{error}"));
        }
        self.post_snapshot();
        Ok(())
    }

    /// 2.1 重新生成：解释代码的会话重发代码，直接提问的会话重答最后一条问题
    fn retry(&mut self, ctx: &Invocation) -> Result<(), Error> {
        if self.prepare_retry() {
            self.run_stream(ctx)?;
        }
        Ok(())
    }

    /// 2.1.1 把当前会话复位为待处理并准备提示词；返回是否可以重新运行
    fn prepare_retry(&mut self) -> bool {
        let Some(thread) = self.thread.as_ref() else {
            self.post_toast("没有可重新生成的内容");
            return false;
        };
        if matches!(thread.status, ThreadStatus::Streaming | ThreadStatus::Pending) {
            self.post_toast("正在生成中，请稍候");
            return false;
        }

        // 1.1 直接提问创建的会话：重答最后一条问题，保留已有轮次
        if thread.turns.first().is_some_and(|turn| turn.question.is_some()) {
            let Some(last_index) = thread.turns.iter().rposition(|turn| turn.question.is_some()) else {
                self.post_toast("没有可重新回答的问题");
                return false;
            };
            let question = thread.turns[last_index].question.clone().unwrap_or_default();
            let reference = if last_index == 0 { thread_reference(thread) } else { None };
            let id = thread.id;
            let Some(thread) = self.thread.as_mut() else {
                return false;
            };
            thread.error = None;
            thread.status = ThreadStatus::Pending;
            if let Some(turn) = thread.turns.get_mut(last_index) {
                turn.answer.clear();
                turn.reasoning.clear();
            }
            // 1.1.1 首轮提问重答时换新 OMP 会话，后续追问沿用原会话保留上下文
            if last_index == 0 {
                thread.omp_session_id = make_session_id(id, &thread.path);
            }
            self.pending_prompt = Some(question_prompt(&question, reference.as_ref()));
            return true;
        }

        // 2.1 重新解释当前选中的代码，清空追问历史并复用当前历史条目
        let Some(thread) = self.thread.as_mut() else {
            return false;
        };
        thread.error = None;
        thread.status = ThreadStatus::Pending;
        thread.turns = vec![Turn::new(None)];
        thread.omp_session_id = make_session_id(thread.id, &thread.path);
        self.pending_prompt = None;
        true
    }

    /// 2.2 在已有会话上追加一条追问；没有会话时按提问新建；引用当前选区时把代码一并带给模型
    fn ask(&mut self, question: String, reference: Option<SelectionRef>, ctx: &Invocation) -> Result<(), Error> {
        if self.thread.is_none() {
            return self.start_question_thread(question, reference, ctx);
        }
        let Some(thread) = self.thread.as_ref() else {
            return Ok(());
        };
        match thread.status {
            ThreadStatus::Done => {}
            ThreadStatus::Streaming | ThreadStatus::Pending => {
                self.post_toast("正在生成中，请稍候");
                return Ok(());
            }
            ThreadStatus::Error | ThreadStatus::Cancelled => {
                self.post_toast("上一轮没有成功，请先重新生成");
                return Ok(());
            }
        }
        let Some(thread) = self.thread.as_mut() else {
            return Ok(());
        };
        thread.status = ThreadStatus::Pending;
        thread.error = None;
        self.pending_prompt = Some(question_prompt(&question, reference.as_ref()));
        thread.turns.push(Turn::new(Some(question)));
        self.run_stream(ctx)
    }

    /// 2.2.1 没有会话时直接提问：有引用选区就带上代码上下文，否则创建通用问答
    fn start_question_thread(
        &mut self,
        question: String,
        reference: Option<SelectionRef>,
        ctx: &Invocation,
    ) -> Result<(), Error> {
        // 1.1 根据引用选区准备线程上下文
        self.next_id += 1;
        let id = self.next_id;
        let path = reference.as_ref().map(|item| item.path.clone()).unwrap_or_default();
        let omp_session_id = make_session_id(id, &path);
        let (language, start_line, end_line, code, truncated) = match reference.as_ref() {
            Some(item) => (item.language.clone(), item.start_line, item.end_line, item.code.clone(), item.truncated),
            None => (String::new(), 0, 0, String::new(), false),
        };
        self.pending_prompt = Some(question_prompt(&question, reference.as_ref()));
        self.thread = Some(Thread {
            id,
            path,
            language,
            start_line,
            end_line,
            code,
            truncated,
            status: ThreadStatus::Pending,
            error: None,
            turns: vec![Turn::new(Some(question))],
            omp_session_id,
            history_id: None,
            created_at: 0,
            model: String::new(),
            thinking: String::new(),
        });
        // 1.2 run_stream 会先切到 streaming 再推送快照，页面不会把它当成待解释会话
        self.run_stream(ctx)
    }

    /// 2.3 打开一条历史会话
    fn open_history(&mut self, history_id: u64, ctx: &Invocation) -> Result<(), Error> {
        let Some(root) = project_root(ctx) else {
            self.post_toast("当前窗口没有打开项目");
            return Ok(());
        };
        let Some(entry) = history::find(&root, history_id) else {
            self.post_toast("历史会话不存在");
            return Ok(());
        };
        self.next_id += 1;
        let id = self.next_id;
        let fallback_session_id = make_session_id(id, &entry.path);
        self.thread = Some(history::thread_from_entry(id, entry, fallback_session_id));
        self.post_snapshot();
        Ok(())
    }

    /// 2.4 切换模型后保存偏好，并把思考强度重置为该模型的默认 high
    fn set_model(&mut self, model: &str, ctx: &Invocation) {
        if let Err(message) = self.ensure_catalog(ctx) {
            self.post_toast(format!("读取 OMP 模型列表失败：{message}"));
            self.post_preferences();
            self.post_catalog_error();
            return;
        }
        self.post_catalog_error();
        let catalog = self.catalog.clone().unwrap_or_default();
        let model = model.trim();
        if !model.is_empty() && !catalog.models.iter().any(|option| option.selector == model) {
            self.post_toast("模型不在 OMP 模型列表中");
            return;
        }
        let mut preferences = prefs::load();
        preferences.model = model.to_owned();
        let selection = omp::resolve_selection(&catalog, &preferences.model, DEFAULT_THINKING);
        preferences.thinking = default_thinking_for(&selection.thinking_options);
        if let Err(error) = prefs::save(&preferences) {
            self.post_toast(format!("保存偏好失败：{error}"));
        }
        self.post_preferences();
    }

    /// 2.5 保存思考强度偏好；只接受当前模型支持的档位
    fn set_thinking(&mut self, thinking: &str, _ctx: &Invocation) {
        let catalog = self.catalog.clone().unwrap_or_default();
        let mut preferences = prefs::load();
        let selection = omp::resolve_selection(&catalog, &preferences.model, &preferences.thinking);
        let thinking = thinking.trim();
        if !selection.thinking_options.iter().any(|level| level == thinking) {
            self.post_preferences();
            return;
        }
        preferences.thinking = thinking.to_owned();
        if let Err(error) = prefs::save(&preferences) {
            self.post_toast(format!("保存偏好失败：{error}"));
        }
        self.post_preferences();
    }

    /// 2.6 订阅光标与焦点事件，用于实时引用编辑器选区
    fn subscribe_editor_events(&mut self) {
        if self.subscribed {
            return;
        }
        let mut complete = true;
        for kind in [EventKind::CaretMoved, EventKind::EditorFocused] {
            if let Err(error) = host::subscribe(kind) {
                complete = false;
                host::log(
                    LogLevel::Warn,
                    &format!("AI 代码解释：订阅 {} 事件失败（需要 events 权限）：{error}", kind.name()),
                );
            }
        }
        self.subscribed = complete;
    }

    /// 2.7 按当前模型的上下文窗口计算代码字符上限
    fn code_char_limit(&self) -> usize {
        let catalog = self.catalog.clone().unwrap_or_default();
        let preferences = prefs::load();
        let selection = omp::resolve_selection(&catalog, &preferences.model, &preferences.thinking);
        omp::code_char_limit(selection.context_window)
    }

    /// 2.8 写入本次运行的 OMP 压缩覆盖配置，失败时返回 None 并记日志
    fn write_omp_overlay(&self, context_window: u64) -> Option<String> {
        let dir = match fs::plugin_dir() {
            Ok(dir) => dir,
            Err(error) => {
                host::log(LogLevel::Warn, &format!("AI 代码解释：无法定位插件目录：{error}"));
                return None;
            }
        };
        let separator = if dir.contains('\\') { '\\' } else { '/' };
        let path = format!("{}{}{}", dir.trim_end_matches(['/', '\\']), separator, OMP_OVERLAY_FILE);
        let text = omp::compaction_overlay(context_window);
        match fs::write_file(&path, &text) {
            Ok(()) => Some(path),
            Err(error) => {
                host::log(LogLevel::Warn, &format!("AI 代码解释：写入 OMP 压缩配置失败：{error}"));
                None
            }
        }
    }

    /// 2.9 读取当前编辑器的选区并推给侧边栏输入框
    fn refresh_live_selection(&mut self, ctx: &Invocation) {
        let Some(editor) = ctx.editor() else {
            self.clear_live_selection();
            return;
        };
        let Ok(selections) = editor.selections() else {
            return;
        };
        let Ok(document) = editor.document() else {
            return;
        };
        let path = editor.path();
        // 1.1 签名带上文档版本：选中范围内文本被改（如撤销/格式化）但光标不动时也要重新引用
        let signature = selection_signature(&path, document.version, &selections);
        if self.last_selection_signature.as_deref() == Some(signature.as_str()) {
            return;
        }
        self.last_selection_signature = Some(signature);
        let limit = self.code_char_limit();
        let reference = capture_reference(&path, &editor.language(), &document, &selections, limit);
        let Some(reference) = reference else {
            self.live_selection = None;
            self.dismissed_selection = None;
            self.post_selection(None);
            return;
        };
        if self.dismissed_selection.as_deref() == Some(reference.key.as_str()) {
            self.live_selection = None;
            return;
        }
        self.dismissed_selection = None;
        self.live_selection = Some(reference.clone());
        self.post_selection(Some(&reference));
    }

    /// 2.10 选区清空时同步清空输入框引用
    fn clear_live_selection(&mut self) {
        self.live_selection = None;
        self.dismissed_selection = None;
        self.last_selection_signature = None;
        self.post_selection(None);
    }

    /// 2.11 用户点 × 删除引用：记下该选区签名，选区不变时不再显示
    fn dismiss_selection(&mut self, key: Option<&str>) {
        let key = self
            .live_selection
            .take()
            .map(|reference| reference.key)
            .or_else(|| key.map(str::to_owned));
        self.dismissed_selection = key;
        self.web_selection_shown = false;
    }

    /// 2.12 把当前选区推给页面；同一状态不重复推送
    fn post_selection(&mut self, selection: Option<&SelectionRef>) {
        let shown = selection.is_some();
        if !shown && !self.web_selection_shown {
            return;
        }
        let message = serde_json::json!({ "type": "selection", "selection": selection });
        if let Err(error) = host::post_view_message(VIEW_ID, &message.to_string()) {
            host::log(LogLevel::Debug, &format!("AI 代码解释：推送选区失败：{error}"));
        }
        self.web_selection_shown = shown;
    }

    /// 2.13 探测宿主批准的 omp 是否可用并推送版本，供设置弹层检测与校验执行文件
    fn probe_omp(&mut self, ctx: &Invocation) {
        let result = omp::probe_version(ctx.project().as_ref());
        let message = match result {
            Ok(version) => serde_json::json!({ "type": "ompProbe", "ok": true, "version": version }),
            Err(error) => {
                host::log(LogLevel::Warn, &format!("AI 代码解释：检测 omp 失败：{error}"));
                serde_json::json!({ "type": "ompProbe", "ok": false, "error": error })
            }
        };
        if let Err(error) = host::post_view_message(VIEW_ID, &message.to_string()) {
            host::log(LogLevel::Debug, &format!("AI 代码解释：推送 omp 检测结果失败：{error}"));
        }
    }

    /// 3.1 调用 OMP 只读 Agent 并把增量推给页面
    fn run_stream(&mut self, ctx: &Invocation) -> Result<(), Error> {
        let Some((thread_id, turn_index)) =
            self.thread.as_ref().map(|thread| (thread.id, thread.turns.len().saturating_sub(1)))
        else {
            return Ok(());
        };
        let Some(project) = ctx.project() else {
            self.set_thread_error("OMP 需要在已打开的项目窗口中使用，请打开项目后重试。");
            self.post_snapshot();
            return Ok(());
        };

        // 3.2 解析模型与思考强度；授权或可执行文件不可用时立即报错，避免启动进程时页面无反馈
        let loading_catalog = self.catalog.is_none()
            && !self.catalog_error.as_deref().is_some_and(omp::is_unavailable);
        if loading_catalog {
            self.post_loading(true, "正在加载 OMP…");
        }
        let catalog_result = self.ensure_catalog(ctx);
        if loading_catalog {
            self.post_loading(false, "");
        }
        if let Err(message) = catalog_result {
            host::log(LogLevel::Warn, &format!("AI 代码解释：读取模型列表失败：{message}"));
            if omp::is_unavailable(&message) {
                self.finish_failure(thread_id, ThreadStatus::Error, &message, Partial::default(), Vec::new());
                self.post_catalog_error();
                self.post_history(ctx);
                self.post_snapshot();
                return Ok(());
            }
        }
        self.post_catalog_error();
        let preferences = prefs::load();
        let catalog = self.catalog.clone().unwrap_or_default();
        let selection = omp::resolve_selection(&catalog, &preferences.model, &preferences.thinking);
        let system_prompt = current_system_prompt();

        // 3.3 首轮解释按实际模型的上下文窗口重新截断代码，避免超出窗口
        let code_limit = omp::code_char_limit(selection.context_window);
        if let Some(thread) = self.thread.as_mut() {
            let initial_turn = thread.turns.len() == 1 && thread.turns[0].question.is_none();
            if initial_turn && thread.code.chars().count() > code_limit {
                let (code, truncated) = truncate_code(&thread.code, code_limit);
                thread.code = code;
                thread.truncated = thread.truncated || truncated;
            }
        }
        let pending_prompt = self.pending_prompt.take();
        let Some((session_id, prompt)) = self.thread.as_ref().map(|thread| {
            let prompt = match pending_prompt {
                Some(prompt) => prompt,
                None => match thread.turns.last().and_then(|turn| turn.question.as_ref()) {
                    Some(question) => question.clone(),
                    None => initial_prompt(thread),
                },
            };
            (thread.omp_session_id.clone(), prompt)
        }) else {
            return Ok(());
        };
        let overlay_path = self.write_omp_overlay(selection.context_window);

        // 3.4 标记正在生成并记录本次模型选择
        if let Some(thread) = self.thread.as_mut() {
            thread.status = ThreadStatus::Streaming;
            thread.error = None;
            thread.model = selection.model.clone();
            thread.thinking = selection.thinking.clone();
        }
        self.post_snapshot();

        // 3.5 开启后台任务，流式拉取回答
        let task = host::begin_task("OMP 正在解释代码", true);
        let mut content = String::new();
        let mut reasoning = String::new();
        let mut tool_usages: Vec<ToolUsage> = Vec::new();
        let mut push_delta =
            |content_delta: &str, reasoning_delta: &str, tool_updates: &[ToolUpdate], notice: Option<&str>| {
                if let Some(notice) = notice {
                    let toast = serde_json::json!({ "type": "toast", "message": notice });
                    let _ = host::post_view_message(VIEW_ID, &toast.to_string());
                }
                // 1.1 把工具开始/结束合并为同一调用记录
                let mut changed_tools: Vec<ToolUsage> = Vec::new();
                for update in tool_updates {
                    let index = tool_usages.iter().position(|tool| tool.id == update.id);
                    let tool = match index {
                        Some(index) => {
                            let tool = &mut tool_usages[index];
                            if !update.name.is_empty() {
                                tool.name = update.name.clone();
                            }
                            tool.duration_ms = update.duration_ms;
                            tool.success = update.success;
                            tool.clone()
                        }
                        None => {
                            let tool = ToolUsage {
                                id: update.id.clone(),
                                name: update.name.clone(),
                                duration_ms: update.duration_ms,
                                success: update.success,
                            };
                            tool_usages.push(tool.clone());
                            tool
                        }
                    };
                    changed_tools.push(tool);
                }
                if !content_delta.is_empty() || !reasoning_delta.is_empty() || !changed_tools.is_empty() {
                    content.push_str(content_delta);
                    reasoning.push_str(reasoning_delta);
                    let delta = serde_json::json!({
                        "type": "delta",
                        "requestId": thread_id,
                        "turnIndex": turn_index,
                        "content": content_delta,
                        "reasoning": reasoning_delta,
                        "tools": changed_tools,
                    });
                    let _ = host::post_view_message(VIEW_ID, &delta.to_string());
                }
                task.report(0, None, Some("OMP 正在阅读并解释代码…"));
                !task.is_cancelled()
            };
        let result = omp::run_chat(
            &project,
            &selection.model,
            &selection.thinking,
            &system_prompt,
            &session_id,
            &prompt,
            overlay_path.as_deref(),
            &mut push_delta,
        );
        drop(push_delta);
        drop(task);

        // 1.2 进程提前结束时，没有收到结束事件的工具按失败展示
        for tool in tool_usages.iter_mut() {
            if tool.success.is_none() {
                tool.success = Some(false);
            }
        }

        // 3.5 写回本轮结果
        match result {
            Ok(completion) => self.finish_success(ctx, thread_id, completion, tool_usages),
            Err(AgentError::Cancelled) => {
                let partial = Partial::new(&content, &reasoning);
                self.finish_failure(thread_id, ThreadStatus::Cancelled, "已取消本次解释。", partial, tool_usages);
            }
            Err(AgentError::Failed(message)) => {
                host::log(LogLevel::Warn, &format!("AI 代码解释：OMP 请求失败：{message}"));
                // 1.1 授权或可执行文件在会话中途失效（如清空可执行文件）：丢弃过期模型缓存，同步持久告警
                if omp::is_unavailable(&message) {
                    self.catalog = None;
                    self.catalog_error = Some(message.clone());
                }
                let partial = Partial::new(&content, &reasoning);
                self.finish_failure(thread_id, ThreadStatus::Error, &message, partial, tool_usages);
            }
        }
        self.post_catalog_error();
        self.post_history(ctx);
        self.post_snapshot();
        Ok(())
    }

    /// 3.6 成功结束：记录回答并写入按项目隔离的历史会话
    fn finish_success(&mut self, ctx: &Invocation, thread_id: u64, completion: Completion, tools: Vec<ToolUsage>) {
        let has_answer = !completion.content.trim().is_empty() || !completion.reasoning.trim().is_empty();
        if !has_answer {
            self.finish_failure(
                thread_id,
                ThreadStatus::Error,
                "模型没有返回内容，请重试或更换模型。",
                Partial::default(),
                tools,
            );
            return;
        }
        // 1.1 模型只返回思考过程时把它作为回答展示，并清空折叠区避免重复显示
        let (display_answer, reasoning) = if completion.content.trim().is_empty() {
            (completion.reasoning.clone(), String::new())
        } else {
            (completion.content.clone(), completion.reasoning.clone())
        };
        let root = project_root(ctx);
        let Some(thread) = self.thread.as_mut() else { return };
        if thread.id != thread_id {
            return;
        }
        if let Some(turn) = thread.turns.last_mut() {
            turn.answer = display_answer;
            turn.reasoning = reasoning;
            turn.tools = tools;
        }
        thread.status = ThreadStatus::Done;
        thread.error = None;
        if let Some(root) = root {
            let entry = history::entry_from_thread(thread);
            match history::upsert(&root, entry) {
                Ok((id, _)) => {
                    thread.history_id = Some(id);
                    if thread.created_at == 0 {
                        thread.created_at = history::now_millis();
                    }
                }
                Err(error) => host::log(LogLevel::Warn, &format!("AI 代码解释：保存历史失败：{error}")),
            }
        }
    }

    /// 3.7 失败或取消结束：保留已收到的部分内容和工具记录并记录原因
    fn finish_failure(
        &mut self,
        thread_id: u64,
        status: ThreadStatus,
        message: &str,
        partial: Partial,
        tools: Vec<ToolUsage>,
    ) {
        let Some(thread) = self.thread.as_mut() else { return };
        if thread.id != thread_id {
            return;
        }
        if let Some(turn) = thread.turns.last_mut() {
            turn.answer = partial.content;
            turn.reasoning = partial.reasoning;
            turn.tools = tools;
        }
        thread.status = status;
        thread.error = Some(message.to_owned());
    }

    /// 3.8 预检失败：记录错误
    fn set_thread_error(&mut self, message: &str) {
        let Some(thread) = self.thread.as_mut() else { return };
        thread.status = ThreadStatus::Error;
        thread.error = Some(message.to_owned());
    }

    /// 4.1 加载并缓存 OMP 模型目录
    fn ensure_catalog(&mut self, ctx: &Invocation) -> Result<(), String> {
        if self.catalog.is_some() {
            self.catalog_error = None;
            return Ok(());
        }
        let Some(project) = ctx.project() else {
            return Err("当前窗口没有打开项目".into());
        };
        let task = host::begin_task("读取 OMP 模型列表", false);
        let result = omp::fetch_catalog(&project);
        drop(task);
        match result {
            Ok(catalog) => {
                self.catalog = Some(catalog);
                self.catalog_error = None;
                Ok(())
            }
            Err(message) => {
                host::log(LogLevel::Warn, &format!("AI 代码解释：{message}"));
                self.catalog_error = Some(message.clone());
                Err(message)
            }
        }
    }

    /// 4.6.1 把模型目录读取失败（如 process:omp 可执行文件为空）的持久错误推给页面
    fn post_catalog_error(&self) {
        let message = serde_json::json!({ "type": "catalogError", "message": self.catalog_error });
        let _ = host::post_view_message(VIEW_ID, &message.to_string());
    }

    /// 4.6.2 通知页面显示/隐藏加载遮罩（首次读取 OMP 模型目录较慢）
    fn post_loading(&self, loading: bool, label: &str) {
        let message = serde_json::json!({ "type": "loading", "loading": loading, "label": label });
        let _ = host::post_view_message(VIEW_ID, &message.to_string());
    }

    /// 4.2 推送完整模型列表给下拉框
    fn post_models(&self) {
        let models: &[ModelOption] = self.catalog.as_ref().map(|catalog| catalog.models.as_slice()).unwrap_or(&[]);
        let message = serde_json::json!({ "type": "models", "models": models });
        let _ = host::post_view_message(VIEW_ID, &message.to_string());
    }

    /// 4.3 推送当前模型、思考强度与可选档位
    fn post_preferences(&self) {
        let catalog = self.catalog.clone().unwrap_or_default();
        let preferences = prefs::load();
        let selection = omp::resolve_selection(&catalog, &preferences.model, &preferences.thinking);
        let message = serde_json::json!({
            "type": "preferences",
            "model": selection.model,
            // 用户实际保存的偏好；空串表示跟随 OMP 默认模型，供下拉框回显“跟随默认”
            "preferredModel": preferences.model,
            "thinking": selection.thinking,
            "thinkingOptions": selection.thinking_options,
            "defaultModel": catalog.default_model,
        });
        let _ = host::post_view_message(VIEW_ID, &message.to_string());
    }

    /// 4.4 推送当前项目的历史会话摘要
    fn post_history(&self, ctx: &Invocation) {
        let items = project_root(ctx).map(|root| history::summaries(&history::list(&root))).unwrap_or_default();
        let message = serde_json::json!({ "type": "history", "items": items });
        let _ = host::post_view_message(VIEW_ID, &message.to_string());
    }

    /// 4.5 把完整会话快照发给页面，页面据此重绘
    fn post_snapshot(&self) {
        let snapshot = serde_json::json!({
            "type": "snapshot",
            "thread": self.thread,
        });
        if let Err(error) = host::post_view_message(VIEW_ID, &snapshot.to_string()) {
            host::log(LogLevel::Debug, &format!("AI 代码解释：推送快照失败：{error}"));
        }
    }

    /// 4.6 给页面发一条轻提示
    fn post_toast(&self, message: impl Into<String>) {
        let toast = serde_json::json!({ "type": "toast", "message": message.into() });
        let _ = host::post_view_message(VIEW_ID, &toast.to_string());
    }
}

/// 取当前项目根目录，用于按项目隔离历史会话。
fn project_root(ctx: &Invocation) -> Option<String> {
    let project = ctx.project()?;
    match project.root() {
        Ok(root) => Some(root),
        Err(error) => {
            host::log(LogLevel::Debug, &format!("AI 代码解释：读取项目根失败：{error}"));
            None
        }
    }
}

/// 当前系统提示词设置；留空时使用默认值。
fn current_system_prompt() -> String {
    host::setting_string("systemPrompt")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_SYSTEM_PROMPT.to_owned())
}

/// 模型切换后的默认思考强度：优先 high，其次模型支持的最后一档。
fn default_thinking_for(thinking_options: &[String]) -> String {
    if thinking_options.is_empty() {
        return DEFAULT_THINKING.to_owned();
    }
    if thinking_options.iter().any(|level| level == DEFAULT_THINKING) {
        return DEFAULT_THINKING.to_owned();
    }
    thinking_options.last().cloned().unwrap_or_else(|| DEFAULT_THINKING.to_owned())
}

/// 5.1 提取选区；没有选中内容时退回光标所在行
fn capture_selection(document: &Document, selections: &[Range], limit: usize) -> Result<CapturedSelection, Error> {
    let mut pieces: Vec<String> = Vec::new();
    let mut start_line = u32::MAX;
    let mut end_line = 0u32;
    for range in selections {
        let selected = document
            .text_in(*range)
            .ok_or_else(|| Error::Invalid("选区超出了文档范围".into()))?;
        if selected.trim().is_empty() {
            continue;
        }
        pieces.push(selected.to_owned());
        let start = range.start.line;
        // 选区结束在下一行行首时，不应把下一行算进解释范围
        let mut end = range.end.line;
        if range.end.character == 0 && end > start {
            end -= 1;
        }
        start_line = start_line.min(start);
        end_line = end_line.max(end);
    }

    if pieces.is_empty() {
        let cursor_line = selections.first().map(|range| range.start.line).unwrap_or(0);
        let line_text = document.text.lines().nth(cursor_line as usize).unwrap_or("");
        if line_text.trim().is_empty() {
            return Err(Error::Failed("请先选中要解释的代码".into()));
        }
        pieces.push(line_text.to_owned());
        start_line = cursor_line;
        end_line = cursor_line;
    }

    let joined = pieces.join("\n\n");
    let (code, truncated) = truncate_code(&joined, limit);
    Ok(CapturedSelection {
        code,
        start_line: start_line.saturating_add(1),
        end_line: end_line.saturating_add(1),
        truncated,
    })
}

/// 5.1.1 计算选区签名：文件路径 + 文档版本 + 每个选区的起止位置，用于去重和取消引用
fn selection_signature(path: &str, version: u64, selections: &[Range]) -> String {
    let mut signature = format!("{path}@{version}");
    for range in selections {
        signature.push_str(&format!(
            "|{}:{}-{}:{}",
            range.start.line, range.start.character, range.end.line, range.end.character
        ));
    }
    signature
}

/// 5.1.2 提取当前真实选区作为输入框引用；光标或空白选区返回 None
fn capture_reference(
    path: &str,
    language: &str,
    document: &Document,
    selections: &[Range],
    limit: usize,
) -> Option<SelectionRef> {
    let mut pieces: Vec<String> = Vec::new();
    let mut start_line = u32::MAX;
    let mut end_line = 0u32;
    for range in selections {
        let selected = document.text_in(*range)?;
        if selected.trim().is_empty() {
            continue;
        }
        pieces.push(selected.to_owned());
        let start = range.start.line;
        // 选区结束在下一行行首时，不应把下一行算进引用范围
        let mut end = range.end.line;
        if range.end.character == 0 && end > start {
            end -= 1;
        }
        start_line = start_line.min(start);
        end_line = end_line.max(end);
    }
    if pieces.is_empty() {
        return None;
    }
    let joined = pieces.join("\n\n");
    let (code, truncated) = truncate_code(&joined, limit);
    let preview = preview_chars(&joined, SELECTION_PREVIEW_CHARS);
    Some(SelectionRef {
        path: path.to_owned(),
        language: language.to_owned(),
        start_line: start_line.saturating_add(1),
        end_line: end_line.saturating_add(1),
        code,
        preview,
        key: selection_signature(path, document.version, selections),
        truncated,
    })
}

/// 5.1.3 取代码前若干字符作预览：折叠空白为单空格并去掉首尾空白
fn preview_chars(code: &str, limit: usize) -> String {
    let mut output = String::new();
    let mut count = 0usize;
    let mut last_was_space = false;
    for ch in code.trim().chars() {
        let ch = if ch.is_whitespace() { ' ' } else { ch };
        if ch == ' ' {
            if last_was_space {
                continue;
            }
            last_was_space = true;
        } else {
            last_was_space = false;
        }
        output.push(ch);
        count += 1;
        if count >= limit {
            break;
        }
    }
    output.trim_end().to_owned()
}

/// 5.1.4 从会话保存的代码上下文还原选区引用，供首轮提问重试时再次带上代码
fn thread_reference(thread: &Thread) -> Option<SelectionRef> {
    if thread.code.is_empty() {
        return None;
    }
    Some(SelectionRef {
        path: thread.path.clone(),
        language: thread.language.clone(),
        start_line: thread.start_line,
        end_line: thread.end_line,
        preview: preview_chars(&thread.code, SELECTION_PREVIEW_CHARS),
        key: format!("thread-{}", thread.id),
        code: thread.code.clone(),
        truncated: thread.truncated,
    })
}

/// 5.3.1 追问附带当前引用选区时的完整提示词
fn question_prompt(question: &str, reference: Option<&SelectionRef>) -> String {
    let Some(reference) = reference else {
        return question.to_owned();
    };
    let language = if reference.language.trim().is_empty() { "text" } else { reference.language.trim() };
    let fence = code_fence(&reference.code);
    let truncated_note = if reference.truncated { "\n（代码过长，已截断为前面的部分）" } else { "" };
    format!(
        "关于下面这段选中的代码：\n\n\
         文件：{path}\n\
         语言：{language}\n\
         行号：{start}-{end}（从 1 开始）{truncated_note}\n\n\
         {fence}{language}\n{code}\n{fence}\n\n\
         问题：{question}\n",
        path = reference.path,
        start = reference.start_line,
        end = reference.end_line,
        code = reference.code,
    )
}

/// 5.2 超长代码按字符截断，避免切断 UTF-8
fn truncate_code(code: &str, limit: usize) -> (String, bool) {
    if code.chars().count() <= limit {
        return (code.to_owned(), false);
    }
    let mut truncated: String = code.chars().take(limit).collect();
    truncated.push_str("\n// …（代码过长，已截断）");
    (truncated, true)
}

/// 5.3 首轮（或重新解释）发送的代码上下文提示
fn initial_prompt(thread: &Thread) -> String {
    let language = if thread.language.trim().is_empty() { "text" } else { thread.language.trim() };
    let fence = code_fence(&thread.code);
    let truncated_note = if thread.truncated { "\n（代码过长，已截断为前面的部分）" } else { "" };
    format!(
        "请解释下面这段代码。\n\n\
         文件：{path}\n\
         语言：{language}\n\
         行号：{start}-{end}（从 1 开始）{truncated_note}\n\n\
         {fence}{language}\n{code}\n{fence}\n",
        path = thread.path,
        start = thread.start_line,
        end = thread.end_line,
        code = thread.code,
    )
}

/// 选一个比代码中最长反引号串更长的围栏，避免 Markdown 代码块被提前闭合。
fn code_fence(code: &str) -> String {
    let mut longest = 0usize;
    let mut current = 0usize;
    for ch in code.chars() {
        if ch == '`' {
            current += 1;
            longest = longest.max(current);
        } else {
            current = 0;
        }
    }
    "`".repeat(longest.max(2) + 1)
}

/// 6.1 生成 OMP 会话 UUID：用当前时间、会话编号和文件路径混合，保证重载后不撞旧会话
fn make_session_id(thread_id: u64, path: &str) -> String {
    use std::time::{SystemTime, UNIX_EPOCH};

    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|duration| duration.as_nanos()).unwrap_or(0);
    let mut hash: u128 = nanos ^ ((thread_id as u128) << 64);
    for byte in path.bytes() {
        hash = hash.wrapping_mul(1_099_511_628_211).wrapping_add(byte as u128);
    }
    hash ^= hash >> 64;
    hash = hash.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    hash ^= hash >> 48;
    let first = (hash & 0xffff_ffff) as u32;
    let second = ((hash >> 32) & 0xffff) as u16;
    let third = (((hash >> 48) & 0x0fff) as u16) | 0x4000;
    let fourth = (((hash >> 60) & 0x3fff) as u16) | 0x8000;
    let last = (hash as u64) & 0xffff_ffff_ffff;
    format!("{first:08x}-{second:04x}-{third:04x}-{fourth:04x}-{last:012x}")
}

register_plugin!(Explainer, views);

#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::ProcessOutput;
    use openidea_plugin::mock::MockHost;
    use serde_json::{Value, json};

    const CAPS: &[&str] = &["editor.read", "project.read", "process:omp", "clipboard", "events"];

    fn install_host() -> MockHost {
        MockHost::install().with_capabilities(CAPS)
    }

    fn models_stdout() -> String {
        json!({"models": [
            {"selector": "prov/a", "name": "Model A", "provider": "prov", "kind": "chat", "thinking": ["low", "high", "max"], "contextWindow": 32000, "maxTokens": 4096},
            {"selector": "prov/b", "name": "Model B", "provider": "prov", "kind": "chat", "thinking": null, "contextWindow": 200000, "maxTokens": 8192},
            {"selector": "other/c", "name": "", "provider": "other", "kind": "chat", "thinking": ["low", "medium", "xhigh"]},
            {"selector": "prov/embed", "name": "Embed", "provider": "prov", "kind": "embedding", "thinking": null}
        ]})
        .to_string()
    }

    fn install_omp(host: &MockHost) {
        host.on_process("omp", |args, _stdin| {
            let first = args.first().map(String::as_str).unwrap_or("");
            let (stdout, stderr) = if first == "models" {
                (models_stdout(), String::new())
            } else if first == "--version" {
                ("omp/19.8.15\n".to_owned(), String::new())
            } else if first == "config" {
                (r#"{"default":"prov/a:high"}"#.to_owned(), String::new())
            } else {
                (String::new(), String::new())
            };
            Ok(ProcessOutput { status: Some(0), stdout, stderr })
        });
    }

    fn send_view_message(plugin: &mut Explainer, host: &MockHost, payload: Value) {
        plugin
            .handle("explainer", ViewEvent::Message(payload.to_string()), &host.invocation())
            .unwrap();
    }

    fn view_messages(host: &MockHost) -> Vec<Value> {
        host.view_messages()
            .into_iter()
            .filter_map(|(_, text)| serde_json::from_str::<Value>(&text).ok())
            .collect()
    }

    fn last_of_type(host: &MockHost, kind: &str) -> Value {
        view_messages(host)
            .into_iter()
            .filter(|value| value["type"] == kind)
            .next_back()
            .unwrap_or_else(|| panic!("missing view message {kind}"))
    }

    fn last_snapshot(host: &MockHost) -> Value {
        last_of_type(host, "snapshot")
    }

    #[test]
    fn ready_loads_models_preferences_and_empty_history() {
        let host = install_host();
        install_omp(&host);
        let mut plugin = Explainer::default();
        send_view_message(&mut plugin, &host, json!({"op": "ready"}));

        let models = last_of_type(&host, "models");
        assert_eq!(models["models"].as_array().unwrap().len(), 3);

        let preferences = last_of_type(&host, "preferences");
        assert_eq!(preferences["model"], "prov/a");
        assert_eq!(preferences["preferredModel"], "");
        assert_eq!(preferences["thinking"], "high");
        assert_eq!(preferences["thinkingOptions"], json!(["low", "high", "max"]));
        assert_eq!(preferences["defaultModel"], "prov/a");

        assert_eq!(last_of_type(&host, "history")["items"], json!([]));
        assert_eq!(last_snapshot(&host)["thread"], Value::Null);

        let runs = host.process_runs();
        assert!(runs.iter().any(|run| run.program == "omp" && run.args.first().map(String::as_str) == Some("models")));
        assert!(runs.iter().any(|run| run.program == "omp" && run.args.first().map(String::as_str) == Some("config")));

        // 读取模型目录期间页面显示遮罩：loading true → loading false → models
        let messages = view_messages(&host);
        let loading: Vec<bool> = messages
            .iter()
            .filter(|value| value["type"] == "loading")
            .filter_map(|value| value["loading"].as_bool())
            .collect();
        assert_eq!(loading, vec![true, false]);
        let loading_index = messages.iter().position(|value| value["type"] == "loading").unwrap();
        let models_index = messages.iter().position(|value| value["type"] == "models").unwrap();
        assert!(loading_index < models_index, "loading overlay should start before model push");
    }

    #[test]
    fn model_and_thinking_changes_are_saved_and_thinking_visibility_follows_model() {
        let host = install_host();
        install_omp(&host);
        let mut plugin = Explainer::default();
        send_view_message(&mut plugin, &host, json!({"op": "ready"}));

        // 不支持思考的模型：思考下拉列表为空，思考值回到 high
        send_view_message(&mut plugin, &host, json!({"op": "set-model", "model": "prov/b"}));
        let preferences = last_of_type(&host, "preferences");
        assert_eq!(preferences["model"], "prov/b");
        assert_eq!(preferences["thinking"], "high");
        assert_eq!(preferences["thinkingOptions"], json!([]));
        assert_eq!(prefs::load().model, "prov/b");

        // 支持思考但档位里没有 high：默认落到该模型支持的档位
        send_view_message(&mut plugin, &host, json!({"op": "set-model", "model": "other/c"}));
        let preferences = last_of_type(&host, "preferences");
        assert_eq!(preferences["model"], "other/c");
        assert_eq!(preferences["thinkingOptions"], json!(["low", "medium", "xhigh"]));
        assert_eq!(preferences["thinking"], "xhigh");

        // 合法档位保存，非法档位被忽略
        send_view_message(&mut plugin, &host, json!({"op": "set-thinking", "thinking": "low"}));
        assert_eq!(last_of_type(&host, "preferences")["thinking"], "low");
        assert_eq!(prefs::load().thinking, "low");
        send_view_message(&mut plugin, &host, json!({"op": "set-thinking", "thinking": "max"}));
        assert_eq!(last_of_type(&host, "preferences")["thinking"], "low");
        assert_eq!(prefs::load().thinking, "low");

        // 切回含 high 的模型后思考回到 high
        send_view_message(&mut plugin, &host, json!({"op": "set-model", "model": "prov/a"}));
        assert_eq!(last_of_type(&host, "preferences")["thinking"], "high");
        assert_eq!(prefs::load().thinking, "high");

        // 选择“跟随默认”：清空模型偏好，回显跟随默认并解析到 OMP 默认模型
        send_view_message(&mut plugin, &host, json!({"op": "set-model", "model": ""}));
        let preferences = last_of_type(&host, "preferences");
        assert_eq!(prefs::load().model, "");
        assert_eq!(preferences["preferredModel"], "");
        assert_eq!(preferences["model"], "prov/a");
        assert_eq!(preferences["defaultModel"], "prov/a");
    }

    #[test]
    fn explain_command_captures_selection_and_creates_pending_thread() {
        let host = install_host();
        install_omp(&host);
        host.open_editor("/project/src/main.rs", "rust", "fn main() {\n    let value = 1;\n}\n", &[(1, 4, 1, 18)]);

        let mut plugin = Explainer::default();
        plugin.run_command("explain", &host.invocation(), None).unwrap();

        assert_eq!(host.revealed_views(), vec!["explainer"]);
        let snapshot = last_snapshot(&host);
        assert_eq!(snapshot["thread"]["status"], "pending");
        assert_eq!(snapshot["thread"]["code"], "let value = 1;");
        assert_eq!(snapshot["thread"]["startLine"], 2);
        assert_eq!(snapshot["thread"]["endLine"], 2);
    }

    #[test]
    fn cursor_without_selection_falls_back_to_current_line() {
        let host = install_host();
        install_omp(&host);
        host.open_editor("/project/app.py", "python", "a = 1\nb = 2\nc = 3\n", &[(1, 3, 1, 3)]);

        let mut plugin = Explainer::default();
        plugin.run_command("explain", &host.invocation(), None).unwrap();

        let snapshot = last_snapshot(&host);
        assert_eq!(snapshot["thread"]["code"], "b = 2");
        assert_eq!(snapshot["thread"]["startLine"], 2);
        assert_eq!(snapshot["thread"]["endLine"], 2);
    }

    #[test]
    fn empty_editor_line_reports_error_instead_of_explaining_nothing() {
        let host = install_host();
        host.open_editor("/project/app.py", "python", "a = 1\n\n", &[(1, 0, 1, 0)]);

        let mut plugin = Explainer::default();
        let error = plugin.run_command("explain", &host.invocation(), None).unwrap_err();
        assert!(matches!(error, Error::Failed(message) if message.contains("请先选中")));
    }

    #[test]
    fn missing_process_permission_reports_actionable_error() {
        let host = MockHost::install().with_capabilities(&["editor.read", "project.read"]);
        host.open_editor("/project/app.py", "python", "a = 1\n", &[(0, 0, 0, 5)]);
        let mut plugin = Explainer::default();
        plugin.run_command("explain", &host.invocation(), None).unwrap();
        let request_id = last_snapshot(&host)["thread"]["id"].as_u64().unwrap();
        send_view_message(&mut plugin, &host, json!({"op": "explain", "requestId": request_id}));

        let snapshot = last_snapshot(&host);
        assert_eq!(snapshot["thread"]["status"], "error");
        let error = snapshot["thread"]["error"].as_str().unwrap();
        assert!(error.contains("process:omp"), "error should name the missing grant: {error}");
        assert!(omp::is_unavailable(error), "missing grant should be reported as unavailable: {error}");
        assert_eq!(last_of_type(&host, "catalogError")["message"].as_str().unwrap(), error);
        assert!(host.process_runs().is_empty(), "no process should be started without the grant");
    }

    #[test]
    fn ready_pushes_snapshot_and_persistent_error_without_process_permission() {
        let host = MockHost::install().with_capabilities(&["editor.read", "project.read"]);
        let mut plugin = Explainer::default();
        send_view_message(&mut plugin, &host, json!({"op": "ready"}));

        // 先推快照，页面可立即使用；模型目录失败用持久错误条展示
        assert_eq!(last_snapshot(&host)["thread"], Value::Null);
        let alert = last_of_type(&host, "catalogError");
        let message = alert["message"].as_str().unwrap_or("");
        assert!(message.contains("process:omp"), "catalog error should name the grant: {message}");
        assert!(omp::is_unavailable(message));
        assert_eq!(last_of_type(&host, "models")["models"], json!([]));
        let loading: Vec<bool> = view_messages(&host)
            .iter()
            .filter(|value| value["type"] == "loading")
            .filter_map(|value| value["loading"].as_bool())
            .collect();
        assert_eq!(loading, vec![true, false], "overlay must be closed after a failed load");

        // 告警条的“打开设置”直达权限页
        send_view_message(&mut plugin, &host, json!({"op": "open-settings"}));
        assert_eq!(host.opened_permissions(), 1);
        assert!(host.opened_settings().is_empty());
    }

    #[test]
    fn refresh_catalog_recovers_after_process_permission_is_granted() {
        let host = MockHost::install().with_capabilities(&["editor.read", "project.read"]);
        let mut plugin = Explainer::default();
        send_view_message(&mut plugin, &host, json!({"op": "ready"}));
        assert!(omp::is_unavailable(last_of_type(&host, "catalogError")["message"].as_str().unwrap()));

        // 用户在设置里重新选择可执行文件后，页面轮询触发重新探测
        let host = install_host();
        install_omp(&host);
        send_view_message(&mut plugin, &host, json!({"op": "refresh-catalog"}));

        assert_eq!(last_of_type(&host, "catalogError")["message"], Value::Null);
        assert_eq!(last_of_type(&host, "models")["models"].as_array().unwrap().len(), 3);
        assert_eq!(last_of_type(&host, "preferences")["model"], "prov/a");
    }

    #[test]
    fn refresh_catalog_resumes_interrupted_thread_after_recovery() {
        let host = MockHost::install().with_capabilities(&["editor.read", "project.read"]);
        host.open_editor("/project/app.py", "python", "a = 1\n", &[(0, 0, 0, 5)]);
        let mut plugin = Explainer::default();
        plugin.run_command("explain", &host.invocation(), None).unwrap();
        let request_id = last_snapshot(&host)["thread"]["id"].as_u64().unwrap();
        send_view_message(&mut plugin, &host, json!({"op": "explain", "requestId": request_id}));
        assert_eq!(last_snapshot(&host)["thread"]["status"], "error");

        // 可执行文件恢复后轮询：告警清除，会话复位为 pending，页面收到后自动重新发起 explain
        let host = install_host();
        install_omp(&host);
        send_view_message(&mut plugin, &host, json!({"op": "refresh-catalog"}));

        assert_eq!(last_of_type(&host, "catalogError")["message"], Value::Null);
        let snapshot = last_snapshot(&host);
        assert_eq!(snapshot["thread"]["status"], "pending");
        assert_eq!(snapshot["thread"]["error"], Value::Null);
        assert_eq!(snapshot["thread"]["id"], request_id);
    }

    #[test]
    fn open_settings_always_reaches_plugin_permissions() {
        let host = install_host();
        host.open_editor("/project/app.py", "python", "a = 1\n", &[(0, 0, 0, 5)]);
        let mut plugin = Explainer::default();
        plugin.run_command("explain", &host.invocation(), None).unwrap();

        // 所有“打开设置”入口都定位到 设置 › 插件 › 已安装 › AI 代码解释 的权限区
        plugin.set_thread_error("OMP 不可用：process:omp 权限已勾选，但没有绑定可用的 omp 可执行文件。");
        send_view_message(&mut plugin, &host, json!({"op": "open-settings"}));
        assert_eq!(host.opened_permissions(), 1);

        plugin.set_thread_error("模型没有返回内容，请重试或更换模型。");
        send_view_message(&mut plugin, &host, json!({"op": "open-settings"}));
        assert_eq!(host.opened_permissions(), 2);
        assert!(host.opened_settings().is_empty());
    }

    #[test]
    fn granted_process_without_program_reports_missing_executable() {
        // 宿主在“权限已勾选、可执行文件为空”时返回的原始错误
        let error = Error::Failed(
            "process:omp: `omp` was not found on PATH when this permission was allowed. \
             Restarting doesn't approve a program installed later: once `omp` is on PATH, \
             clear process:omp in Settings › Plugins and select it again"
                .into(),
        );
        let message = omp::describe_omp_error(&error);
        assert!(omp::is_unavailable(&message), "{message}");
        assert!(message.contains("没有绑定可用的 omp 可执行文件"), "{message}");
        assert!(message.contains("可执行文件"), "{message}");

        let no_program = omp::describe_omp_error(&Error::Failed("process:omp: no program was confirmed for omp".into()));
        assert!(no_program.contains("没有绑定可用的 omp 可执行文件"), "{no_program}");

        // 选错可执行文件导致启动失败（如 fib.py）同样归为不可用，引导回权限区重选
        let spawn_failed =
            omp::describe_omp_error(&Error::Failed("B:/Program/ohmypi/fib.py: 拒绝访问。 (os error 5)".into()));
        assert!(omp::is_unavailable(&spawn_failed), "{spawn_failed}");
        assert!(spawn_failed.contains("无法启动 omp 可执行文件"), "{spawn_failed}");
        assert!(spawn_failed.contains("已安装 › AI 代码解释 › 权限"), "{spawn_failed}");
    }

    #[test]
    fn history_is_saved_reopened_and_isolated_per_project() {
        let host = install_host();
        install_omp(&host);
        host.open_editor("/project/src/main.rs", "rust", "fn main() {}\n", &[(0, 0, 0, 12)]);
        let mut plugin = Explainer::default();
        plugin.run_command("explain", &host.invocation(), None).unwrap();
        let thread_id = last_snapshot(&host)["thread"]["id"].as_u64().unwrap();

        plugin.finish_success(
            &host.invocation(),
            thread_id,
            Completion { content: "这是解释".into(), reasoning: "先看入口".into() },
            Vec::new(),
        );
        plugin.post_history(&host.invocation());
        let entries = history::list("/project");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, "/project/src/main.rs");
        assert_eq!(entries[0].turns[0].answer, "这是解释");
        assert_eq!(entries[0].turns[0].reasoning, "先看入口");
        let history_id = entries[0].id;

        let listed = last_of_type(&host, "history");
        assert_eq!(listed["items"][0]["id"], history_id);
        assert_eq!(listed["items"][0]["preview"], "这是解释");

        // 重新加载插件后打开历史会话
        let mut reopened = Explainer::default();
        send_view_message(&mut reopened, &host, json!({"op": "open-history", "id": history_id}));
        let snapshot = last_snapshot(&host);
        assert_eq!(snapshot["thread"]["status"], "done");
        assert_eq!(snapshot["thread"]["turns"][0]["answer"], "这是解释");
        assert_eq!(snapshot["thread"]["code"], "fn main() {}");

        // 追加回答更新同一条历史记录，不新增条目
        let mut entry = history::list("/project")[0].clone();
        entry.turns[0].answer = "更新后的解释".into();
        let (updated_id, _) = history::upsert("/project", entry).unwrap();
        assert_eq!(updated_id, history_id);
        assert_eq!(history::list("/project").len(), 1);
        assert_eq!(history::list("/project")[0].turns[0].answer, "更新后的解释");

        // 另一个项目看不到当前项目的历史
        host.set_project_root(Some("/other"));
        assert!(history::list("/other").is_empty());
        send_view_message(&mut reopened, &host, json!({"op": "history"}));
        assert_eq!(last_of_type(&host, "history")["items"], json!([]));
    }

    #[test]
    fn model_catalog_parsing_and_selection_resolution() {
        let models = omp::parse_models(&models_stdout()).unwrap();
        assert_eq!(models.len(), 3);
        assert_eq!(models[2].name, "c");
        assert_eq!(models[1].thinking, Vec::<String>::new());

        assert_eq!(omp::parse_default_model(r#"{"default":"prov/a:high"}"#), ("prov/a".into(), "high".into()));
        assert_eq!(omp::parse_default_model(r#"{"default":"prov/a"}"#), ("prov/a".into(), "high".into()));
        assert_eq!(omp::parse_default_model("not json"), (String::new(), "high".into()));

        let catalog = omp::Catalog {
            models: models.clone(),
            default_model: "prov/a".into(),
            default_thinking: "high".into(),
        };
        let selection = omp::resolve_selection(&catalog, "", "");
        assert_eq!(selection.model, "prov/a");
        assert_eq!(selection.thinking, "high");
        assert_eq!(selection.thinking_options, vec!["low", "high", "max"]);

        let selection = omp::resolve_selection(&catalog, "prov/b", "max");
        assert_eq!(selection.model, "prov/b");
        assert_eq!(selection.thinking, "high");
        assert!(selection.thinking_options.is_empty());

        let selection = omp::resolve_selection(&catalog, "missing/model", "high");
        assert_eq!(selection.model, "prov/a");
    }

    #[test]
    fn omp_command_enforces_read_only_tools_thinking_and_system_prompt() {
        let command = omp::build_command(
            "prov/a",
            "high",
            "自定义提示词",
            "11111111-1111-4111-8111-111111111111",
            "请解释代码",
            Some("C:/plugin/omp-config.yml"),
        );
        assert_eq!(command.program, "omp");
        let args = &command.args;
        let has = |flag: &str| args.iter().any(|argument| argument == flag);
        assert!(has("--no-tools"));
        assert!(has("--tools=read,grep,glob"));
        assert!(has("--mode=json"));
        assert!(has("--offline"));
        assert!(has("--auto-approve"));
        assert!(has("--no-title"));
        assert!(has("--session-id"));
        assert!(has("--model"));
        assert!(has("--config"));
        assert!(args.iter().any(|argument| argument == "C:/plugin/omp-config.yml"));
        assert!(args.iter().any(|argument| argument == "prov/a"));
        let thinking_index = args.iter().position(|argument| argument == "--thinking").unwrap();
        assert_eq!(args[thinking_index + 1], "high");
        let prompt = args.iter().find(|argument| argument.contains("自定义提示词")).unwrap();
        assert!(prompt.contains("read、grep、glob"));
        assert!(prompt.contains("不要修改"));
        assert!(
            !args.iter().any(|argument| argument.contains("write") || argument.contains("edit") || argument.contains("bash")),
            "no mutating or shell tool may be enabled"
        );

        // 未选择模型 / 思考为空 / 无覆盖配置时省略 --model 与 --config，并默认 high
        let command = omp::build_command("", "", "", "sid", "q", None);
        assert!(!command.args.iter().any(|argument| argument == "--model"));
        assert!(!command.args.iter().any(|argument| argument == "--config"));
        let thinking_index = command.args.iter().position(|argument| argument == "--thinking").unwrap();
        assert_eq!(command.args[thinking_index + 1], "high");
        let prompt = command.args.iter().find(|argument| argument.contains(DEFAULT_SYSTEM_PROMPT)).unwrap();
        assert!(prompt.contains("只读"));
    }

    #[test]
    fn model_context_window_drives_code_limit_and_compaction_overlay() {
        let models = omp::parse_models(&models_stdout()).unwrap();
        assert_eq!(models[0].context_window, 32_000);
        assert_eq!(models[0].max_tokens, 4_096);
        assert_eq!(models[1].context_window, 200_000);
        assert_eq!(models[2].context_window, 0);

        assert_eq!(omp::code_char_limit(0), omp::DEFAULT_CODE_CHARS);
        assert_eq!(omp::code_char_limit(32_000), 10_666);
        assert_eq!(omp::code_char_limit(200_000), 60_000);
        assert_eq!(omp::code_char_limit(64_000), 21_333);

        let overlay = omp::compaction_overlay(32_000);
        assert!(overlay.contains("compaction:"));
        assert!(overlay.contains("enabled: true"));
        assert!(overlay.contains("thresholdPercent: 70"));
        assert!(overlay.contains("reserveTokens: 4000"));
        assert!(overlay.contains("summaryMaxTokens: 1333"));
        assert!(overlay.contains("keepRecentTokens: 3200"));
        assert!(overlay.contains("autoContinue: true"));
        assert!(overlay.contains("midTurnEnabled: true"));

        let fallback = omp::compaction_overlay(0);
        assert!(fallback.contains("reserveTokens: 16000"));
        assert!(fallback.contains("keepRecentTokens: 12800"));
    }

    #[test]
    fn probe_omp_reports_version_and_actionable_error() {
        let host = install_host();
        install_omp(&host);
        let mut plugin = Explainer::default();
        send_view_message(&mut plugin, &host, json!({"op": "probe-omp"}));
        let probe = last_of_type(&host, "ompProbe");
        assert_eq!(probe["ok"], true);
        assert_eq!(probe["version"], "omp/19.8.15");
        assert_eq!(probe["error"], Value::Null);
        assert!(host.process_runs().iter().any(|run| run.program == "omp" && run.args == vec!["--version".to_owned()]));

        // 未授予 process:omp 时返回可操作错误，告警条可引导到权限页
        let host = MockHost::install().with_capabilities(&["editor.read", "project.read"]);
        send_view_message(&mut plugin, &host, json!({"op": "probe-omp"}));
        let probe = last_of_type(&host, "ompProbe");
        assert_eq!(probe["ok"], false);
        let error = probe["error"].as_str().unwrap();
        assert!(error.contains("process:omp"), "{error}");
        assert!(omp::is_unavailable(error), "{error}");

        // 2.1 可执行文件能启动但退出码非 0：带统一前缀、十进制退出码与权限页指引
        let host = MockHost::install().with_capabilities(CAPS);
        host.on_process("omp", |_, _| {
            Ok(ProcessOutput { status: Some(2), stdout: String::new(), stderr: "unknown flag --version\n".to_owned() })
        });
        send_view_message(&mut plugin, &host, json!({"op": "probe-omp"}));
        let probe = last_of_type(&host, "ompProbe");
        assert_eq!(probe["ok"], false);
        let error = probe["error"].as_str().unwrap();
        assert!(omp::is_unavailable(error), "{error}");
        assert!(error.contains("退出码 2"), "{error}");
        assert!(error.contains("unknown flag --version"), "{error}");

        // 2.2 退出码为 0 但没有版本输出：同样带统一前缀和权限页指引
        let host = MockHost::install().with_capabilities(CAPS);
        host.on_process("omp", |_, _| Ok(ProcessOutput { status: Some(0), stdout: String::new(), stderr: String::new() }));
        send_view_message(&mut plugin, &host, json!({"op": "probe-omp"}));
        let probe = last_of_type(&host, "ompProbe");
        assert_eq!(probe["ok"], false);
        let error = probe["error"].as_str().unwrap();
        assert!(omp::is_unavailable(error), "{error}");
        assert!(error.contains("没有输出版本信息"), "{error}");
    }

    #[test]
    fn reasoning_only_answer_is_shown_once() {
        let host = install_host();
        install_omp(&host);
        host.open_editor("/project/src/main.rs", "rust", "fn main() {}\n", &[(0, 0, 0, 12)]);
        let mut plugin = Explainer::default();
        plugin.run_command("explain", &host.invocation(), None).unwrap();
        let thread_id = last_snapshot(&host)["thread"]["id"].as_u64().unwrap();

        plugin.finish_success(
            &host.invocation(),
            thread_id,
            Completion { content: "  \n".into(), reasoning: "只有思考过程".into() },
            Vec::new(),
        );

        let thread = plugin.thread.as_ref().unwrap();
        assert_eq!(thread.status, ThreadStatus::Done);
        assert_eq!(thread.turns[0].answer, "只有思考过程");
        assert_eq!(thread.turns[0].reasoning, "");
    }

    #[test]
    fn evicted_history_entry_keeps_created_at_when_saved_again() {
        let _host = install_host();
        let blank = || history::HistoryEntry {
            id: 0,
            created_at: 0,
            updated_at: 0,
            path: "a.rs".into(),
            language: "rust".into(),
            start_line: 1,
            end_line: 1,
            code: String::new(),
            truncated: false,
            turns: Vec::new(),
            omp_session_id: String::new(),
            model: String::new(),
            thinking: String::new(),
        };
        let (first_id, _) = history::upsert("/project", blank()).unwrap();
        // 1.1 新增 30 条（上限）把第一条挤出历史
        for index in 0..30 {
            let mut entry = blank();
            entry.path = format!("f{index}.rs");
            history::upsert("/project", entry).unwrap();
        }
        assert!(history::find("/project", first_id).is_none());

        // 1.2 同一条会话再次保存时保留原创建时间
        let mut revived = blank();
        revived.id = first_id;
        revived.created_at = 1_600_000_000_000;
        let (id, entries) = history::upsert("/project", revived).unwrap();
        assert_eq!(id, first_id);
        assert_eq!(entries.len(), 30);
        // 1.3 复活条目的 updated_at 高于其余记录，稳定排在首位且不被上限截断
        assert_eq!(entries[0].id, first_id);
        assert_eq!(entries[0].created_at, 1_600_000_000_000);
        assert_eq!(history::find("/project", first_id).unwrap().created_at, 1_600_000_000_000);
    }

    #[test]
    fn live_selection_updates_preview_and_respects_dismiss() {
        let host = install_host();
        install_omp(&host);
        host.open_editor("/project/src/main.rs", "rust", "fn main() {\n    let value = 1;\n}\n", &[(1, 4, 1, 18)]);

        let mut plugin = Explainer::default();
        send_view_message(&mut plugin, &host, json!({"op": "ready"}));
        assert!(host.subscriptions().contains(&EventKind::CaretMoved));
        assert!(host.subscriptions().contains(&EventKind::EditorFocused));

        let selection = last_of_type(&host, "selection");
        assert_eq!(selection["selection"]["path"], "/project/src/main.rs");
        assert_eq!(selection["selection"]["startLine"], 2);
        assert_eq!(selection["selection"]["endLine"], 2);
        assert_eq!(selection["selection"]["preview"], "let valu");
        assert_eq!(selection["selection"]["code"], "let value = 1;");

        // 光标收起为选区为空时清空引用
        host.open_editor("/project/src/main.rs", "rust", "fn main() {\n    let value = 1;\n}\n", &[(1, 4, 1, 4)]);
        plugin.handle_events(
            &[Event::Other { kind: "caret-moved".into(), data: "{}".into() }],
            &host.invocation(),
        );
        assert_eq!(last_of_type(&host, "selection")["selection"], Value::Null);

        // 重新选中后点 × 删除引用；同一选区事件不再恢复
        host.open_editor("/project/src/main.rs", "rust", "fn main() {\n    let value = 1;\n}\n", &[(1, 4, 1, 18)]);
        plugin.handle_events(
            &[Event::Other { kind: "caret-moved".into(), data: "{}".into() }],
            &host.invocation(),
        );
        assert_eq!(last_of_type(&host, "selection")["selection"]["preview"], "let valu");
        send_view_message(&mut plugin, &host, json!({"op": "dismiss-selection"}));
        assert!(plugin.live_selection.is_none());
        let selection_messages = view_messages(&host).into_iter().filter(|value| value["type"] == "selection").count();
        plugin.handle_events(
            &[Event::Other { kind: "caret-moved".into(), data: "{}".into() }],
            &host.invocation(),
        );
        let after = view_messages(&host).into_iter().filter(|value| value["type"] == "selection").count();
        assert_eq!(after, selection_messages);

        // 换成另一段选区后重新引用
        host.open_editor("/project/src/main.rs", "rust", "fn main() {\n    let value = 1;\n}\n", &[(0, 3, 0, 9)]);
        plugin.handle_events(
            &[Event::Other { kind: "caret-moved".into(), data: "{}".into() }],
            &host.invocation(),
        );
        let selection = last_of_type(&host, "selection");
        assert_eq!(selection["selection"]["preview"], "main()");
        assert_eq!(selection["selection"]["startLine"], 1);

        // 光标与选区不变、文档被编辑（版本变化）时也要重新提取引用
        let before = view_messages(&host).into_iter().filter(|value| value["type"] == "selection").count();
        host.type_in_editor("\n// edited\n");
        plugin.handle_events(
            &[Event::Other { kind: "caret-moved".into(), data: "{}".into() }],
            &host.invocation(),
        );
        let after = view_messages(&host).into_iter().filter(|value| value["type"] == "selection").count();
        assert_eq!(after, before + 1, "document version change should repost the reference");
        assert_eq!(last_of_type(&host, "selection")["selection"]["preview"], "main()");
    }

    #[test]
    fn asking_without_thread_starts_general_question() {
        let host = install_host();
        install_omp(&host);
        // 没有打开项目时 run_stream 提前失败，便于检查提问阶段构造的线程与提示词
        host.set_project_root(None);

        let mut plugin = Explainer::default();
        send_view_message(&mut plugin, &host, json!({"op": "ask", "question": "这个项目是做什么的？"}));

        let snapshot = last_snapshot(&host);
        assert_eq!(snapshot["thread"]["path"], "");
        assert_eq!(snapshot["thread"]["code"], "");
        assert_eq!(snapshot["thread"]["turns"][0]["question"], "这个项目是做什么的？");
        assert_eq!(snapshot["thread"]["error"], "OMP 需要在已打开的项目窗口中使用，请打开项目后重试。");
        assert_eq!(plugin.pending_prompt.as_deref(), Some("这个项目是做什么的？"));

        // 重新回答直接提问的会话时，不改成解释代码
        send_view_message(&mut plugin, &host, json!({"op": "retry"}));
        let snapshot = last_snapshot(&host);
        assert_eq!(snapshot["thread"]["turns"].as_array().unwrap().len(), 1);
        assert_eq!(plugin.pending_prompt.as_deref(), Some("这个项目是做什么的？"));
    }

    #[test]
    fn asking_without_thread_uses_live_selection_reference() {
        let host = install_host();
        install_omp(&host);
        host.open_editor("/project/src/main.rs", "rust", "fn main() {\n    let value = 1;\n}\n", &[(1, 4, 1, 18)]);

        let mut plugin = Explainer::default();
        send_view_message(&mut plugin, &host, json!({"op": "ready"}));
        host.set_project_root(None);
        send_view_message(&mut plugin, &host, json!({"op": "ask", "question": "这行有什么用？"}));

        let snapshot = last_snapshot(&host);
        assert_eq!(snapshot["thread"]["path"], "/project/src/main.rs");
        assert_eq!(snapshot["thread"]["code"], "let value = 1;");
        assert_eq!(snapshot["thread"]["startLine"], 2);
        assert_eq!(snapshot["thread"]["turns"][0]["question"], "这行有什么用？");

        let prompt = plugin.pending_prompt.clone().unwrap_or_default();
        assert!(prompt.contains("文件：/project/src/main.rs"));
        assert!(prompt.contains("let value = 1;"));
        assert!(prompt.contains("问题：这行有什么用？"));

        // 重新回答首轮提问仍带上保存的选区代码
        send_view_message(&mut plugin, &host, json!({"op": "retry"}));
        assert!(plugin.pending_prompt.as_deref().unwrap_or_default().contains("let value = 1;"));
        let snapshot = last_snapshot(&host);
        assert_eq!(snapshot["thread"]["turns"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn empty_question_can_send_with_referenced_selection() {
        let host = install_host();
        install_omp(&host);
        host.open_editor("/project/src/main.rs", "rust", "fn main() {\n    let value = 1;\n}\n", &[(1, 4, 1, 18)]);

        let mut plugin = Explainer::default();
        send_view_message(&mut plugin, &host, json!({"op": "ready"}));
        host.set_project_root(None);
        send_view_message(&mut plugin, &host, json!({"op": "ask", "question": "   "}));

        let snapshot = last_snapshot(&host);
        assert_eq!(snapshot["thread"]["code"], "let value = 1;");
        assert_eq!(snapshot["thread"]["turns"][0]["question"], "请解释这段代码");
        let prompt = plugin.pending_prompt.clone().unwrap_or_default();
        assert!(prompt.contains("let value = 1;"));
        assert!(prompt.contains("问题：请解释这段代码"));
    }

    #[test]
    fn empty_question_without_reference_is_ignored() {
        let host = install_host();
        install_omp(&host);
        let mut plugin = Explainer::default();
        send_view_message(&mut plugin, &host, json!({"op": "ask", "question": ""}));
        assert!(plugin.thread.is_none());
        assert!(plugin.pending_prompt.is_none());
    }

    #[test]
    fn question_prompt_includes_referenced_selection_code() {
        let reference = SelectionRef {
            path: "/project/src/main.rs".into(),
            language: "rust".into(),
            start_line: 2,
            end_line: 3,
            code: "let value = 1;".into(),
            preview: "let valu".into(),
            key: "key".into(),
            truncated: false,
        };
        assert_eq!(question_prompt("这是什么？", None), "这是什么？");
        let prompt = question_prompt("这是什么？", Some(&reference));
        assert!(prompt.contains("文件：/project/src/main.rs"));
        assert!(prompt.contains("行号：2-3"));
        assert!(prompt.contains("let value = 1;"));
        assert!(prompt.contains("问题：这是什么？"));
    }

    #[test]
    fn system_prompt_setting_overrides_default() {
        let host = install_host();
        assert_eq!(current_system_prompt(), DEFAULT_SYSTEM_PROMPT);
        host.set_setting("systemPrompt", "\"根据注释解释\"");
        assert_eq!(current_system_prompt(), "根据注释解释");
        host.set_setting("systemPrompt", "\"\"");
        assert_eq!(current_system_prompt(), DEFAULT_SYSTEM_PROMPT);
    }

    #[test]
    fn omp_stream_parser_handles_split_lines_tools_and_errors() {
        let mut stream = omp::OmpStream::new();
        let line = r#"{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"你好"}}"#;
        let split = line.find("你好").unwrap() + "你".len();
        let (content, reasoning) = stream.feed(&format!(
            "{}\n{}\n{}",
            r#"{"type":"tool_execution_start","toolName":"read","args":{}}"#,
            r#"{"type":"message_update","assistantMessageEvent":{"type":"thinking_delta","delta":"先看文件"}}"#,
            &line[..split]
        ));
        assert_eq!(content, "");
        assert_eq!(reasoning, "先看文件");
        let (content, reasoning) = stream.feed(&format!("{}\n", &line[split..]));
        assert_eq!(content, "你好");
        assert_eq!(reasoning, "");
        assert_eq!(stream.completion.content, "你好");
        assert_eq!(stream.completion.reasoning, "先看文件");

        let (content, _) = stream.feed(
            r#"{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"！"}}"#,
        );
        assert_eq!(content, "");
        let (content, _) = stream.finish();
        assert_eq!(content, "！");
        stream.feed(r#"{"type":"turn_end","message":{"stopReason":"stop"}}"#);
        stream.feed("\n");
        assert_eq!(stream.error, None);

        let mut errored = omp::OmpStream::new();
        errored.feed(r#"{"type":"turn_end","message":{"stopReason":"error","errorMessage":"quota exceeded"}}"#);
        errored.feed("\n");
        assert_eq!(errored.error.as_deref(), Some("quota exceeded"));

        // 自动压缩事件产生状态提示，压缩后继续输出会清掉中间错误
        let mut compacting = omp::OmpStream::new();
        compacting.feed(r#"{"type":"auto_compaction_start","reason":"threshold","action":"compact"}"#);
        compacting.feed("\n");
        assert!(compacting.status.take().unwrap().contains("压缩"));
        compacting.feed(r#"{"type":"auto_compaction_end","aborted":false,"willRetry":true}"#);
        compacting.feed("\n");
        assert!(compacting.status.take().unwrap().contains("已压缩"));
        compacting.feed(r#"{"type":"turn_end","message":{"stopReason":"error","errorMessage":"context overflow"}}"#);
        compacting.feed("\n");
        assert_eq!(compacting.error.as_deref(), Some("context overflow"));
        compacting.feed(r#"{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"继续"}}"#);
        compacting.feed("\n");
        assert_eq!(compacting.error, None);
        assert_eq!(compacting.completion.content, "继续");

        // agent_end 之后自动压缩续写会重置结束标记
        compacting.feed(r#"{"type":"agent_end"}"#);
        compacting.feed("\n");
        assert!(compacting.finished);
        compacting.feed(r#"{"type":"auto_compaction_start","reason":"threshold","action":"compact"}"#);
        compacting.feed("\n");
        assert!(!compacting.finished);
    }

    #[test]
    fn omp_stream_reports_tool_usage_updates() {
        let mut stream = omp::OmpStream::new();
        stream.feed(r#"{"type":"tool_execution_start","toolCallId":"c1","toolName":"read"}"#);
        stream.feed("\n");
        let started = std::mem::take(&mut stream.tool_updates);
        assert_eq!(started.len(), 1);
        assert_eq!(started[0].id, "c1");
        assert_eq!(started[0].name, "read");
        assert_eq!(started[0].duration_ms, None);
        assert_eq!(started[0].success, None);

        stream.feed(r#"{"type":"tool_execution_end","toolCallId":"c1","toolName":"read","isError":false}"#);
        stream.feed("\n");
        let ended = std::mem::take(&mut stream.tool_updates);
        assert_eq!(ended.len(), 1);
        assert_eq!(ended[0].name, "read");
        assert_eq!(ended[0].success, Some(true));
        assert!(ended[0].duration_ms.is_some());

        stream.feed(r#"{"type":"tool_execution_start","toolCallId":"c2","toolName":"glob"}"#);
        stream.feed("\n");
        stream.feed(r#"{"type":"tool_execution_end","toolCallId":"c2","toolName":"glob","isError":true}"#);
        stream.feed("\n");
        let failed = std::mem::take(&mut stream.tool_updates);
        assert_eq!(failed.len(), 2);
        assert_eq!(failed[1].name, "glob");
        assert_eq!(failed[1].success, Some(false));
    }

    #[test]
    fn omp_session_id_is_a_valid_unique_uuid() {
        let first = make_session_id(1, "src/main.rs");
        let second = make_session_id(1, "src/main.rs");
        assert_eq!(first.len(), 36);
        let parts: Vec<&str> = first.split('-').collect();
        assert_eq!(parts.iter().map(|part| part.len()).collect::<Vec<_>>(), vec![8, 4, 4, 4, 12]);
        assert!(first.chars().all(|ch| ch == '-' || ch.is_ascii_hexdigit()));
        assert_eq!(&first[14..15], "4");
        assert!(matches!(&first[19..20], "8" | "9" | "a" | "b"));
        assert_ne!(first, second);
    }
}
