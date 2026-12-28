# openidea-ai-code-explainer

OpenIDEA 插件 **AI 代码解释**：选中代码后右键「用 AI 解释代码」，或直接打开右侧「AI 代码解释」侧边栏，向本机 `omp` 只读 Agent 提问并流式展示解释。

支持追问、按项目隔离的历史会话、实时选区引用、上下文压缩与工具使用展示。顶栏设置弹层可检测本机 `omp` 是否可用，并跳转权限页选择可执行文件后自动重新校验。

插件源码位于 [`ai-code-explainer/`](ai-code-explainer/)。

## 安装

- 从 [Releases](https://github.com/gggtttfff/openidea-ai-code-explainer/releases) 下载 `pieory.ai-code-explainer-<version>.oiplugin`，在 OpenIDEA `设置 › 插件 › 从插件文件安装…` 导入。
- 本机需安装 `omp`：位于 PATH 中，或在 `设置 › 插件 › 已安装 › AI 代码解释` 的 `process:omp` 权限里指定 omp 可执行文件。

## 权限与原因

| 能力 | 用途 |
| --- | --- |
| `editor.read` | 读取当前编辑器中选中的代码，作为解释上下文 |
| `project.read` | 读取项目根路径，用于按项目隔离历史会话 |
| `process:omp` | 启动本机 `omp` 只读 Agent（`--no-tools --tools=read,grep,glob`）完成解释，模型请求使用 `omp` 自身配置发出；这是插件需要执行本机程序的原因 |
| `events` | 监听选区与焦点变化，把选中代码实时引用到侧边栏输入框 |
| `clipboard`（可选） | 复制解释结果到剪贴板 |

## 从源码构建

```sh
cargo build --release --target wasm32-wasip2
```

产物 `target/wasm32-wasip2/release/openidea_ai_code_explainer.wasm` 复制为 `ai-code-explainer/dist/plugin.wasm`。

## 许可

GPL-3.0-only
