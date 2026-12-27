use std::collections::{HashMap, hash_map::DefaultHasher};
use std::fs::{self, File};
use std::hash::{Hash, Hasher};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{
    Arc, Mutex as StdMutex, OnceLock, Weak,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::task::{Context as TaskContext, Poll};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use corelib::device::xiaomi::packet::v2::layer2::L2Channel;
use frontbridge::runtime::AppHandle;
use hex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tauri::Emitter;
use tokio::io::AsyncWrite;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use wasmtime::component::{Component, FutureConsumer, Linker, Source};
use wasmtime::{Config, Engine, Store, StoreContextMut};
use wasmtime_wasi::cli::{IsTerminal, StdoutStream};
use wasmtime_wasi::{DirPerms, FilePerms, WasiCtx, WasiCtxBuilder, p2};

use crate::api::host::PluginCtx;
use crate::bindings::{PsysWorld, astrobox::psys_host, exports::astrobox::psys_plugin};
use crate::bindings_v3::{PsysWorldV3, exports::astrobox::psys_plugin::event_v3 as psys_plugin_v3};
use crate::manifest::PluginManifest;
use crate::storage::PluginStorage;
use crate::{PLUGINSYSTEM_PROGRESS_EVENT, PluginSystemProgressPayload};

const PLUGIN_EPOCH_TICKS_PER_CALL: u64 = 300;
const PLUGIN_EPOCH_TICK_INTERVAL: Duration = Duration::from_millis(100);
// A generation is global rather than per plugin name, so an old runtime can
// never be mistaken for a replacement runtime after a hot reload.
static NEXT_PLUGIN_GENERATION: AtomicU64 = AtomicU64::new(1);
type EpochEngineEntry = (Engine, Weak<()>);

static EPOCH_ENGINE_REGISTRY: OnceLock<(StdMutex<Vec<EpochEngineEntry>>, std::sync::Condvar)> =
    OnceLock::new();
static EPOCH_TICKER_STARTED: OnceLock<()> = OnceLock::new();

fn epoch_engine_registry() -> &'static (StdMutex<Vec<EpochEngineEntry>>, std::sync::Condvar) {
    EPOCH_ENGINE_REGISTRY.get_or_init(|| (StdMutex::new(Vec::new()), std::sync::Condvar::new()))
}

fn register_epoch_engine(engine: &Engine) -> Arc<()> {
    let owner = Arc::new(());
    let (lock, cv) = epoch_engine_registry();
    {
        let mut entries = lock.lock().unwrap_or_else(|poison| poison.into_inner());
        entries.push((engine.clone(), Arc::downgrade(&owner)));
        cv.notify_one();
    }

    EPOCH_TICKER_STARTED.get_or_init(|| {
        let _ = thread::Builder::new()
            .name("astrobox-psys-epoch".into())
            .spawn(|| {
                let (lock, cv) = epoch_engine_registry();
                loop {
                    let mut entries = lock.lock().unwrap_or_else(|poison| poison.into_inner());
                    entries.retain(|(_, owner)| owner.strong_count() > 0);
                    if entries.is_empty() {
                        // 无插件运行时彻底休眠，零空载唤醒。
                        drop(cv.wait(entries));
                        continue;
                    }
                    drop(entries);
                    thread::sleep(PLUGIN_EPOCH_TICK_INTERVAL);
                    let mut entries = lock.lock().unwrap_or_else(|poison| poison.into_inner());
                    entries.retain(|(engine, owner)| {
                        if owner.strong_count() == 0 {
                            false
                        } else {
                            engine.increment_epoch();
                            true
                        }
                    });
                }
            });
    });

    owner
}

pub struct PluginState {
    pub disabled: bool,
    pub loaded: bool,
}

impl Default for PluginState {
    fn default() -> Self {
        Self {
            disabled: false,
            loaded: false,
        }
    }
}

#[derive(Default)]
pub struct PluginData {
    pub metadata: HashMap<String, String>,
}

#[derive(Debug, Clone)]
pub struct TransportRecvRegistration {
    pub addr: String,
    pub filter: psys_host::register::TransportRecvFiler,
}

#[derive(Debug, Clone)]
pub struct InterconnectRecvRegistration {
    pub addr: String,
    pub pkg_name: String,
}

/// 插件对某台设备上某个 Canopus 模块的监听。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanopusListenRegistration {
    pub addr: String,
    pub module: String,
}

#[derive(Debug, Clone)]
pub struct ProviderRegistration {
    pub name: String,
    pub provider_type: psys_host::register::ProviderType,
}

#[derive(Debug, Clone)]
pub struct CardRegistration {
    pub card_type: psys_host::register::CardType,
    pub id: String,
    pub name: String,
}

#[derive(Default)]
pub struct PluginRegisterState {
    transport_recv: Mutex<Vec<TransportRecvRegistration>>,
    interconnect_recv: Mutex<Vec<InterconnectRecvRegistration>>,
    canopus_listen: Mutex<Vec<CanopusListenRegistration>>,
    /// 最近被用户/策略批准过的 CanopusConnect 操作（权限 + 设备 + 模块），见 [`Self::permission_fresh`]。
    permission_grants: StdMutex<HashMap<String, Instant>>,
    /// 插件导出了 `astrobox:psys-plugin-v4/canopusconnect`（每次启动由 driver 判定）。
    canopus_export: AtomicBool,
    /// 插件导出了 `astrobox:psys-plugin-v4/resource-install`（每次启动由 driver 判定）。
    resource_export: AtomicBool,
    providers: Mutex<Vec<ProviderRegistration>>,
    cards: Mutex<Vec<CardRegistration>>,
    deeplink_registered: Mutex<bool>,
    timers: StdMutex<HashMap<u64, JoinHandle<()>>>,
    next_timer_id: AtomicU64,
}

impl PluginRegisterState {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn register_transport_recv(&self, registration: TransportRecvRegistration) {
        let mut guard = self.transport_recv.lock().await;
        if !guard.iter().any(|existing| {
            existing.addr == registration.addr
                && existing.filter.xiaomi_vela_v5_channel_id
                    == registration.filter.xiaomi_vela_v5_channel_id
                && existing.filter.xiaomi_vela_v5_protobuf_typeid
                    == registration.filter.xiaomi_vela_v5_protobuf_typeid
        }) {
            guard.push(registration);
        }
    }

    /// 登记一条 Interconnect 监听；已有同样的则返回 false。
    pub async fn register_interconnect_recv(
        &self,
        registration: InterconnectRecvRegistration,
    ) -> bool {
        let mut guard = self.interconnect_recv.lock().await;
        if guard.iter().any(|existing| {
            existing.pkg_name == registration.pkg_name
                && crate::interconnect_link::same_device_addr(&existing.addr, &registration.addr)
        }) {
            return false;
        }
        guard.push(registration);
        true
    }

    /// 登记一条监听；已有则返回 false。
    pub async fn add_canopus_listen(&self, registration: CanopusListenRegistration) -> bool {
        let mut guard = self.canopus_listen.lock().await;
        if guard.contains(&registration) {
            return false;
        }
        guard.push(registration);
        true
    }

    /// 去掉一条监听；原本就没有则返回 false。
    pub async fn remove_canopus_listen(&self, addr: &str, module: &str) -> bool {
        let mut guard = self.canopus_listen.lock().await;
        let before = guard.len();
        guard.retain(|reg| reg.addr != addr || reg.module != module);
        guard.len() != before
    }

    pub fn set_canopus_export(&self, exported: bool) {
        self.canopus_export.store(exported, Ordering::Release);
    }

    pub fn has_canopus_export(&self) -> bool {
        self.canopus_export.load(Ordering::Acquire)
    }

    pub fn set_resource_export(&self, exported: bool) {
        self.resource_export.store(exported, Ordering::Release);
    }

    pub fn has_resource_export(&self) -> bool {
        self.resource_export.load(Ordering::Acquire)
    }

