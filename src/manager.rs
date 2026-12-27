use anyhow::{Context, Result, anyhow};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use frontbridge::invoke_frontend;
use futures_util::future::join_all;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::storage::{InstallPlan, PluginStorage, StorageService};
use frontbridge::runtime::AppHandle;
use tauri::{Emitter, Manager};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons};
use zip::ZipArchive;

use crate::bindings::astrobox::psys_host;
use crate::manifest::PluginManifest;
use crate::plugin::{CardRegistration, Plugin, PluginData, purge_precompiled_component};
use crate::{PLUGIN_LIST_CHANGED_EVENT, PLUGINSYSTEM_PROGRESS_EVENT, PluginSystemProgressPayload};

pub struct PluginManager {
    plugin_root: PathBuf,
    app_handle: AppHandle,
    pub plugins: HashMap<String, Plugin>,
    pub updated: bool,
    change_generation: AtomicU64,
}

#[derive(Debug, Serialize)]
struct PluginChangedPayload<'a> {
    name: &'a str,
    action: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<&'a str>,
    loaded: bool,
    disabled: bool,
    generation: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct RegisteredProviderDescriptor {
    pub name: String,
    #[serde(rename = "pluginName")]
    pub plugin_name: String,
    #[serde(rename = "providerType")]
    pub provider_type: String,
}

const FRONT_STORAGE_GET_JSON_METHOD: &str = "host/storage/local/get_json";
const FRONT_STORAGE_SET_JSON_METHOD: &str = "host/storage/local/set_json";
const PLUGIN_DISABLED_STORAGE_KEY: &str = "astrobox.plugin.disabled_map";
pub const MAX_PLUGIN_PACKAGE_BYTES: u64 = 128 * 1024 * 1024;
const MAX_PLUGIN_PACKAGE_FILES: usize = 2048;
const MAX_PLUGIN_UNPACKED_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Serialize)]
struct LocalStorageKeyPayload {
    key: String,
}

#[derive(Serialize)]
struct LocalStorageSetPayload<T> {
    key: String,
    value: T,
}

#[derive(Deserialize)]
struct LocalStorageAck {
    success: bool,
}

