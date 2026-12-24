//! 插件数据目录里的模型与思考偏好。

use openidea_plugin::host::fs;
use openidea_plugin::Error;
use serde::{Deserialize, Serialize};

/// 文件名固定，全局生效；模型列表本身仍来自系统 OMP。
const FILE_NAME: &str = "preferences.json";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Preferences {
    /// 用户选择的 `provider/model`；空表示跟随 OMP 默认模型。
    #[serde(default)]
    pub model: String,
    /// 用户选择的思考强度；空表示使用默认 high。
    #[serde(default)]
    pub thinking: String,
}

fn file_path() -> Result<String, Error> {
    let dir = fs::plugin_dir()?;
    let separator = if dir.contains('\\') { '\\' } else { '/' };
    Ok(format!("{}{}{}", dir.trim_end_matches(['/', '\\']), separator, FILE_NAME))
}

/// 读取偏好；文件不存在或损坏时使用默认值。
pub fn load() -> Preferences {
    match file_path().and_then(|path| fs::read_file(&path)) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_default(),
        Err(_) => Preferences::default(),
    }
}

/// 保存偏好到插件数据目录。
pub fn save(preferences: &Preferences) -> Result<(), Error> {
    let path = file_path()?;
    let text = serde_json::to_string(preferences).map_err(|error| Error::Invalid(error.to_string()))?;
    fs::write_file(&path, &text)
}