    /// 一次批准有效这么久：导入一首歌要发上千条消息，每条都绕一圈前端询问会把传输速度压在
    /// 前端往返上；撤销授权最迟也在这段时间之后对正在运行的插件生效。
    const PERMISSION_TTL: Duration = Duration::from_secs(30);

    /// `key` 在 [`Self::PERMISSION_TTL`] 内被批准过吗。只缓存“批准”，拒绝每次都重新问。
    pub fn permission_fresh(&self, key: &str) -> bool {
        let mut grants = self.permission_grants.lock().unwrap_or_else(|e| e.into_inner());
        match grants.get(key) {
            Some(at) if at.elapsed() < Self::PERMISSION_TTL => true,
            Some(_) => {
                grants.remove(key);
                false
            }
            None => false,
        }
    }

    pub fn remember_permission(&self, key: String) {
        let mut grants = self.permission_grants.lock().unwrap_or_else(|e| e.into_inner());
        grants.retain(|_, at| at.elapsed() < Self::PERMISSION_TTL);
        grants.insert(key, Instant::now());
    }

    pub async fn register_provider(&self, registration: ProviderRegistration) {
        let mut guard = self.providers.lock().await;
        guard.retain(|existing| existing.name != registration.name);
        guard.push(registration);
    }

    pub async fn register_card(&self, registration: CardRegistration) {
        let mut guard = self.cards.lock().await;
        guard.retain(|existing| {
            existing.id != registration.id || existing.card_type != registration.card_type
        });
        guard.push(registration);
    }

    pub async fn list_cards(&self) -> Vec<CardRegistration> {
        self.cards.lock().await.clone()
    }

    pub async fn list_providers(&self) -> Vec<ProviderRegistration> {
        self.providers.lock().await.clone()
    }

    pub async fn try_register_deeplink(&self) -> bool {
        let mut guard = self.deeplink_registered.lock().await;
        if *guard {
            false
        } else {
            *guard = true;
            true
        }
    }

    pub async fn is_deeplink_registered(&self) -> bool {
        *self.deeplink_registered.lock().await
    }

    pub fn next_timer_id(&self) -> u64 {
        self.next_timer_id.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub fn insert_timer(&self, id: u64, handle: JoinHandle<()>) {
        let mut guard = self
            .timers
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        guard.insert(id, handle);
    }

    pub fn remove_timer(&self, id: u64) -> Option<JoinHandle<()>> {
        let mut guard = self
            .timers
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        guard.remove(&id)
    }

    pub fn clear_timer(&self, id: u64) -> bool {
        if let Some(handle) = self.remove_timer(id) {
            handle.abort();
            true
        } else {
            false
        }
    }

    pub fn clear_all_timers(&self) {
        let mut guard = self
            .timers
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        for (_, handle) in guard.drain() {
            handle.abort();
        }
    }

    pub async fn reset_runtime_state(&self) {
        self.transport_recv.lock().await.clear();
        self.interconnect_recv.lock().await.clear();
        self.canopus_export.store(false, Ordering::Release);
        self.resource_export.store(false, Ordering::Release);
        // 设备那边的监听按插件计数，插件停了就要放掉；不等设备应答，免得拖慢停止。
        let listens = std::mem::take(&mut *self.canopus_listen.lock().await);
        if !listens.is_empty() {
            tokio::spawn(async move {
                for listen in listens {
                    if let Err(err) =
                        corelib::device::canopus::connect::unsubscribe(&listen.addr, &listen.module)
                            .await
                    {
                        log::debug!(
                            "[pluginsystem] canopusconnect unlisten '{}' on {} failed: {err}",
                            listen.module,
                            listen.addr
                        );
                    }
                }
            });
        }
        self.providers.lock().await.clear();
        self.cards.lock().await.clear();
        *self.deeplink_registered.lock().await = false;
        self.clear_all_timers();
    }
}

const PRECOMPILE_INDEX_FILE: &str = "precompiled-index.json";
const PLUGIN_STDIO_PENDING_LIMIT: usize = 8 * 1024;

static PLUGIN_EXEC_LOCK: Mutex<()> = Mutex::const_new(());

#[derive(Clone, Copy)]
pub(crate) enum PluginStdioKind {
    Stdout,
    Stderr,
}

impl PluginStdioKind {
    fn target(self) -> &'static str {
        match self {
            Self::Stdout => "pluginsystem::plugin::stdout",
            Self::Stderr => "pluginsystem::plugin::stderr",
        }
    }

    fn emit(self, plugin_name: &str, line: &str) {
        match self {
            Self::Stdout => {
                log::info!(
                    target: self.target(),
                    "[plugin:{}] {}",
                    plugin_name,
                    line
                );
            }
            Self::Stderr => {
                log::error!(
                    target: self.target(),
                    "[plugin:{}] {}",
                    plugin_name,
                    line
                );
            }
        }
    }
}

#[derive(Clone)]
pub(crate) struct PluginStdioStream {
    plugin_name: Arc<str>,
    kind: PluginStdioKind,
    pending: Arc<StdMutex<Vec<u8>>>,
}

impl PluginStdioStream {
    pub(crate) fn new(plugin_name: &str, kind: PluginStdioKind) -> Self {
        Self {
            plugin_name: Arc::from(plugin_name.to_string()),
            kind,
            pending: Arc::new(StdMutex::new(Vec::new())),
        }
    }

    fn write_chunk(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }

        let mut lines: Vec<Vec<u8>> = Vec::new();
        {
            let mut pending = self
                .pending
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            pending.extend_from_slice(bytes);

            let mut consumed = 0usize;
            for (idx, byte) in pending.iter().enumerate() {
                if *byte != b'\n' {
                    continue;
                }
                lines.push(pending[consumed..idx].to_vec());
                consumed = idx + 1;
            }
            if consumed > 0 {
                pending.drain(0..consumed);
            }

            if pending.len() > PLUGIN_STDIO_PENDING_LIMIT {
                lines.push(std::mem::take(&mut *pending));
            }
        }

        for line in lines {
            self.emit_line(&line);
        }
    }

    fn flush_pending(&self) {
        let tail = {
            let mut pending = self
                .pending
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if pending.is_empty() {
                return;
            }
            std::mem::take(&mut *pending)
        };
        self.emit_line(&tail);
    }

    fn emit_line(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let text = String::from_utf8_lossy(bytes);
        let normalized = text.trim_end_matches('\r');
        if normalized.trim().is_empty() {
            return;
        }
        self.kind.emit(self.plugin_name.as_ref(), normalized);
    }
}

impl IsTerminal for PluginStdioStream {
    fn is_terminal(&self) -> bool {
        false
    }
}

impl StdoutStream for PluginStdioStream {
    fn async_stream(&self) -> Box<dyn AsyncWrite + Send + Sync> {
        Box::new(self.clone())
    }
}

impl AsyncWrite for PluginStdioStream {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.write_chunk(buf);
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        self.flush_pending();
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        self.flush_pending();
        Poll::Ready(Ok(()))
    }
}

#[derive(Default, Serialize, Deserialize)]
struct PrecompiledIndex {
    #[serde(default)]
    entries: HashMap<String, PrecompiledRecord>,
}

#[derive(Clone, Serialize, Deserialize)]
struct PrecompiledRecord {
    wasm_sha256: String,
    engine_hash: u64,
}

#[cfg(any(target_os = "ios", target_os = "android"))]
fn configure_pulley_interpreter(config: &mut Config, reason: &str) -> Result<()> {
    let pulley_triple = if cfg!(target_pointer_width = "32") {
        if cfg!(target_endian = "big") {
            "pulley32be"
        } else {
            "pulley32"
        }
    } else if cfg!(target_endian = "big") {
        "pulley64be"
    } else {
        "pulley64"
    };

    config.target(pulley_triple).with_context(|| {
        format!(
            "failed to select Wasmtime interpreter target `{pulley_triple}` ({reason}) with moving memories"
        )
    })?;

    log::info!(
        "[pluginsystem::legacy] Wasmtime 38 configured for Pulley interpreter `{pulley_triple}` ({reason})"
    );
    Ok(())
}