impl PluginManager {
    fn provider_type_label(provider_type: &psys_host::register::ProviderType) -> &'static str {
        match provider_type {
            psys_host::register::ProviderType::Url => "url",
            psys_host::register::ProviderType::Custom => "custom",
        }
    }

    fn emit_progress(&self, plugin: &str, stage: &str, detail: Option<String>) {
        let payload = PluginSystemProgressPayload {
            plugin: plugin.to_string(),
            stage: stage.to_string(),
            detail,
        };
        if let Err(err) = self.app_handle.emit(PLUGINSYSTEM_PROGRESS_EVENT, &payload) {
            log::error!("Failed to emit plugin progress event: {err}");
        }
    }

    fn emit_plugin_changed(
        &self,
        name: &str,
        action: &str,
        version: Option<&str>,
        loaded: bool,
        disabled: bool,
    ) {
        let generation = self.change_generation.fetch_add(1, Ordering::Relaxed) + 1;
        let payload = PluginChangedPayload {
            name,
            action,
            version,
            loaded,
            disabled,
            generation,
        };
        if let Err(err) = self.app_handle.emit(PLUGIN_LIST_CHANGED_EVENT, &payload) {
            log::error!("Failed to emit plugin changed event: {err}");
        }
    }

    fn operation_token() -> String {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        format!("{}-{}", std::process::id(), timestamp)
    }

    fn staging_dir(&self, name: &str) -> PathBuf {
        let root = self
            .plugin_root
            .parent()
            .unwrap_or(self.plugin_root.as_path())
            .join(".astrobox-plugin-staging");
        root.join(format!("{}-{}", name, Self::operation_token()))
    }

    fn backup_dir(&self, name: &str) -> PathBuf {
        let root = self
            .plugin_root
            .parent()
            .unwrap_or(self.plugin_root.as_path())
            .join(".astrobox-plugin-backup");
        root.join(format!("{}-{}", name, Self::operation_token()))
    }

    pub fn new(root: PathBuf, app_handle: AppHandle) -> Self {
        Self {
            plugin_root: root,
            app_handle,
            plugins: HashMap::new(),
            updated: false,
            change_generation: AtomicU64::new(0),
        }
    }

    fn storage_service(&self) -> Result<StorageService> {
        let data = self
            .plugin_root
            .parent()
            .context("invalid plugins directory")?;
        StorageService::open(data, &self.app_handle.path().app_cache_dir()?)
    }

    pub async fn add(&mut self, path: &Path) -> Result<()> {
        crate::wait_for_plugin_initialization_slot().await;
        let dir_label = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("unknown-plugin");
        self.emit_progress(dir_label, "load", None);
        log::info!(
            "Loading plugin from path {}",
            path.to_string_lossy().to_string()
        );
        let plugin = self.load_plugin_from_path(path.to_path_buf(), None).await?;
        let name = plugin.manifest.name.clone();

        self.plugins.insert(name.clone(), plugin);
        self.emit_progress(&name, "loaded", None);
        log::info!("[plugin:{}] Loaded", name);
        Ok(())
    }

    pub async fn start_all(&mut self) -> Vec<String> {
        let mut names: Vec<String> = self.plugins.keys().cloned().collect();
        names.sort();
        let mut errors = Vec::new();

        for name in names {
            crate::wait_for_plugin_initialization_slot().await;
            if let Err(err) = self.start_plugin(&name).await {
                log::error!("[plugin:{}] Failed to start: {err}", name);
                errors.push(err.to_string());
            }
        }

        errors
    }

    async fn load_disabled_map(&self) -> std::collections::HashMap<String, bool> {
        let payload = LocalStorageKeyPayload {
            key: PLUGIN_DISABLED_STORAGE_KEY.to_string(),
        };
        match invoke_frontend::<Option<std::collections::HashMap<String, bool>>, _>(
            &self.app_handle,
            FRONT_STORAGE_GET_JSON_METHOD,
            payload,
        )
        .await
        {
            Ok(Some(map)) => map,
            Ok(None) => std::collections::HashMap::new(),
            Err(err) => {
                log::warn!("[pluginsystem] failed to load disabled map: {err}");
                std::collections::HashMap::new()
            }
        }
    }

    async fn store_disabled_map(&self, map: &std::collections::HashMap<String, bool>) {
        let payload = LocalStorageSetPayload {
            key: PLUGIN_DISABLED_STORAGE_KEY.to_string(),
            value: map,
        };
        match invoke_frontend::<LocalStorageAck, _>(
            &self.app_handle,
            FRONT_STORAGE_SET_JSON_METHOD,
            payload,
        )
        .await
        {
            Ok(resp) => {
                if !resp.success {
                    log::warn!("[pluginsystem] store disabled map rejected");
                }
            }
            Err(err) => {
                log::warn!("[pluginsystem] failed to store disabled map: {err}");
            }
        }
    }

    async fn set_plugin_disabled_persisted(&self, name: &str, disabled: bool) {
        let mut map = self.load_disabled_map().await;
        if disabled {
            map.insert(name.to_string(), true);
        } else {
            map.remove(name);
        }
        self.store_disabled_map(&map).await;
    }

    pub async fn start_plugin(&mut self, name: &str) -> Result<()> {
        crate::wait_for_plugin_initialization_slot().await;
        let mut should_remove = false;
        let app_handle = self.app_handle.clone();
        let emit_progress = |plugin: &str, stage: &str, detail: Option<String>| {
            let payload = PluginSystemProgressPayload {
                plugin: plugin.to_string(),
                stage: stage.to_string(),
                detail,
            };
            if let Err(err) = app_handle.emit(PLUGINSYSTEM_PROGRESS_EVENT, &payload) {
                log::error!("Failed to emit plugin progress event: {err}");
            }
        };

        let result = match self.plugins.get_mut(name) {
            Some(plugin) => {
                if plugin.state.disabled {
                    log::info!("[plugin:{}] Disabled, skip starting", name);
                    emit_progress(name, "disabled", None);
                    return Ok(());
                }

                if plugin.state.loaded {
                    emit_progress(name, "ready", None);
                    return Ok(());
                }

                emit_progress(name, "start", None);
                match plugin.run().await {
                    Ok(()) => {
                        emit_progress(name, "ready", None);
                        Ok(())
                    }
                    Err(err) => {
                        should_remove = true;
                        plugin.stop().await;
                        emit_progress(name, "error", Some(err.to_string()));
                        Err(anyhow::anyhow!(
                            "Failed to load plugin from {}: {}",
                            plugin.path.to_string_lossy(),
                            err
                        ))
                    }
                }
            }
            None => Err(corelib::anyhow_site!("Plugin '{}' not found", name)),
        };

        if should_remove {
            self.plugins.remove(name);
        }

        result
    }

    fn create_staging_dir(&self, name: &str) -> Result<PathBuf> {
        let staging_dir = self.staging_dir(name);
        if let Some(parent) = staging_dir.parent() {
            fs::create_dir_all(parent)?;
        }
        if staging_dir.exists() {
            fs::remove_dir_all(&staging_dir)?;
        }
        fs::create_dir_all(&staging_dir)?;
        Ok(staging_dir)
    }

    fn recover_auxiliary_dirs(&self) -> Result<()> {
        let staging_root = self
            .plugin_root
            .parent()
            .unwrap_or(self.plugin_root.as_path())
            .join(".astrobox-plugin-staging");
        if staging_root.exists() {
            fs::remove_dir_all(&staging_root)?;
        }

        let backup_root = self
            .plugin_root
            .parent()
            .unwrap_or(self.plugin_root.as_path())
            .join(".astrobox-plugin-backup");
        if !backup_root.is_dir() {
            return Ok(());
        }

        fs::create_dir_all(&self.plugin_root)?;
        let service = self.storage_service()?;
        for entry in fs::read_dir(&backup_root)? {
            let backup = entry?.path();
            if !fs::symlink_metadata(&backup)?.is_dir() {
                let _ = fs::remove_file(backup);
                continue;
            }

            if let Err(err) = service.recover_backup(&backup, &self.plugin_root, &staging_root) {
                log::warn!(
                    "[pluginsystem] failed to recover interrupted plugin update {}: {err}",
                    backup.display()
                );
            }
        }

        let _ = fs::remove_dir(&backup_root);
        Ok(())
    }

    async fn rollback_plugin_swap(
        &mut self,
        name: &str,
        destination: &Path,
        staging_dir: &Path,
        backup_dir: &Path,
        had_destination: bool,
        previous_state: Option<(bool, bool)>,
    ) -> Result<()> {
        if destination.exists() {
            if let Ok(manifest) = PluginManifest::load_from_dir(destination) {
                let _ = purge_precompiled_component(destination, &manifest);
            }
            fs::remove_dir_all(destination).with_context(|| {
                format!(
                    "failed to remove failed plugin replacement {}",
                    destination.display()
                )
            })?;
        }

        if had_destination && backup_dir.exists() {
            fs::rename(backup_dir, destination).with_context(|| {
                format!(
                    "failed to restore plugin backup {} to {}",
                    backup_dir.display(),
                    destination.display()
                )
            })?;
        }

        if staging_dir.exists() {
            let _ = fs::remove_dir_all(staging_dir);
        }

        let Some(previous_state) = previous_state else {
            return Ok(());
        };
        if !destination.is_dir() {
            return Err(anyhow!(
                "plugin '{}' rollback has no restorable destination",
                name
            ));
        }

        self.restore_plugin_after_swap_failure(name, destination, Some(previous_state))
            .await
            .with_context(|| format!("failed to restore plugin '{}' during rollback", name))
    }

    async fn load_plugin_from_path(
        &self,
        path: PathBuf,
        prepared: Option<PluginStorage>,
    ) -> Result<Plugin> {
        let app_handle = self.app_handle.clone();
        let storage = match prepared {
            Some(storage) => storage,
            None => {
                anyhow::ensure!(
                    fs::symlink_metadata(&path)?.is_dir(),
                    "invalid plugin directory"
                );
                let folder = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .context("invalid plugin folder")?;
                let manifest = PluginManifest::load_from_dir(&path)?;
                self.storage_service()?.load(folder, &manifest)?
            }
        };
        tokio::task::spawn_blocking(move || Plugin::load(path, app_handle, storage))
            .await
            .context("plugin preparation task failed")?
    }

    async fn restore_plugin_after_swap_failure(
        &mut self,
        name: &str,
        destination: &Path,
        previous_state: Option<(bool, bool)>,
    ) -> Result<()> {
        let Some((was_loaded, was_disabled)) = previous_state else {
            return Ok(());
        };

        let mut restored = self
            .load_plugin_from_path(destination.to_path_buf(), None)
            .await
            .with_context(|| format!("failed to reload plugin '{}' after swap failure", name))?;
        if was_loaded && !was_disabled {
            restored.run().await.with_context(|| {
                format!("failed to restart plugin '{}' after swap failure", name)
            })?;
        } else {
            restored.state.disabled = was_disabled;
            restored.state.loaded = false;
        }
        self.plugins.insert(name.to_string(), restored);
        Ok(())
    }

    async fn confirm_storage_access(&self, name: &str) -> Result<()> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let english = !sys_locale::get_locale()
            .unwrap_or_default()
            .starts_with("zh");
        let (title, message) = if english {
            (
                "Plugin data access",
                format!(
                    "The source of this update could not be matched to the previous installation of “{name}”. Allow the new package to access its saved data and cache?"
                ),
            )
        } else {
            (
                "插件数据访问",
                format!(
                    "无法确认此安装包与「{name}」原版本的来源一致。是否允许新版本访问已有数据和缓存？"
                ),
            )
        };
        self.app_handle
            .dialog()
            .message(message)
            .title(title)
            .buttons(MessageDialogButtons::OkCancel)
            .show(move |accepted| {
                let _ = tx.send(accepted);
            });
        anyhow::ensure!(rx.await.unwrap_or(false), "plugin installation cancelled");
        Ok(())
    }

    async fn activate_staged_plugin(
        &mut self,
        name: String,
        staging_dir: PathBuf,
        source: Option<String>,
    ) -> Result<()> {
        let result = self.install_staged(&name, &staging_dir, source).await;
        if result.is_err() && staging_dir.exists() {
            let _ = fs::remove_dir_all(&staging_dir);
        }
        result
    }

    async fn install_staged(
        &mut self,
        name: &str,
        staging_dir: &Path,
        source: Option<String>,
    ) -> Result<()> {
        let manifest = PluginManifest::load_from_dir(staging_dir)?;
        anyhow::ensure!(manifest.name == name, "inconsistent package manifest");
        let mut service = self.storage_service()?;
        let plan = service.prepare(&manifest, source)?;
        let result = self
            .swap_plugin(name.to_owned(), staging_dir, &mut service, &plan)
            .await;
        if result.is_err() && plan.previous_name.is_none() {
            if let Err(err) = plan.storage.clear(false, true).await {
                log::warn!("[plugin:{name}] failed to release unused storage: {err}");
            }
        }
        result
    }

    async fn swap_plugin(
        &mut self,
        name: String,
        staging_dir: &Path,
        service: &mut StorageService,
        plan: &InstallPlan,
    ) -> Result<()> {
        // 显式 ID 不变时，显示名称可以变化，原安装目录和数据归属保持不变。
        self.updated = true;
        self.emit_progress(&name, "activate", None);
        let old_name = plan.previous_name.as_deref().unwrap_or(&name);
        let destination = self.plugin_root.join(&plan.folder);
        fs::create_dir_all(&self.plugin_root)?;
        let previous_state = self
            .plugins
            .get(old_name)
            .map(|plugin| (plugin.state.loaded, plugin.state.disabled));
        let had_destination = destination.try_exists()?;
        if had_destination {
            anyhow::ensure!(
                fs::symlink_metadata(&destination)?.is_dir()
                    && destination.canonicalize()?.file_name() == destination.file_name(),
                "plugin installation folder already in use"
            );
        }
        let backup_dir = self.backup_dir(&plan.folder);
        if had_destination {
            if let Some(parent) = backup_dir.parent() {
                fs::create_dir_all(parent)?;
            }
            if backup_dir.exists() {
                fs::remove_dir_all(&backup_dir)?;
            }
        }

        // Stop and release the old runtime before renaming its directory. The
        // replacement is intentionally loaded only after the staged directory
        // reaches its final location.
        let mut old_plugin = self.plugins.remove(old_name);
        if let Some(plugin) = old_plugin.as_mut() {
            plugin.stop().await;
        }
        drop(old_plugin);

        // 运行时停止后再核对数据归属，取消授权时恢复原实例。
        plan.storage.kv().wait_idle().await;
        let access = match plan.needs_consent() {
            Ok(true) => self.confirm_storage_access(old_name).await,
            Ok(false) => Ok(()),
            Err(err) => Err(err),
        };
        if let Err(err) = access {
            self.restore_plugin_after_swap_failure(old_name, &destination, previous_state)
                .await?;
            return Err(err);
        }

        if had_destination {
            if let Err(err) = fs::rename(&destination, &backup_dir) {
                let _ = fs::remove_dir_all(staging_dir);
                let restore = self
                    .restore_plugin_after_swap_failure(old_name, &destination, previous_state)
                    .await;
                return match restore {
                    Ok(()) => Err(err).with_context(|| {
                        format!(
                            "failed to backup plugin directory {} to {}",
                            destination.display(),
                            backup_dir.display()
                        )
                    }),
                    Err(restore_err) => Err(anyhow!(
                        "failed to backup plugin directory {} to {}: {}; restore failed: {}",
                        destination.display(),
                        backup_dir.display(),
                        err,
                        restore_err
                    )),
                };
            }
        }

        // 新包就位前不加载组件，避免占用待改名的文件。
        if let Err(err) = fs::rename(staging_dir, &destination) {
            let rollback = self
                .rollback_plugin_swap(
                    old_name,
                    &destination,
                    staging_dir,
                    &backup_dir,
                    had_destination,
                    previous_state,
                )
                .await;
            return match rollback {
                Ok(()) => {
                    self.emit_current_plugin_state(old_name, "rollback");
                    Err(anyhow!("failed to activate plugin '{}': {err}", name))
                }
                Err(rollback_err) => Err(anyhow!(
                    "failed to activate plugin '{}': {}; rollback failed: {}",
                    name,
                    err,
                    rollback_err
                )),
            };
        }

        // Load the component only after the staged directory has reached its
        // final location. This avoids Windows rename failures caused by the
        // component mapping still referencing a file under the staging path.
        let mut new_plugin = match self
            .load_plugin_from_path(destination.clone(), Some(plan.storage.clone()))
            .await
        {
            Ok(plugin) => plugin,
            Err(err) => {
                let rollback = self
                    .rollback_plugin_swap(
                        old_name,
                        &destination,
                        staging_dir,
                        &backup_dir,
                        had_destination,
                        previous_state,
                    )
                    .await;
                return match rollback {
                    Ok(()) => {
                        self.emit_current_plugin_state(old_name, "rollback");
                        Err(anyhow!("failed to load plugin '{}': {}", name, err))
                    }
                    Err(rollback_err) => Err(anyhow!(
                        "failed to load plugin '{}': {}; rollback failed: {}",
                        name,
                        err,
                        rollback_err
                    )),
                };
            }
        };

        let should_start = previous_state
            .map(|(was_loaded, was_disabled)| was_loaded && !was_disabled)
            .unwrap_or(true);
        let should_remain_disabled = previous_state
            .map(|(_, was_disabled)| was_disabled)
            .unwrap_or(false);

        // 新实例启动和归属表写入均完成后，发布更新事件。
        let started = if should_start {
            new_plugin.run().await
        } else {
            new_plugin.state.disabled = should_remain_disabled;
            new_plugin.state.loaded = false;
            Ok(())
        };
        if let Err(err) = started.and_then(|_| service.commit(plan)) {
            new_plugin.stop().await;
            drop(new_plugin);
            self.rollback_plugin_swap(
                old_name,
                &destination,
                staging_dir,
                &backup_dir,
                had_destination,
                previous_state,
            )
            .await
            .with_context(|| format!("plugin '{name}' activation failed: {err}"))?;
            self.emit_current_plugin_state(old_name, "rollback");
            return Err(err).with_context(|| format!("failed to activate plugin '{name}'"));
        }

        // 保留重命名前的启用状态，清除旧名称的禁用记录。
        if old_name != name {
            self.set_plugin_disabled_persisted(old_name, false).await;
            self.set_plugin_disabled_persisted(&name, should_remain_disabled)
                .await;
            self.emit_plugin_changed(old_name, "removed", None, false, true);
        }
        let action = if previous_state.is_some() || had_destination {
            "updated"
        } else {
            "installed"
        };
        self.plugins.insert(name.clone(), new_plugin);

        if backup_dir.exists() {
            if let Err(err) = fs::remove_dir_all(&backup_dir) {
                log::warn!(
                    "[plugin:{}] failed to remove old plugin backup {}: {err}",
                    name,
                    backup_dir.display()
                );
            }
        }
        if action == "installed" {
            self.set_plugin_disabled_persisted(&name, false).await;
        }
        self.emit_current_plugin_state(&name, action);
        Ok(())
    }

    fn emit_current_plugin_state(&self, name: &str, action: &str) {
        if let Some(plugin) = self.plugins.get(name) {
            self.emit_plugin_changed(
                name,
                action,
                Some(plugin.manifest.version.as_str()),
                plugin.state.loaded,
                plugin.state.disabled,
            );
        } else {
            self.emit_plugin_changed(name, action, None, false, true);
        }
    }

    pub async fn add_from_dir(&mut self, name: &str, path: &Path) -> Result<()> {
        self.add_from_source(name, path, None).await
    }

    pub async fn add_from_source(
        &mut self,
        _name: &str,
        path: &Path,
        source: Option<String>,
    ) -> Result<()> {
        if !path.is_dir() {
            return Err(anyhow!("source path is not a directory"));
        }
        let manifest = PluginManifest::load_from_dir(path)?;
        let staging_dir = self.create_staging_dir(&manifest.name)?;
        if let Err(err) = copy_dir_recursive(path, &staging_dir) {
            let _ = fs::remove_dir_all(&staging_dir);
            return Err(err);
        }
        let name = manifest.name.clone();
        self.activate_staged_plugin(manifest.name, staging_dir, source)
            .await
            .inspect_err(|err| log::error!("[plugin:{}] Failed to install: {err:#}", name))
    }

    pub async fn add_from_abp<F>(
        &mut self,
        _name: &str,
        path: &Path,
        mut on_progress: F,
    ) -> Result<String>
    where
        F: FnMut(f32) + Send,
    {
        let package_raw = tokio::fs::read(path).await?;
        if (package_raw.len() as u64) > MAX_PLUGIN_PACKAGE_BYTES {
            return Err(anyhow!(
                "plugin package is too large: {} bytes (limit {} bytes)",
                package_raw.len(),
                MAX_PLUGIN_PACKAGE_BYTES
            ));
        }
        on_progress(0.1);
        let manifest = resolve_manifest_from_abp(&package_raw)?;
        let staging_dir = self.create_staging_dir(&manifest.name)?;
        if let Err(err) =
            extract_abp_to_dir(&package_raw, &staging_dir, |p| on_progress(0.1 + p * 0.8))
        {
            let _ = fs::remove_dir_all(&staging_dir);
            return Err(err);
        }
        let installed_name = manifest.name.clone();
        self.activate_staged_plugin(manifest.name, staging_dir, None)
            .await
            .inspect_err(|err| {
                log::error!("[plugin:{}] Failed to install: {err:#}", installed_name)
            })?;
        on_progress(1.0);
        Ok(installed_name)
    }

    pub async fn enable(&mut self, name: &String) -> bool {
        log::info!("[plugin:{}] Enable requested", name);
        self.updated = true;
        let mut changed = false;
        if let Some(plugin) = self.plugins.get_mut(name) {
            if plugin.state.loaded && !plugin.state.disabled {
                log::info!("[plugin:{}] Already enabled", name);
                changed = true;
            } else {
                plugin.state.disabled = false;

                match plugin.run().await {
                    Ok(()) => {
                        log::info!("Enable successful");
                        changed = true;
                    }
                    Err(err) => {
                        log::error!("[plugin:{}] Failed to start: {err}", name);
                        plugin.stop().await;
                    }
                }
            }
        }

        if changed {
            self.set_plugin_disabled_persisted(name, false).await;
            if let Some(plugin) = self.plugins.get(name) {
                self.emit_plugin_changed(
                    name,
                    "enabled",
                    Some(plugin.manifest.version.as_str()),
                    plugin.state.loaded,
                    plugin.state.disabled,
                );
            }
            return true;
        }
        false
    }

    async fn take_plugin_for_cleanup(
        &mut self,
        plugin_name: &str,
    ) -> Option<(PathBuf, PluginManifest)> {
        match self.plugins.remove(plugin_name) {
            Some(mut plugin) => {
                plugin.stop().await;
                Some((plugin.path, plugin.manifest))
            }
            None => None,
        }
    }

    /// 已加载且未停用的插件（按名字排序）。
    pub fn active_runtimes(&self) -> Vec<(String, crate::plugin::PluginRuntime)> {
        let mut active = self
            .plugins
            .iter()
            .filter(|(_, plugin)| plugin.state.loaded && !plugin.state.disabled)
            .map(|(name, plugin)| (name.clone(), plugin.runtime.clone()))
            .collect::<Vec<_>>();
        active.sort_by(|left, right| left.0.cmp(&right.0));
        active
    }

    /// 监听了这台设备上这个快应用的插件。投递本身不在这里做——插件处理一条消息可能要等完
    /// 一次 HTTP 请求，不能占着管理器的命令队列（见 `interconnect_link`）。
    pub async fn interconnect_receivers(
        &self,
        addr: &str,
        pkg_name: &str,
    ) -> Vec<(String, crate::plugin::PluginRuntime)> {
        let mut matched = Vec::new();
        for (name, runtime) in self.active_runtimes() {
            if runtime.matches_interconnect(addr, pkg_name).await {
                matched.push((name, runtime));
            }
        }
        matched
    }

    /// 每个插件在这台设备上监听的快应用包名（去重）。
    pub async fn interconnect_packages_for(&self, addr: &str) -> Vec<String> {
        let mut packages = Vec::new();
        for (_, runtime) in self.active_runtimes() {
            for pkg in runtime.interconnect_packages_for(addr).await {
                if !packages.contains(&pkg) {
                    packages.push(pkg);
                }
            }
        }
        packages
    }

    /// 设备上的 Canopus 模块发来一条消息：交给监听了该设备该模块的 Level 4 插件。
    pub async fn dispatch_canopus_connect_message(
        &mut self,
        addr: &str,
        module: &str,
        payload: corelib::device::canopus::connect::ConnectPayload,
    ) {
        let mut active_plugins = self
            .plugins
            .iter()
            .filter(|(_, plugin)| plugin.state.loaded && !plugin.state.disabled)
            .map(|(name, plugin)| (name.clone(), plugin.runtime.clone()))
            .collect::<Vec<_>>();
        active_plugins.sort_by(|left, right| left.0.cmp(&right.0));

        for (name, runtime) in active_plugins {
            if !runtime.matches_canopus_connect(addr, module).await {
                continue;
            }
            // 只入队，不等插件处理完：慢插件不能拖住管理器锁，也不能挡住别的消息。
            if let Err(err) = runtime
                .dispatch_canopus_connect_message(addr.to_string(), module.to_string(), payload.clone())
                .await
            {
                log::error!("[plugin:{name}] Failed to deliver canopusconnect message: {err}");
            }
        }
    }

    pub async fn dispatch_transport_packet(
        &mut self,
        addr: &str,
        channel_id: u32,
        protobuf_type_id: Option<u32>,
        protobuf_packet_id: Option<u32>,
        payload: Vec<u8>,
    ) {
        crate::transport_runtime::fulfill_request_waiters(
            addr,
            channel_id,
            protobuf_type_id,
            protobuf_packet_id,
            &payload,
        );

        let mut active_plugins = self
            .plugins
            .iter()
            .filter(|(_, plugin)| plugin.state.loaded && !plugin.state.disabled)
            .map(|(name, plugin)| (name.clone(), plugin.runtime.clone()))
            .collect::<Vec<_>>();
        active_plugins.sort_by(|left, right| left.0.cmp(&right.0));

        let mut matched = Vec::new();
        for (name, runtime) in active_plugins {
            if runtime
                .matches_transport(addr, channel_id, protobuf_type_id)
                .await
            {
                matched.push((name, runtime));
            }
        }

        if matched.is_empty() {
            return;
        }

        let payload_base64 = BASE64_STANDARD.encode(&payload);
        log::debug!(
            "[pluginsystem] transport dispatch addr={} channel={} -> {} receiver(s)",
            addr,
            channel_id,
            matched.len()
        );

        let mut handles = Vec::with_capacity(matched.len());
        for (name, runtime) in matched {
            let payload = payload_base64.clone();
            handles.push(tokio::spawn(async move {
                if let Err(err) = runtime.dispatch_transport_packet(payload).await {
                    log::error!(
                        "[plugin:{}] Failed to deliver transport packet: {err}",
                        name
                    );
                }
            }));
        }

        for handle in join_all(handles).await {
            if let Err(err) = handle {
                log::error!("[pluginsystem] transport dispatch task panicked: {err}");
            }
        }
    }

    pub async fn disable(&mut self, name: &String) -> bool {
        log::info!("[plugin:{}] Disable requested", name);
        self.updated = true;
        let changed = if let Some(plugin) = self.plugins.get_mut(name) {
            plugin.stop().await;
            log::info!("Disable successful");
            true
        } else {
            false
        };

        if changed {
            self.set_plugin_disabled_persisted(name, true).await;
            if let Some(plugin) = self.plugins.get(name) {
                self.emit_plugin_changed(
                    name,
                    "disabled",
                    Some(plugin.manifest.version.as_str()),
                    plugin.state.loaded,
                    plugin.state.disabled,
                );
            }
            true
        } else {
            false
        }
    }

    pub fn plugin_storage(&self, name: &str) -> Result<PluginStorage> {
        let plugin = self.plugins.get(name).context("plugin not found")?;
        Ok(plugin.storage.clone())
    }

    pub async fn clear_storage(&mut self, name: &str, cache_only: bool) -> Result<()> {
        let plugin = self.plugins.get_mut(name).context("plugin not found")?;
        let was_running = plugin.state.loaded && !plugin.state.disabled;
        if was_running {
            plugin.stop().await;
        }
        let cleared = plugin.storage.clear(cache_only, false).await;
        if was_running {
            let started = plugin.run().await;
            if started.is_err() {
                plugin.stop().await;
            }
            self.emit_current_plugin_state(name, "reloaded");
            started.context("failed to restart plugin after clearing storage")?;
        }
        cleared
    }

    pub async fn remove(&mut self, name: &String) -> bool {
        self.remove_with_storage(name, false)
            .await
            .unwrap_or_else(|err| {
                log::error!("[plugin:{name}] failed to uninstall: {err}");
                false
            })
    }

    pub async fn remove_with_storage(&mut self, name: &str, keep_data: bool) -> Result<bool> {
        let Some(plugin) = self.plugins.get(name) else {
            return Ok(false);
        };
        let folder = plugin
            .path
            .file_name()
            .and_then(|s| s.to_str())
            .context("invalid plugin folder")?
            .to_owned();
        self.remove_folder(&folder, keep_data).await
    }

    // 启动失败的插件可能没有可用的 manifest，卸载时仅按已登记的目录查找数据。
    pub async fn remove_folder(&mut self, folder: &str, keep_data: bool) -> Result<bool> {
        StorageService::validate_folder(folder)?;
        let root = self.plugin_root.canonicalize()?;
        let path = root.join(folder);
        if !path.try_exists()? {
            return Ok(false);
        }
        let target = path.canonicalize()?;
        anyhow::ensure!(
            target.parent() == Some(root.as_path())
                && target.file_name().and_then(|s| s.to_str()) == Some(folder)
                && fs::symlink_metadata(&path)?.is_dir(),
            "invalid plugin folder"
        );
        let mut service = self.storage_service()?;
        let name = self
            .plugins
            .values()
            .find(|plugin| plugin.path.file_name() == target.file_name())
            .map(|plugin| plugin.manifest.name.clone())
            .or_else(|| service.name_for_folder(folder).map(str::to_owned))
            .unwrap_or_else(|| folder.to_owned());
        let mut version = None;
        if self
            .plugins
            .get(&name)
            .is_some_and(|plugin| plugin.path.file_name() == target.file_name())
        {
            if let Some((path, manifest)) = self.take_plugin_for_cleanup(&name).await {
                if let Err(err) = purge_precompiled_component(&path, &manifest) {
                    log::warn!("[plugin:{name}] failed to purge precompiled artifacts: {err}");
                }
                version = Some(manifest.version);
            }
        }
        self.updated = true;
        fs::remove_dir_all(&target)?;
        let cleanup = service.uninstall(folder, keep_data).await;
        self.set_plugin_disabled_persisted(&name, false).await;
        self.emit_plugin_changed(&name, "removed", version.as_deref(), false, true);
        cleanup?;
        Ok(true)
    }

    pub async fn load_from_dir(&mut self) -> Result<Vec<String>> {
        fs::create_dir_all(&self.plugin_root)?;
        self.recover_auxiliary_dirs()?;
        let mut errors = Vec::new();

        for entry in fs::read_dir(&self.plugin_root)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                crate::wait_for_plugin_initialization_slot().await;
                if let Err(e) = self.add(&path).await {
                    let detail =
                        format!("Failed to load plugin from {}: {e}", path.to_string_lossy());
                    log::error!("{detail}");
                    let label = path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or("unknown-plugin");
                    self.emit_progress(label, "error", Some(detail.clone()));
                    errors.push(detail);
                }
            }
        }
        crate::wait_for_plugin_initialization_slot().await;
        let disabled_map = self.load_disabled_map().await;
        for (name, plugin) in self.plugins.iter_mut() {
            let disabled = disabled_map.get(name).copied().unwrap_or(false);
            if disabled {
                plugin.state.disabled = true;
            }
        }
        errors.extend(self.start_all().await);
        Ok(errors)
    }

    pub fn set_plugin_data<F>(&mut self, name: &str, f: F) -> Result<()>
    where
        F: FnOnce(&mut PluginData),
    {
        if let Some(plugin) = self.plugins.get_mut(name) {
            f(&mut plugin.data);
            Ok(())
        } else {
            Err(corelib::anyhow_site!("Plugin '{}' not found", name))
        }
    }

    pub fn get(&mut self, name: &str) -> Option<&mut Plugin> {
        self.plugins.get_mut(name)
    }

    pub async fn list_cards(&self) -> Vec<CardRegistration> {
        let mut cards = Vec::new();
        for plugin in self.plugins.values() {
            cards.extend(plugin.runtime.list_cards().await);
        }
        cards
    }

    pub async fn list_providers(&self) -> Vec<RegisteredProviderDescriptor> {
        let mut providers = Vec::new();
        let mut seen = HashSet::new();
        let mut active_plugins = self
            .plugins
            .iter()
            .filter(|(_, plugin)| plugin.state.loaded && !plugin.state.disabled)
            .map(|(name, plugin)| (name.clone(), plugin.runtime.clone()))
            .collect::<Vec<_>>();
        active_plugins.sort_by(|left, right| left.0.cmp(&right.0));

        for (plugin_name, runtime) in active_plugins {
            for registration in runtime.list_providers().await {
                if !seen.insert(registration.name.clone()) {
                    log::warn!(
                        "[pluginsystem] duplicate provider registration ignored: provider={}, plugin={}",
                        registration.name,
                        plugin_name
                    );
                    continue;
                }

                providers.push(RegisteredProviderDescriptor {
                    name: registration.name,
                    plugin_name: plugin_name.clone(),
                    provider_type: Self::provider_type_label(&registration.provider_type)
                        .to_string(),
                });
            }
        }

        providers
    }

    pub async fn call_provider_action(&self, provider_name: &str, payload: String) -> Result<()> {
        let mut active_plugins = self
            .plugins
            .iter()
            .filter(|(_, plugin)| plugin.state.loaded && !plugin.state.disabled)
            .map(|(name, plugin)| (name.clone(), plugin.runtime.clone()))
            .collect::<Vec<_>>();
        active_plugins.sort_by(|left, right| left.0.cmp(&right.0));

        let mut matches = Vec::new();
        for (plugin_name, runtime) in active_plugins {
            if runtime
                .list_providers()
                .await
                .into_iter()
                .any(|registration| registration.name == provider_name)
            {
                matches.push((plugin_name, runtime));
            }
        }

        if matches.len() > 1 {
            log::warn!(
                "[pluginsystem] provider '{}' is registered by multiple plugins; using '{}'",
                provider_name,
                matches[0].0
            );
        }

        let Some((plugin_name, runtime)) = matches.into_iter().next() else {
            return Err(anyhow!("Plugin provider '{}' not found", provider_name));
        };

        runtime
            .dispatch_provider_action(payload)
            .await
            .with_context(|| {
                format!(
                    "Plugin provider action failed. provider={}, plugin={}",
                    provider_name, plugin_name
                )
            })
    }

    pub fn list(&self) -> Vec<PluginManifest> {
        let plugs = self
            .plugins
            .values()
            .map(|pl| pl.manifest.clone())
            .collect();

        match serde_json::to_string(&plugs) {
            Ok(s) => log::info!("Get plugin list: {}", s),
            Err(e) => log::error!("Serialize plugin list failed: {}", e),
        }
        plugs
    }

    pub fn is_updated(&self) -> bool {
        self.updated
    }
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    if !dst.exists() {
        fs::create_dir_all(dst)?;
    }
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let entry_path = entry.path();
        let target_path = dst.join(entry.file_name());
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            copy_dir_recursive(&entry_path, &target_path)?;
        } else if file_type.is_file() {
            if let Some(parent) = target_path.parent() {
                if !parent.exists() {
                    fs::create_dir_all(parent)?;
                }
            }
            fs::copy(&entry_path, &target_path)?;
        }
    }
    Ok(())
}

