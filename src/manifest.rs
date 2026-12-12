use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginManifest {
    /// 跨版本保持不变的插件标识。已登记此标识的插件可更改名称。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// 启用 /data 和 /cache。未声明时按组件的存储接口导入决定。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage_dirs: Option<bool>,
    pub name: String,             // 插件名称
    pub icon: String,             // 插件图标（路径）
    pub version: String,          // 插件版本
    pub description: String,      // 插件简介
    pub author: String,           // 插件作者
    pub website: String,          // 插件网站（例如github仓库地址）
    pub entry: String,            // 插件入口wasm文件
    pub wasi_version: u32,        // WASI 接口版本
    pub api_level: u32,           // 插件api等级
    pub permissions: Vec<String>, // 插件权限列表
    #[serde(default)]
    pub additional_files: Vec<String>, // 插件附加文件列表
    #[serde(
        default,
        rename = "enableSettingsButton",
        alias = "enable_settings_button",
        skip_serializing_if = "Option::is_none"
    )]
    pub enable_settings_button: Option<bool>, // 是否在插件窗口右上角显示设置按钮
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disable_default_padding: Option<bool>, // 是否去掉插件UI渲染区域的默认内边距
}

impl PluginManifest {
    pub const SUPPORTED_API_LEVELS: &'static [u32] = &[2, 3, 4];

    pub fn validate(&self, manifest_path: &Path) -> Result<()> {
        if let Some(id) = &self.id {
            anyhow::ensure!(
                id.len() <= 128
                    && id.split('.').all(|part| {
                        !part.is_empty()
                            && part
                                .bytes()
                                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
                    }),
                "invalid plugin id in manifest: {}",
                manifest_path.display()
            );
        }
        // 统一用 trim 后的名字校验：Windows Win32 会规范化尾随点/空格，
        // 未 trim 的 ".. " / "..." 可被解析成父目录导致安装期目录清除。
        let name = self.name.trim();
        if name.is_empty() {
            return Err(corelib::anyhow_site!(
                "name is empty in manifest: {}",
                manifest_path.display()
            ));
        }

        if name == "."
            || name == ".."
            || name.ends_with('.')
            || name.contains('/')
            || name.contains('\\')
            || name.contains(':')
            || name.chars().any(|c| c < '\u{20}')
        {
            return Err(corelib::anyhow_site!(
                "unsafe plugin name {:?} in manifest: {}",
                self.name,
                manifest_path.display()
            ));
        }

        if !Self::SUPPORTED_API_LEVELS.contains(&self.api_level) {
            let expected = Self::SUPPORTED_API_LEVELS
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join("|");
            return Err(corelib::anyhow_site!(
                "unsupported api_level={} in manifest: {} (expected one of: {})",
                self.api_level,
                manifest_path.display(),
                expected
            ));
        }

        Ok(())
    }

    pub fn load_from_dir(dir: &Path) -> Result<Self> {
        let manifest_path = dir.join("manifest.json");
        let data = fs::read_to_string(&manifest_path).with_context(|| {
            format!(
                "Failed to read plugin manifest: {}",
                manifest_path.display()
            )
        })?;
        let manifest: PluginManifest = serde_json::from_str(&data).with_context(|| {
            format!(
                "Failed to resolve plugin manifest: {}",
                manifest_path.display()
            )
        })?;
        manifest.validate(&manifest_path)?;
        Ok(manifest)
    }

    pub fn entry_wasm_path(&self, base_dir: &Path) -> PathBuf {
        let entry = self.entry.clone();
        base_dir.join(entry)
    }
}