#[cfg(target_os = "android")]
pub(crate) fn android_supports_jit_membarrier() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        const MEMBARRIER_CMD_QUERY: libc::c_int = 0;
        const MEMBARRIER_CMD_GLOBAL: libc::c_int = 1 << 0;
        const MEMBARRIER_CMD_PRIVATE_EXPEDITED_SYNC_CORE: libc::c_int = 1 << 5;
        const MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED_SYNC_CORE: libc::c_int = 1 << 6;

        let mask = unsafe {
            libc::syscall(libc::SYS_membarrier, MEMBARRIER_CMD_QUERY, 0 as libc::c_int)
        };
        if mask <= 0 {
            let err = std::io::Error::last_os_error();
            log::warn!(
                "[pluginsystem] Android membarrier QUERY unsupported (ret={mask}, err={err}); using Pulley interpreter mode"
            );
            return false;
        }
        let mask = mask as libc::c_int;
        let has_sync_core = (mask & MEMBARRIER_CMD_PRIVATE_EXPEDITED_SYNC_CORE) != 0
            && (mask & MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED_SYNC_CORE) != 0;
        let has_global = (mask & MEMBARRIER_CMD_GLOBAL) != 0;
        if !has_sync_core && !has_global {
            log::warn!(
                "[pluginsystem] Android membarrier mask=0x{mask:x} lacks SYNC_CORE/GLOBAL; using Pulley interpreter mode"
            );
            return false;
        }
        if has_sync_core {
            let reg = unsafe {
                libc::syscall(
                    libc::SYS_membarrier,
                    MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED_SYNC_CORE,
                    0 as libc::c_int,
                )
            };
            if reg != 0 && !has_global {
                let err = std::io::Error::last_os_error();
                log::warn!(
                    "[pluginsystem] Android membarrier SYNC_CORE register failed ({err}) and no GLOBAL fallback; using Pulley interpreter mode"
                );
                return false;
            }
        }
        log::info!(
            "[pluginsystem] Android membarrier probe passed (mask=0x{mask:x}); JIT mode enabled"
        );
        true
    })
}

#[cfg(target_os = "ios")]
fn configure_engine(config: &mut Config) -> Result<()> {
    configure_pulley_interpreter(config, "iOS runtime")?;

    const RESERVE: u64 = 128 << 20; // 128 MiB
    config
        .memory_may_move(true)
        .memory_reservation(RESERVE)
        .memory_reservation_for_growth(RESERVE);

    Ok(())
}

#[cfg(target_os = "android")]
fn configure_engine(config: &mut Config) -> Result<()> {
    if !android_supports_jit_membarrier() {
        configure_pulley_interpreter(config, "Android kernel lacks membarrier pipeline flush")?;
    }

    // 移动端统一收敛线性内存虚拟预留，避免默认 4GiB 预留拉高地址空间压力。
    const RESERVE: u64 = 128 << 20; // 128 MiB
    config
        .memory_may_move(true)
        .memory_reservation(RESERVE)
        .memory_reservation_for_growth(RESERVE);

    Ok(())
}

#[cfg(not(any(target_os = "ios", target_os = "android")))]
fn configure_engine(_config: &mut Config) -> Result<()> {
    Ok(())
}

fn shared_legacy_engine() -> Result<(Engine, Arc<()>)> {
    type RegisteredEngine = (Engine, Arc<()>);
    static ENGINE: OnceLock<Result<RegisteredEngine, String>> = OnceLock::new();
    ENGINE
        .get_or_init(|| {
            let engine = create_engine().map_err(|error| format!("{error:#}"))?;
            let owner = register_epoch_engine(&engine);
            Ok((engine, owner))
        })
        .as_ref()
        .cloned()
        .map_err(|error| anyhow::anyhow!(error.clone()))
}

impl PrecompiledIndex {
    fn load(root: &Path) -> Result<Self> {
        let path = root.join(PRECOMPILE_INDEX_FILE);
        if !path.exists() {
            return Ok(Self::default());
        }

        let data = fs::read_to_string(&path)
            .with_context(|| format!("failed to read precompile index {}", path.display()))?;

        match serde_json::from_str::<Self>(&data) {
            Ok(index) => Ok(index),
            Err(err) => {
                log::warn!(
                    "Failed to parse precompile index {}: {err}; recreating index",
                    path.display()
                );
                Ok(Self::default())
            }
        }
    }

    fn save(&self, root: &Path) -> Result<()> {
        let path = root.join(PRECOMPILE_INDEX_FILE);
        let data = serde_json::to_string_pretty(self)
            .context("failed to serialize precompile index into JSON")?;

        fs::write(&path, data)
            .with_context(|| format!("failed to persist precompile index to {}", path.display()))
    }
}

fn precompile_index_root(plugin_dir: &Path) -> PathBuf {
    plugin_dir
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| plugin_dir.to_path_buf())
}

fn precompiled_artifact_path(entry_wasm: &Path) -> PathBuf {
    entry_wasm.with_extension("cwasm")
}

