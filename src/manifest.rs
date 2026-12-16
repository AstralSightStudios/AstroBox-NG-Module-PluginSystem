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
    /// Custom local formats dispatched to the resource-install export.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub install_extensions: Vec<String>,
    pub name: String,             // 插件名称
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub i18n: Option<serde_json::Value>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_entry: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<serde_json::Value>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PluginRuntimeKind {
    #[default]
    Component,
    JavaScript,
    Python,
}

impl PluginManifest {
    pub const SUPPORTED_API_LEVELS: &'static [u32] = &[2, 3, 4, 5];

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

        if !self.install_extensions.is_empty() {
            anyhow::ensure!(
                self.api_level >= 4 && self.storage_dirs != Some(false),
                "install_extensions requires API Level 4+ and cache access"
            );
            anyhow::ensure!(
                self.install_extensions.iter().all(|ext| Self::valid_install_extension(ext)),
                "invalid or reserved install_extensions entry"
            );
        }

        if self.api_level == 5 {
            anyhow::ensure!(
                name == self.name && portable_segment(name),
                "invalid API level 5 plugin name"
            );
            let runtime = self.runtime_kind()?;
            validate_v5_path(&self.entry)?;
            let extension_matches = match runtime {
                PluginRuntimeKind::Component => self.entry.ends_with(".wasm"),
                PluginRuntimeKind::JavaScript => {
                    self.entry.ends_with(".mjs") || self.entry.ends_with(".js")
                }
                PluginRuntimeKind::Python => self.entry.ends_with(".py"),
            };
            anyhow::ensure!(
                extension_matches,
                "API level 5 entry does not match runtime {runtime:?}"
            );
            if !self.icon.is_empty() {
                validate_v5_path(&self.icon)?;
            }
            for file in &self.additional_files {
                validate_v5_path(file)?;
            }
            if let Some(web_entry) = &self.web_entry {
                validate_v5_path(web_entry)?;
                anyhow::ensure!(
                    web_entry.ends_with(".html"),
                    "web_entry must be an HTML file"
                );
                anyhow::ensure!(
                    web_entry != &self.entry && web_entry != &self.icon,
                    "web_entry must be distinct from entry and icon"
                );
            }
        }

        Ok(())
    }

    fn valid_install_extension(value: &str) -> bool {
        let ext = value.strip_prefix('.').unwrap_or(value);
        (1..=32).contains(&ext.len()) && ext.bytes().all(|c|
            c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
            && !matches!(ext.to_ascii_lowercase().as_str(),
                "abp" | "crpack" | "canopus" | "rpk" | "face" | "bin" | "zip" | "pkg" | "mwz" | "abtheme")
    }

    pub fn handles_install_file(&self, path: &Path) -> bool {
        let Some(ext) = path.extension().and_then(|s| s.to_str()) else { return false; };
        self.install_extensions.iter().any(|value| {
            Self::valid_install_extension(value) &&
            value.strip_prefix('.').unwrap_or(value).eq_ignore_ascii_case(ext)
        })
    }

    pub fn runtime_kind(&self) -> Result<PluginRuntimeKind> {
        match self.runtime.as_ref() {
            None => Ok(PluginRuntimeKind::Component),
            Some(value) => match value.as_str() {
                Some("component") => Ok(PluginRuntimeKind::Component),
                Some("javascript") => Ok(PluginRuntimeKind::JavaScript),
                Some("python") => Ok(PluginRuntimeKind::Python),
                _ => anyhow::bail!("unsupported API level 5 runtime: {value}"),
            },
        }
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

fn portable_segment(segment: &str) -> bool {
    if segment.is_empty()
        || segment.ends_with(['.', ' '])
        || segment.contains(['<', '>', ':', '"', '/', '\\', '|', '?', '*'])
        || segment.chars().any(char::is_control)
    {
        return false;
    }
    let basename = segment
        .split_once('.')
        .map_or(segment, |(name, _)| name)
        .trim_end()
        .to_ascii_lowercase();
    !matches!(basename.as_str(), "con" | "prn" | "aux" | "nul")
        && !["com", "lpt"].into_iter().any(|prefix| {
            basename.strip_prefix(prefix).is_some_and(|suffix| {
                matches!(
                    suffix,
                    "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            })
        })
}

fn validate_v5_path(path: &str) -> Result<()> {
    anyhow::ensure!(
        !path.eq_ignore_ascii_case("manifest.json") && path.split('/').all(portable_segment),
        "unsafe API level 5 package path: {path:?}"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_drop_formats_are_exact_and_do_not_claim_builtin_types() {
        let mut plugin: PluginManifest = serde_json::from_value(serde_json::json!({
            "name": "Test", "icon": "", "version": "1", "description": "", "author": "", "website": "",
            "entry": "main.wasm", "wasi_version": 2, "api_level": 4, "permissions": [],
            "install_extensions": [".Demo", "abc"]
        })).unwrap();
        assert!(plugin.validate(Path::new("manifest.json")).is_ok());
        assert!(plugin.handles_install_file(Path::new("my.file.DEMO")));
        assert!(plugin.handles_install_file(Path::new("my.abc")));
        assert!(!plugin.handles_install_file(Path::new(".demo")));
        assert!(!plugin.handles_install_file(Path::new("x.demo.zip")));
        for bad in ["*", "", ".", "a/b", ".ABP", "ZIP", "face"] {
            plugin.install_extensions = vec![bad.into()];
            assert!(plugin.validate(Path::new("manifest.json")).is_err());
        }
    }

    #[test]
    fn v5_paths_are_portable_relative_package_paths() {
        for valid in ["backend/main.py", "ui/index.html", "lib/数据.txt"] {
            assert!(validate_v5_path(valid).is_ok(), "{valid}");
        }
        for invalid in [
            "../ui.html",
            "/ui.html",
            "ui//index.html",
            "ui/./index.html",
            "ui/a. /index.html",
            "C:/ui.html",
            "ui\\index.html",
            "aux.html",
            "COM¹/data",
            "manifest.json",
        ] {
            assert!(validate_v5_path(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn script_entries_are_opt_in_at_level_five() {
        let mut manifest: PluginManifest = serde_json::from_value(serde_json::json!({
            "name": "Test", "icon": "", "version": "0.1.0", "description": "", "author": "", "website": "",
            "entry": "backend/main.py", "wasi_version": 0, "api_level": 5, "permissions": [],
            "runtime": "python", "web_entry": "ui/index.html"
        })).unwrap();
        let path = Path::new("manifest.json");
        assert!(manifest.validate(path).is_ok());
        manifest.runtime = Some(serde_json::json!("unrelated-legacy-metadata"));
        assert!(manifest.validate(path).is_err());
        for api_level in [2, 3, 4] {
            manifest.api_level = api_level;
            assert!(manifest.validate(path).is_ok());
        }
    }
}