fn extract_abp_to_dir<F>(
    package_raw: &[u8],
    destination: &Path,
    mut on_progress: F,
) -> Result<()>
where
    F: FnMut(f32),
{
    fs::create_dir_all(destination)?;
    let reader = Cursor::new(package_raw);
    let mut archive = ZipArchive::new(reader)?;
    let total = archive.len();
    if total > MAX_PLUGIN_PACKAGE_FILES {
        return Err(anyhow!(
            "plugin package contains too many files: {} (limit {})",
            total,
            MAX_PLUGIN_PACKAGE_FILES
        ));
    }
    let mut seen_paths = HashSet::new();
    let mut unpacked_bytes = 0u64;

    for i in 0..total {
        let mut file = archive.by_index(i)?;
        let relative_path = file.mangled_name()?;
        let outpath = destination.join(&relative_path);
        if !outpath.starts_with(destination) {
            return Err(anyhow!(
                "plugin package contains an unsafe path: {}",
                file.name()?
            ));
        }
        if !seen_paths.insert(outpath.clone()) {
            return Err(anyhow!(
                "plugin package contains a duplicate path: {}",
                file.name()?
            ));
        }
        unpacked_bytes = unpacked_bytes.saturating_add(file.size());
        if unpacked_bytes > MAX_PLUGIN_UNPACKED_BYTES {
            return Err(anyhow!(
                "plugin package expands beyond the limit of {} bytes",
                MAX_PLUGIN_UNPACKED_BYTES
            ));
        }

        if file.name()?.ends_with('/') {
            fs::create_dir_all(&outpath)?;
        } else {
            if let Some(parent) = outpath.parent() {
                fs::create_dir_all(parent)?;
            }
            let mut outfile = File::create(&outpath)?;
            std::io::copy(&mut file, &mut outfile)?;
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Some(mode) = file.unix_mode() {
                fs::set_permissions(&outpath, fs::Permissions::from_mode(mode))?;
            }
        }

        if total > 0 {
            on_progress((i + 1) as f32 / total as f32);
        }
    }

    Ok(())
}

fn resolve_manifest_from_abp(package_raw: &[u8]) -> Result<PluginManifest> {
    let reader = Cursor::new(package_raw);
    let mut archive = ZipArchive::new(reader)?;

    for i in 0..archive.len() {
        let mut file = archive.by_index(i)?;
        if file.name()?.ends_with('/') {
            continue;
        }

        let file_name = file.mangled_name()?;
        let is_manifest = file_name
            .file_name()
            .and_then(|name| name.to_str())
            .map(|name| name.eq_ignore_ascii_case("manifest.json"))
            .unwrap_or(false);
        if !is_manifest {
            continue;
        }

        let mut data = String::new();
        file.read_to_string(&mut data)?;
        let manifest: PluginManifest = serde_json::from_str(&data)
            .context("Failed to resolve plugin manifest from plugin package")?;
        manifest.validate(std::path::Path::new("manifest.json (plugin package)"))?;
        return Ok(manifest);
    }

    Err(anyhow!("manifest.json not found in plugin package"))
}