fn compute_wasm_hash(path: &Path) -> Result<String> {
    let mut file = File::open(path)
        .with_context(|| format!("failed to open wasm file for hashing {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 8192];

    loop {
        let read = file
            .read(&mut buffer)
            .with_context(|| format!("failed to hash wasm file {}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }

    Ok(hex::encode(hasher.finalize()))
}

fn engine_config_hash(engine: &Engine) -> u64 {
    let mut hasher = DefaultHasher::new();
    engine.precompile_compatibility_hash().hash(&mut hasher);
    hasher.finish()
}

fn ensure_precompiled_component(
    engine: &Engine,
    plugin_dir: &Path,
    manifest: &PluginManifest,
    entry_wasm: &Path,
) -> Result<PathBuf> {
    let root = precompile_index_root(plugin_dir);
    let mut index = PrecompiledIndex::load(&root)?;

    let wasm_hash = compute_wasm_hash(entry_wasm)?;
    let engine_hash = engine_config_hash(engine);
    let key = manifest.name.clone();
    let artifact_path = precompiled_artifact_path(entry_wasm);

    let entry = index.entries.get(&key);
    let needs_recompile = entry
        .map(|cached| cached.wasm_sha256 != wasm_hash || cached.engine_hash != engine_hash)
        .unwrap_or(true)
        || !artifact_path.is_file();

    if needs_recompile {
        log::info!(
            "[plugin:{}] Precompiling wasm for faster startup...",
            manifest.name
        );
        let wasm_bytes = fs::read(entry_wasm).with_context(|| {
            format!(
                "failed to read plugin wasm component {}",
                entry_wasm.display()
            )
        })?;
        let compiled = engine.precompile_component(&wasm_bytes).with_context(|| {
            format!(
                "failed to precompile component for plugin {}",
                manifest.name
            )
        })?;

        fs::write(&artifact_path, compiled).with_context(|| {
            format!(
                "failed to write precompiled artifact for plugin {} at {}",
                manifest.name,
                artifact_path.display()
            )
        })?;

        index.entries.insert(
            key,
            PrecompiledRecord {
                wasm_sha256: wasm_hash,
                engine_hash,
            },
        );
        index.save(&root)?;
    }

    Ok(artifact_path)
}

pub(crate) fn purge_precompiled_component(
    plugin_dir: &Path,
    manifest: &PluginManifest,
) -> Result<()> {
    if manifest.api_level == 5 {
        return Ok(());
    }
    // Level 4 的产物是另一份引擎编出来的，索引和文件名都独立。
    if manifest.api_level == 4 {
        crate::v4::runtime::purge_precompiled_component(plugin_dir, manifest);
        return Ok(());
    }

    let root = precompile_index_root(plugin_dir);
    let entry_wasm = manifest.entry_wasm_path(plugin_dir);
    let artifact_path = precompiled_artifact_path(&entry_wasm);

    if artifact_path.exists() {
        if let Err(err) = fs::remove_file(&artifact_path) {
            log::warn!(
                "Failed to remove precompiled artifact {}: {err}",
                artifact_path.display()
            );
        }
    }

    let mut index = PrecompiledIndex::load(&root)?;
    if index.entries.remove(&manifest.name).is_some() {
        index.save(&root)?;
    }

    Ok(())
}

/// 仅供测试：让 v4 的冒烟测试能在同一进程里同时建两个版本的引擎。
#[cfg(test)]
pub(crate) fn create_engine_for_tests() -> Result<Engine> {
    create_engine()
}

#[test]
fn legacy_storage_import_is_optional() {
    let engine = create_engine().unwrap();
    let linker = PluginRuntime::build_linker(&engine).unwrap();
    for wat in crate::api::host::storage::test_components("psys-host") {
        let component = Component::new(&engine, wat).unwrap();
        linker.instantiate_pre(&component).unwrap();
    }
}

fn create_engine() -> Result<Engine> {
    let mut config = Config::default();
    configure_engine(&mut config)?;
    config
        .wasm_memory64(false)
        .wasm_component_model(true)
        .wasm_component_model_async(true)
        .async_support(true)
        .epoch_interruption(true);

    Engine::new(&config).context("Failed to initialize the Wasmtime engine")
}

fn load_precompiled_component(engine: &Engine, artifact_path: &Path) -> Result<Component> {
    #[cfg(target_os = "windows")]
    {
        // Wasmtime's Windows file mapping opens the artifact with
        // FILE_SHARE_READ only. Loading from bytes avoids keeping a handle to
        // the .cwasm file alive, which otherwise prevents a hot-reload rename
        // while any cloned PluginRuntime still owns the Component.
        let artifact = fs::read(artifact_path).with_context(|| {
            format!(
                "Failed to read precompiled plugin component: {}",
                artifact_path.display()
            )
        })?;
        return unsafe {
            Component::deserialize(engine, artifact).with_context(|| {
                format!(
                    "Failed to load precompiled plugin component: {}",
                    artifact_path.display()
                )
            })
        };
    }

    #[cfg(not(target_os = "windows"))]
    unsafe {
        Component::deserialize_file(engine, artifact_path).with_context(|| {
            format!(
                "Failed to load precompiled plugin component: {}",
                artifact_path.display()
            )
        })
    }
}

fn emit_pluginsystem_progress(
    app_handle: &AppHandle,
    plugin: &str,
    stage: &str,
    detail: Option<String>,
) {
    let payload = PluginSystemProgressPayload {
        plugin: plugin.to_string(),
        stage: stage.to_string(),
        detail,
    };
    if let Err(err) = app_handle.emit(PLUGINSYSTEM_PROGRESS_EVENT, &payload) {
        log::error!("Failed to emit plugin progress event: {err}");
    }
}

#[derive(Clone)]
pub struct PluginRuntime {
    name: String,
    api_level: u32,
    plugin_root: PathBuf,
    storage: PluginStorage,
    app_handle: AppHandle,
    register_state: Arc<PluginRegisterState>,
    permissions: Arc<Vec<String>>,
    generation: Arc<AtomicU64>,
    backend: Backend,
}

/// 插件按 API Level 落在哪一套 wasm 运行时上。
///
/// Level 2/3 用 wasmtime 38（`Legacy`），Level 4/5 用 wasmtime 51（`V4`）。两者不共享
/// 任何 wasmtime 类型，所以只能整体二选一，不能在同一个结构里混着放。
#[derive(Clone)]
enum Backend {
    Legacy(Arc<LegacyBackend>),
    V4(Arc<crate::v4::runtime::PluginRuntimeV4>),
}

/// Level 2/3 的后端状态。
struct LegacyBackend {
    engine: Engine,
    component: Component,
    _epoch_owner: Arc<()>,
    instance: Mutex<Option<PluginInstance>>,
}

enum PluginInstance {
    V2 {
        store: Store<PluginCtx>,
        world: PsysWorld,
    },
    V3 {
        store: Store<PluginCtx>,
        world: PsysWorldV3,
    },
}

struct DrainStringFuture;

impl<D> FutureConsumer<D> for DrainStringFuture {
    type Item = String;

    fn poll_consume(
        self: Pin<&mut Self>,
        _cx: &mut TaskContext<'_>,
        store: StoreContextMut<D>,
        mut source: Source<'_, Self::Item>,
        _finish: bool,
    ) -> Poll<Result<()>> {
        let mut value = None;
        source.read(store, &mut value)?;
        Poll::Ready(Ok(()))
    }
}

struct DrainUnitFuture;

impl<D> FutureConsumer<D> for DrainUnitFuture {
    type Item = ();

    fn poll_consume(
        self: Pin<&mut Self>,
        _cx: &mut TaskContext<'_>,
        store: StoreContextMut<D>,
        mut source: Source<'_, Self::Item>,
        _finish: bool,
    ) -> Poll<Result<()>> {
        let mut value = None;
        source.read(store, &mut value)?;
        Poll::Ready(Ok(()))
    }
}

/// Level 2/3 的事件枚举映射到 Level 4 的同名枚举。
///
/// 两边变体一一对应，派发入口统一收 v2 枚举，避免上层按 API Level 分叉。
fn map_event_type_to_v4(
    event_type: psys_plugin::event::EventType,
) -> crate::v4::bindings::exports::astrobox::psys_plugin_v4::event::EventType {
    use crate::v4::bindings::exports::astrobox::psys_plugin_v4::event::EventType as V4;
    match event_type {
        psys_plugin::event::EventType::PluginMessage => V4::PluginMessage,
        psys_plugin::event::EventType::InterconnectMessage => V4::InterconnectMessage,
        psys_plugin::event::EventType::DeviceAction => V4::DeviceAction,
        psys_plugin::event::EventType::ProviderAction => V4::ProviderAction,
        psys_plugin::event::EventType::DeeplinkAction => V4::DeeplinkAction,
        psys_plugin::event::EventType::TransportPacket => V4::TransportPacket,
        psys_plugin::event::EventType::Timer => V4::Timer,
    }
}

impl PluginRuntime {
    fn normalize_permissions(raw: &[String]) -> Vec<String> {
        raw.iter()
            .map(|permission| permission.trim().to_ascii_lowercase())
            .filter(|permission| !permission.is_empty())
            .collect()
    }

    fn emit_progress(&self, stage: &str, detail: Option<String>) {
        emit_pluginsystem_progress(&self.app_handle, &self.name, stage, detail);
    }

    fn refresh_epoch_deadline(store: &mut Store<PluginCtx>) {
        store.set_epoch_deadline(PLUGIN_EPOCH_TICKS_PER_CALL);
    }

    pub fn initialise(
        path: &Path,
        manifest: &PluginManifest,
        app_handle: AppHandle,
        mut storage: PluginStorage,
    ) -> Result<Self> {
        // 按当前安装包的清单定位入口，后续预编译只依赖该入口文件。
        if !path.exists() {
            return Err(corelib::anyhow_site!(
                "plugin directory does not exist: {}",
                path.display()
            ));
        }

        let entry_path = manifest.entry_wasm_path(path);
        if !entry_path.is_file() {
            return Err(corelib::anyhow_site!(
                "plugin entry file does not exist: {}",
                entry_path.display()
            ));
        }

        let plugin_name = manifest.name.clone();
        let register_state = Arc::new(PluginRegisterState::new());
        let permissions = Arc::new(Self::normalize_permissions(&manifest.permissions));

        // Level 4/5 使用另一份 wasmtime（51.x），引擎和预编译产物都是
        // 独立的，这里必须在最外层就分流，不能先建一个 38.x 引擎再说。
        let backend = if manifest.api_level >= 4 {
            Backend::V4(Arc::new(crate::v4::runtime::PluginRuntimeV4::initialise(
                path,
                manifest,
                app_handle.clone(),
                storage.clone(),
                Arc::clone(&register_state),
                Arc::clone(&permissions),
            )?))
        } else {
            let load_started = Instant::now();
            log::info!("[plugin:{}] Acquiring shared wasmtime 38 engine...", plugin_name);
            let (engine, epoch_owner) = shared_legacy_engine()?;

            log::info!("[plugin:{}] Ensuring precompiled component...", plugin_name);
            let artifact_path = ensure_precompiled_component(&engine, path, manifest, &entry_path)?;

            log::info!("[plugin:{}] Loading precompiled component...", plugin_name);
            let component = load_precompiled_component(&engine, &artifact_path)?;
            storage.configure_mounts(
                manifest.storage_dirs,
                component
                    .component_type()
                    .imports(&engine)
                    .map(|(name, _)| name),
            );
            log::info!(
                "[plugin:{}] Ready (api_level={}, elapsed={}ms)",
                plugin_name,
                manifest.api_level,
                load_started.elapsed().as_millis()
            );

            Backend::Legacy(Arc::new(LegacyBackend {
                engine,
                component,
                _epoch_owner: epoch_owner,
                instance: Mutex::new(None),
            }))
        };

        // 存储归属随插件绑定，运行代只在启动时分配。
        Ok(Self {
            name: plugin_name,
            api_level: manifest.api_level,
            plugin_root: path.to_path_buf(),
            storage,
            app_handle,
            register_state,
            permissions,
            generation: Arc::new(AtomicU64::new(0)),
            backend,
        })
    }

    /// 取 Level 2/3 的后端；Level 4 插件走到这里说明分派逻辑写错了。
    fn legacy(&self) -> Result<&LegacyBackend> {
        match &self.backend {
            Backend::Legacy(backend) => Ok(backend),
            Backend::V4(_) => Err(anyhow::anyhow!(
                "Plugin '{}' runs on the api level 4 runtime; legacy path is unavailable",
                self.name
            )),
        }
    }

    fn v4(&self) -> Option<&Arc<crate::v4::runtime::PluginRuntimeV4>> {
        match &self.backend {
            Backend::V4(runtime) => Some(runtime),
            Backend::Legacy(_) => None,
        }
    }

    fn build_wasi_ctx(&self) -> Result<WasiCtx> {
        self.storage.ensure_dirs()?;
        let mut builder = WasiCtxBuilder::new();
        builder.stdout(PluginStdioStream::new(&self.name, PluginStdioKind::Stdout));
        builder.stderr(PluginStdioStream::new(&self.name, PluginStdioKind::Stderr));

        // 保留首个预打开目录的顺序和权限，兼容按索引访问安装目录的插件。
        builder
            .preopened_dir(&self.plugin_root, ".", DirPerms::all(), FilePerms::all())
            .with_context(|| {
                format!(
                    "Failed to pre-open directory for plugin: {}",
                    self.plugin_root.display()
                )
            })?;
        for (guest, path) in self.storage.mounts() {
            builder
                .preopened_dir(path, guest, DirPerms::all(), FilePerms::all())
                .with_context(|| format!("Failed to pre-open plugin directory {guest}"))?;
        }

        Ok(builder.build())
    }

    fn create_store(&self, generation: u64) -> Result<Store<PluginCtx>> {
        let wasi_ctx = self.build_wasi_ctx()?;
        let mut store = Store::new(
            &self.legacy()?.engine,
            PluginCtx::new(
                wasi_ctx,
                self.app_handle.clone(),
                self.plugin_root.clone(),
                self.storage.clone(),
                self.name.clone(),
                Arc::clone(&self.register_state),
                Arc::clone(&self.permissions),
                generation,
            ),
        );
        store.limiter(|ctx| ctx.store_limits());
        store.set_epoch_deadline(PLUGIN_EPOCH_TICKS_PER_CALL);
        Ok(store)
    }

    fn build_linker(engine: &Engine) -> Result<Linker<PluginCtx>> {
        let mut linker = Linker::new(engine);
        // 新版 Rust 的 wasm32-wasip2 标准库会导入 exit-with-code。
        let mut options = p2::bindings::LinkOptions::default();
        options.cli_exit_with_code(true);
        p2::add_to_linker_with_options_async(&mut linker, &options)
            .context("Failed to register the WASI interface with Linker")?;

        wasmtime_wasi_http::add_only_http_to_linker_async(&mut linker)
            .context("Failed to register wasi-http with Linker")?;

        PsysWorld::add_to_linker::<PluginCtx, PluginCtx>(&mut linker, |ctx| ctx)
            .context("Failed to register the plugin host interface")?;
        crate::api::host::storage::PsysStorage::add_to_linker::<
            PluginCtx,
            wasmtime::component::HasSelf<PluginStorage>,
        >(&mut linker, |ctx| &mut ctx.storage)
        .context("Failed to register the plugin storage interface")?;

        Ok(linker)
    }

    pub async fn run(&self) -> Result<()> {
        // 同一插件再次启动时，旧实例的回调和注册项立即失效。
        let generation = NEXT_PLUGIN_GENERATION.fetch_add(1, Ordering::Relaxed);
        self.generation.store(generation, Ordering::Release);
        self.register_state.reset_runtime_state().await;

        if let Some(v4) = self.v4() {
            log::info!("[plugin:{}] Starting api level 4 runtime...", self.name);
            self.emit_progress("instantiate", None);
            v4.run(generation).await?;
            self.emit_progress("on_load", None);
            return Ok(());
        }

        // Level 2 和 3 共享宿主接口，包括可选的持久化存储。
        log::info!("[plugin:{}] Creating store...", self.name.clone());
        self.emit_progress("create_store", None);
        let mut store = self.create_store(generation)?;
        log::info!("[plugin:{}] Building linker...", self.name.clone());
        self.emit_progress("build_linker", None);
        let linker = Self::build_linker(&self.legacy()?.engine)?;

        log::info!("[plugin:{}] Instantiating world...", self.name.clone());
        self.emit_progress("instantiate", None);
        {
            let mut guard = self.legacy()?.instance.lock().await;
            *guard = None;
        }
        // 按插件声明的事件接口实例化，加载成功后再接收事件。
        let _exec = PLUGIN_EXEC_LOCK.lock().await;
        if self.api_level >= 3 {
            let instance = PsysWorldV3::instantiate_async(&mut store, &self.legacy()?.component, &linker)
                .await
                .map_err(|e| {
                    anyhow::anyhow!(
                        "Failed to instantiate plugin component for api_level=3. detail: {}",
                        e.to_string()
                    )
                })?;

            log::info!("[plugin:{}] Calling on_load...", self.name.clone());
            self.emit_progress("on_load", None);
            let lifecycle = instance.astrobox_psys_plugin_lifecycle();
            Self::refresh_epoch_deadline(&mut store);
            lifecycle
                .call_on_load(&mut store)
                .await
                .context("Failed to execute the plugin on-load callback")?;

            let mut guard = self.legacy()?.instance.lock().await;
            *guard = Some(PluginInstance::V3 {
                store,
                world: instance,
            });
            return Ok(());
        }

        let instance = PsysWorld::instantiate_async(&mut store, &self.legacy()?.component, &linker)
            .await
            .map_err(|e| {
                anyhow::anyhow!(
                    "Failed to instantiate plugin component. detail: {}",
                    e.to_string()
                )
            })?;

        log::info!("[plugin:{}] Calling on_load...", self.name.clone());
        self.emit_progress("on_load", None);
        let lifecycle = instance.astrobox_psys_plugin_lifecycle();
        Self::refresh_epoch_deadline(&mut store);
        lifecycle
            .call_on_load(&mut store)
            .await
            .context("Failed to execute the plugin on-load callback")?;

        let mut guard = self.legacy()?.instance.lock().await;
        *guard = Some(PluginInstance::V2 {
            store,
            world: instance,
        });

        Ok(())
    }

    fn compact_ui_event(event: &str) -> String {
        let mut normalized = String::with_capacity(event.len());
        for ch in event.trim().chars() {
            if ch == '-' || ch == '_' {
                continue;
            }
            normalized.push(ch.to_ascii_uppercase());
        }
        normalized
    }

    fn normalize_ui_event_name(event: &str) -> String {
        match Self::compact_ui_event(event).as_str() {
            "MOUSEENTER" => "MOUSE-ENTER".to_string(),
            "MOUSELEAVE" => "MOUSE-LEAVE".to_string(),
            "POINTERDOWN" => "POINTER-DOWN".to_string(),
            "POINTERUP" => "POINTER-UP".to_string(),
            "POINTERMOVE" => "POINTER-MOVE".to_string(),
            "KEYDOWN" => "KEY-DOWN".to_string(),
            "KEYUP" => "KEY-UP".to_string(),
            "LONGPRESS" => "LONG-PRESS".to_string(),
            _ => event.trim().to_ascii_uppercase(),
        }
    }

    fn map_ui_event_to_api2(event: &str) -> Option<psys_host::ui::Event> {
        match Self::compact_ui_event(event).as_str() {
            "CLICK" => Some(psys_host::ui::Event::Click),
            "HOVER" => Some(psys_host::ui::Event::Hover),
            "CHANGE" => Some(psys_host::ui::Event::Change),
            "INPUT" => Some(psys_host::ui::Event::Input),
            "FOCUS" => Some(psys_host::ui::Event::Focus),
            "BLUR" => Some(psys_host::ui::Event::Blur),
            "MOUSEENTER" => Some(psys_host::ui::Event::MouseEnter),
            "MOUSELEAVE" => Some(psys_host::ui::Event::MouseLeave),
            "POINTERDOWN" => Some(psys_host::ui::Event::PointerDown),
            "POINTERUP" => Some(psys_host::ui::Event::PointerUp),
            "POINTERMOVE" => Some(psys_host::ui::Event::PointerMove),
            // API2 enum has no key/long-press variants, so map them for compatibility.
            "KEYDOWN" => Some(psys_host::ui::Event::Input),
            "KEYUP" => Some(psys_host::ui::Event::Input),
            "LONGPRESS" => Some(psys_host::ui::Event::Click),
            _ => None,
        }
    }

    /// 换插件目录（热重载/安装后改名）。Level 4 的实例也要跟着换。
    pub(crate) fn relocate(&mut self, path: PathBuf) {
        self.plugin_root = path.clone();
        if let Backend::V4(runtime) = &mut self.backend {
            if let Some(runtime) = Arc::get_mut(runtime) {
                runtime.relocate(path);
            }
        }
    }

    fn map_ui_event_to_api4(
        event: &str,
    ) -> Option<crate::v4::bindings::astrobox::psys_host_v4::ui::Event> {
        use crate::v4::bindings::astrobox::psys_host_v4::ui::Event as E;
        match Self::compact_ui_event(event).as_str() {
            "CLICK" => Some(E::Click),
            "HOVER" => Some(E::Hover),
            "CHANGE" => Some(E::Change),
            "INPUT" => Some(E::Input),
            "FOCUS" => Some(E::Focus),
            "BLUR" => Some(E::Blur),
            "MOUSEENTER" => Some(E::MouseEnter),
            "MOUSELEAVE" => Some(E::MouseLeave),
            "POINTERDOWN" => Some(E::PointerDown),
            "POINTERUP" => Some(E::PointerUp),
            "POINTERMOVE" => Some(E::PointerMove),
            "KEYDOWN" => Some(E::KeyDown),
            "KEYUP" => Some(E::KeyUp),
            "LONGPRESS" => Some(E::LongPress),
            _ => None,
        }
    }

    fn map_ui_event_to_api3(
        event: &str,
    ) -> Option<crate::bindings_v3::astrobox::psys_host::ui_v3::Event> {
        match Self::compact_ui_event(event).as_str() {
            "CLICK" => Some(crate::bindings_v3::astrobox::psys_host::ui_v3::Event::Click),
            "HOVER" => Some(crate::bindings_v3::astrobox::psys_host::ui_v3::Event::Hover),
            "CHANGE" => Some(crate::bindings_v3::astrobox::psys_host::ui_v3::Event::Change),
            "INPUT" => Some(crate::bindings_v3::astrobox::psys_host::ui_v3::Event::Input),
            "FOCUS" => Some(crate::bindings_v3::astrobox::psys_host::ui_v3::Event::Focus),
            "BLUR" => Some(crate::bindings_v3::astrobox::psys_host::ui_v3::Event::Blur),
            "MOUSEENTER" => Some(crate::bindings_v3::astrobox::psys_host::ui_v3::Event::MouseEnter),
            "MOUSELEAVE" => Some(crate::bindings_v3::astrobox::psys_host::ui_v3::Event::MouseLeave),
            "POINTERDOWN" => {
                Some(crate::bindings_v3::astrobox::psys_host::ui_v3::Event::PointerDown)
            }
            "POINTERUP" => Some(crate::bindings_v3::astrobox::psys_host::ui_v3::Event::PointerUp),
            "POINTERMOVE" => {
                Some(crate::bindings_v3::astrobox::psys_host::ui_v3::Event::PointerMove)
            }
            "KEYDOWN" => Some(crate::bindings_v3::astrobox::psys_host::ui_v3::Event::KeyDown),
            "KEYUP" => Some(crate::bindings_v3::astrobox::psys_host::ui_v3::Event::KeyUp),
            "LONGPRESS" => Some(crate::bindings_v3::astrobox::psys_host::ui_v3::Event::LongPress),
            _ => None,
        }
    }

    pub async fn dispatch_event(
        &self,
        event_type: psys_plugin::event::EventType,
        payload: String,
    ) -> Result<()> {
        if let Some(v4) = self.v4() {
            return v4
                .send(crate::v4::runtime::V4Command::Event {
                    event_type: map_event_type_to_v4(event_type),
                    payload,
                })
                .await;
        }

        let _exec = PLUGIN_EXEC_LOCK.lock().await;
        let mut guard = self.legacy()?.instance.lock().await;
        let instance = guard
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("Plugin '{}' instance is not initialized", self.name))?;
        match instance {
            PluginInstance::V2 { store, world } => {
                let event_iface = world.astrobox_psys_plugin_event();
                Self::refresh_epoch_deadline(&mut *store);
                let future = event_iface
                    .call_on_event(&mut *store, event_type, payload.as_str())
                    .await
                    .map_err(|e| {
                        anyhow::anyhow!(
                            "Failed to start the plugin on-event callback. detail: {}",
                            e.to_string()
                        )
                    })?;
                future.pipe(&mut *store, DrainStringFuture);
            }
            PluginInstance::V3 { store, world } => {
                let event_iface = world.astrobox_psys_plugin_event_v3();
                Self::refresh_epoch_deadline(&mut *store);
                let future = event_iface
                    .call_on_event(
                        &mut *store,
                        match event_type {
                            psys_plugin::event::EventType::PluginMessage => {
                                psys_plugin_v3::EventType::PluginMessage
                            }
                            psys_plugin::event::EventType::InterconnectMessage => {
                                psys_plugin_v3::EventType::InterconnectMessage
                            }
                            psys_plugin::event::EventType::DeviceAction => {
                                psys_plugin_v3::EventType::DeviceAction
                            }
                            psys_plugin::event::EventType::ProviderAction => {
                                psys_plugin_v3::EventType::ProviderAction
                            }
                            psys_plugin::event::EventType::DeeplinkAction => {
                                psys_plugin_v3::EventType::DeeplinkAction
                            }
                            psys_plugin::event::EventType::TransportPacket => {
                                psys_plugin_v3::EventType::TransportPacket
                            }
                            psys_plugin::event::EventType::Timer => {
                                psys_plugin_v3::EventType::Timer
                            }
                        },
                        payload.as_str(),
                    )
                    .await
                    .map_err(|e| {
                        anyhow::anyhow!(
                            "Failed to start the plugin on-event-v3 callback. detail: {}",
                            e.to_string()
                        )
                    })?;
                future.pipe(&mut *store, DrainStringFuture);
            }
        }
        tokio::task::yield_now().await;
        Ok(())
    }

    pub async fn dispatch_ui_render(&self, element_id: String) -> Result<()> {
        anyhow::ensure!(self.api_level != 5, "API level 5 uses a packaged web frontend");
        if let Some(v4) = self.v4() {
            return v4
                .send(crate::v4::runtime::V4Command::UiRender { element_id })
                .await;
        }

        let _exec = PLUGIN_EXEC_LOCK.lock().await;
        let mut guard = self.legacy()?.instance.lock().await;
        let instance = guard
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("Plugin '{}' instance is not initialized", self.name))?;
        match instance {
            PluginInstance::V2 { store, world } => {
                let event_iface = world.astrobox_psys_plugin_event();
                Self::refresh_epoch_deadline(&mut *store);
                let future = event_iface
                    .call_on_ui_render(&mut *store, element_id.as_str())
                    .await
                    .map_err(|e| {
                        anyhow::anyhow!(
                            "Failed to start the plugin on-ui-render callback. detail: {}",
                            e.to_string()
                        )
                    })?;
                future.pipe(&mut *store, DrainUnitFuture);
            }
            PluginInstance::V3 { store, world } => {
                let event_iface = world.astrobox_psys_plugin_event_v3();
                Self::refresh_epoch_deadline(&mut *store);
                let future = event_iface
                    .call_on_ui_render(&mut *store, element_id.as_str())
                    .await
                    .map_err(|e| {
                        anyhow::anyhow!(
                            "Failed to start the plugin on-ui-render-v3 callback. detail: {}",
                            e.to_string()
                        )
                    })?;
                future.pipe(&mut *store, DrainUnitFuture);
            }
        }
        tokio::task::yield_now().await;
        Ok(())
    }

    pub async fn dispatch_card_render(&self, element_id: String) -> Result<()> {
        anyhow::ensure!(self.api_level != 5, "API level 5 does not support legacy cards");
        if let Some(v4) = self.v4() {
            return v4
                .send(crate::v4::runtime::V4Command::CardRender {
                    card_id: element_id,
                })
                .await;
        }

        let _exec = PLUGIN_EXEC_LOCK.lock().await;
        let mut guard = self.legacy()?.instance.lock().await;
        let instance = guard
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("Plugin '{}' instance is not initialized", self.name))?;
        match instance {
            PluginInstance::V2 { store, world } => {
                let event_iface = world.astrobox_psys_plugin_event();
                Self::refresh_epoch_deadline(&mut *store);
                let future = event_iface
                    .call_on_card_render(&mut *store, element_id.as_str())
                    .await
                    .map_err(|e| {
                        anyhow::anyhow!(
                            "Failed to start the plugin on-card-render callback. detail: {}",
                            e.to_string()
                        )
                    })?;
                future.pipe(&mut *store, DrainUnitFuture);
            }
            PluginInstance::V3 { store, world } => {
                let event_iface = world.astrobox_psys_plugin_event_v3();
                Self::refresh_epoch_deadline(&mut *store);
                let future = event_iface
                    .call_on_card_render(&mut *store, element_id.as_str())
                    .await
                    .map_err(|e| {
                        anyhow::anyhow!(
                            "Failed to start the plugin on-card-render-v3 callback. detail: {}",
                            e.to_string()
                        )
                    })?;
                future.pipe(&mut *store, DrainUnitFuture);
            }
        }
        tokio::task::yield_now().await;
        Ok(())
    }

    async fn dispatch_ui_event_legacy(
        &self,
        event_id: String,
        event: psys_host::ui::Event,
        payload: String,
    ) -> Result<()> {
        let _exec = PLUGIN_EXEC_LOCK.lock().await;
        let mut guard = self.legacy()?.instance.lock().await;
        let instance = guard
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("Plugin '{}' instance is not initialized", self.name))?;
        let PluginInstance::V2 { store, world } = instance else {
            return Err(anyhow::anyhow!(
                "Plugin '{}' api_level=3 should not use legacy on-ui-event",
                self.name
            ));
        };
        let event_iface = world.astrobox_psys_plugin_event();
        Self::refresh_epoch_deadline(&mut *store);
        let future = event_iface
            .call_on_ui_event(&mut *store, event_id.as_str(), event, payload.as_str())
            .await
            .map_err(|e| {
                anyhow::anyhow!(
                    "Failed to start the plugin on-ui-event callback. detail: {}",
                    e.to_string()
                )
            })?;
        future.pipe(&mut *store, DrainStringFuture);
        tokio::task::yield_now().await;
        Ok(())
    }

    async fn dispatch_ui_event_v3(
        &self,
        event_id: String,
        event: crate::bindings_v3::astrobox::psys_host::ui_v3::Event,
        payload: String,
    ) -> Result<()> {
        let _exec = PLUGIN_EXEC_LOCK.lock().await;
        let mut guard = self.legacy()?.instance.lock().await;
        let instance = guard
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("Plugin '{}' instance is not initialized", self.name))?;
        let PluginInstance::V3 { store, world } = instance else {
            return Err(anyhow::anyhow!(
                "Plugin '{}' api_level<3 should not use on-ui-event-v3",
                self.name
            ));
        };
        let event_iface = world.astrobox_psys_plugin_event_v3();
        Self::refresh_epoch_deadline(&mut *store);
        let future = event_iface
            .call_on_ui_event_v3(&mut *store, event_id.as_str(), event, payload.as_str())
            .await
            .map_err(|e| {
                anyhow::anyhow!(
                    "Failed to start the plugin on-ui-event-v3 callback. detail: {}",
                    e.to_string()
                )
            })?;
        future.pipe(&mut *store, DrainStringFuture);
        tokio::task::yield_now().await;
        Ok(())
    }

    pub async fn dispatch_ui_event(
        &self,
        event_id: String,
        event: String,
        payload: String,
    ) -> Result<()> {
        anyhow::ensure!(self.api_level != 5, "API level 5 uses web IPC instead of legacy UI events");
        let normalized = Self::normalize_ui_event_name(&event);
        if let Some(v4) = self.v4() {
            let mapped = Self::map_ui_event_to_api4(&normalized).ok_or_else(|| {
                anyhow::anyhow!(
                    "Unknown ui event type for api_level={}: {}",
                    self.api_level,
                    normalized
                )
            })?;
            return v4
                .send(crate::v4::runtime::V4Command::UiEvent {
                    event_id,
                    event: mapped,
                    payload,
                })
                .await;
        }
        if self.api_level >= 3 {
            let mapped = Self::map_ui_event_to_api3(&normalized).ok_or_else(|| {
                anyhow::anyhow!(
                    "Unknown ui-v3 event type for api_level={}: {}",
                    self.api_level,
                    normalized
                )
            })?;
            return self.dispatch_ui_event_v3(event_id, mapped, payload).await;
        }

        let mapped = Self::map_ui_event_to_api2(&normalized).ok_or_else(|| {
            anyhow::anyhow!(
                "Unknown ui event type for api_level={}: {}",
                self.api_level,
                normalized
            )
        })?;
        self.dispatch_ui_event_legacy(event_id, mapped, payload)
            .await
    }

    pub async fn dispatch_plugin_message(&self, payload: String) -> Result<()> {
        self.dispatch_event(psys_plugin::event::EventType::PluginMessage, payload)
            .await
    }

    pub async fn dispatch_interconnect_message(&self, payload: String) -> Result<()> {
        self.dispatch_event(psys_plugin::event::EventType::InterconnectMessage, payload)
            .await
    }

    pub async fn dispatch_transport_packet(&self, payload: String) -> Result<()> {
        self.dispatch_event(psys_plugin::event::EventType::TransportPacket, payload)
            .await
    }

    pub async fn dispatch_provider_action(&self, payload: String) -> Result<()> {
        self.dispatch_event(psys_plugin::event::EventType::ProviderAction, payload)
            .await
    }

    /// 空地址的登记匹配任意设备：插件在没有设备连着的时候（比如 AB 刚启动、自动回连还没完成）
    /// 只能这么登记，以前按地址精确比较，这种登记永远收不到消息。
    pub async fn matches_interconnect(&self, addr: &str, pkg_name: &str) -> bool {
        let registrations = self.register_state.interconnect_recv.lock().await;
        registrations.iter().any(|reg| {
            reg.pkg_name == pkg_name
                && (reg.addr.is_empty()
                    || crate::interconnect_link::same_device_addr(&reg.addr, addr))
        })
    }

    /// 这个插件在某台设备上监听的快应用包名（含空地址的通配登记）。
    pub async fn interconnect_packages_for(&self, addr: &str) -> Vec<String> {
        let registrations = self.register_state.interconnect_recv.lock().await;
        registrations
            .iter()
            .filter(|reg| {
                reg.addr.is_empty() || crate::interconnect_link::same_device_addr(&reg.addr, addr)
            })
            .map(|reg| reg.pkg_name.clone())
            .collect()
    }

    pub async fn matches_canopus_connect(&self, addr: &str, module: &str) -> bool {
        let registrations = self.register_state.canopus_listen.lock().await;
        registrations
            .iter()
            .any(|reg| reg.addr == addr && reg.module == module)
    }

    /// Level 4 专有：只有 Level 4 插件能监听，其余插件不会有登记。
    pub async fn dispatch_canopus_connect_message(
        &self,
        addr: String,
        module: String,
        payload: corelib::device::canopus::connect::ConnectPayload,
    ) -> Result<()> {
        let Some(v4) = self.v4() else {
            return Err(anyhow::anyhow!(
                "Plugin '{}' is not an api level 4 plugin",
                self.name
            ));
        };
        v4.send(crate::v4::runtime::V4Command::CanopusConnectMessage {
            addr,
            module,
            payload: crate::v4::host::canopusconnect::from_core(payload),
        })
        .await
    }

    /// 插件是否接管资源安装（导出了 `resource` 接口）。只有 Level 4 插件可能有。
    pub fn has_resource_install_handler(&self) -> bool {
        self.v4().is_some() && self.register_state.has_resource_export()
    }

    /// 把一次「安装资源」的点击交给插件，等它给出结果。Level 2/3 插件没有这个能力。
    pub async fn call_resource_install(
        &self,
        request: crate::resource_install::ResourceInstallRequest,
    ) -> Result<crate::resource_install::ResourceInstallOutcome> {
        let Some(v4) = self.v4() else {
            return Err(anyhow::anyhow!(
                "Plugin '{}' is not an api level 4 plugin",
                self.name
            ));
        };
        if !self.register_state.has_resource_export() {
            return Err(anyhow::anyhow!(
                "Plugin '{}' does not export astrobox:psys-plugin-v4/resource-install",
                self.name
            ));
        }
        let (reply, response) = tokio::sync::oneshot::channel();
        v4.send(crate::v4::runtime::V4Command::ResourceInstall { request, reply })
            .await?;
        match tokio::time::timeout(crate::resource_install::INSTALL_TIMEOUT, response).await {
            Ok(Ok(result)) => result.map_err(|err| anyhow::anyhow!(err)),
            Ok(Err(_)) => Err(anyhow::anyhow!(
                "Plugin '{}' stopped before answering the install request",
                self.name
            )),
            Err(_) => Err(anyhow::anyhow!(
                "Plugin '{}' did not answer the install request in time",
                self.name
            )),
        }
    }

    pub async fn matches_transport(
        &self,
        addr: &str,
        channel_id: u32,
        protobuf_type_id: Option<u32>,
    ) -> bool {
        let registrations = self.register_state.transport_recv.lock().await;
        registrations.iter().any(|reg| {
            if reg.addr != addr {
                return false;
            }

            let channel_filter = reg.filter.xiaomi_vela_v5_channel_id;
            if channel_filter != 0 && channel_filter != channel_id {
                return false;
            }

            let protobuf_filter = reg.filter.xiaomi_vela_v5_protobuf_typeid;
            if protobuf_filter != 0 {
                if channel_id != L2Channel::Pb as u32 {
                    return false;
                }
                if protobuf_type_id != Some(protobuf_filter) {
                    return false;
                }
            }

            true
        })
    }

    pub async fn is_deeplink_registered(&self) -> bool {
        self.register_state.is_deeplink_registered().await
    }

    pub async fn list_cards(&self) -> Vec<CardRegistration> {
        self.register_state.list_cards().await
    }

    pub async fn list_providers(&self) -> Vec<ProviderRegistration> {
        self.register_state.list_providers().await
    }

    pub fn web_frontend(&self) -> Result<crate::v5::WebFrontend> {
        let html = self.v4().and_then(|backend| backend.web_html())
            .context("plugin has no API level 5 web frontend")?;
        Ok(crate::v5::WebFrontend { html: html.to_owned(), generation: self.generation() })
    }

    pub async fn web_request(&self, generation: u64, method: String, payload: String) -> Result<String> {
        anyhow::ensure!(generation != 0 && self.is_generation_current(generation), "plugin web frontend is stale");
        let backend = self.v4().context("plugin has no API level 5 web backend")?;
        let result = backend.web_request(generation, method, payload).await?;
        anyhow::ensure!(self.is_generation_current(generation), "plugin web frontend is stale");
        Ok(result)
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub fn is_generation_current(&self, generation: u64) -> bool {
        self.generation() == generation
    }

    pub async fn clear_instance(&self) {
        let providers = self.register_state.list_providers().await;
        for provider in providers {
            crate::provider_action_bridge::cancel_pending_provider_actions_for_provider(
                &provider.name,
            );
        }
        crate::transport_runtime::cancel_request_waiters(&self.name, self.generation());
        if self.api_level == 5 {
            self.generation.store(0, Ordering::Release);
        }
        crate::api::host::dialog::abort_save_file_sessions(&self.name);

        if let Some(v4) = self.v4() {
            v4.stop().await;
        } else if let Ok(legacy) = self.legacy() {
            let mut guard = legacy.instance.lock().await;
            *guard = None;
        }
        self.register_state.reset_runtime_state().await;
    }
}

pub struct Plugin {
    pub path: PathBuf,
    pub manifest: PluginManifest,
    pub runtime: PluginRuntime,
    pub(crate) storage: PluginStorage,
    pub data: PluginData,
    pub state: PluginState,
}

impl Plugin {
    pub fn load(path: PathBuf, app_handle: AppHandle, storage: PluginStorage) -> Result<Self> {
        if !path.is_dir() {
            return Err(corelib::anyhow_site!(
                "Invalid plugin path: {}",
                path.display()
            ));
        }

        let manifest = PluginManifest::load_from_dir(&path)?;

        log::info!(
            "[plugin:{}] Initializing wasi runtime...",
            manifest.clone().name
        );
        let runtime = PluginRuntime::initialise(&path, &manifest, app_handle, storage.clone())?;

        Ok(Self {
            path,
            manifest,
            runtime,
            storage,
            data: PluginData::default(),
            state: PluginState::default(),
        })
    }

    pub fn relocate(&mut self, path: PathBuf) {
        self.path = path.clone();
        self.runtime.relocate(path);
    }

    pub async fn run(&mut self) -> Result<()> {
        self.runtime.run().await?;
        self.state.disabled = false;
        self.state.loaded = true;
        Ok(())
    }

    pub async fn stop(&mut self) {
        self.runtime.clear_instance().await;
        self.state.disabled = true;
        self.state.loaded = false;
    }
}
