//! Level 4/5 的插件运行时。WIT 世界及旧 UI 分派仍按 API Level 分隔。
//!
//! 与 Level 2/3 的两点结构性差别：
//!
//! **1. 独立线程池。** Level 4 用的是另一个大版本的 wasmtime，而 macOS 上 wasmtime
//! 的陷阱处理走的是**线程级 Mach 异常端口**，且每个线程只在首次进入 wasm 时注册一次。
//! 如果同一个 OS 线程先后跑过 38.x 和 51.x 的 wasm，后注册的那份会顶掉前一份，之后
//! 前者的陷阱（aarch64 上 `unreachable` 会触发 EXC_BAD_INSTRUCTION，插件 panic 就是
//! 这条路径）就会落到不认识它的处理器手里，直接把整个进程带走。因此 Level 4 固定跑在
//! 自己的 tokio 运行时上，两个版本的 wasm 永远不共用 OS 线程。
//!
//! **2. 常驻 `run_concurrent` driver。** v4 的导出是 `async func`，调用要在
//! `Store::run_concurrent` 的事件循环里发起。每个插件一个 driver 任务独占自己的
//! Store，事件通过命令通道投进去，并发执行；一个插件阻塞只挂起它自己，不影响别人，
//! 也不需要 Level 2/3 那个进程级 `PLUGIN_EXEC_LOCK`。

use std::collections::HashMap;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use anyhow::{Context, Result};
use frontbridge::runtime::AppHandle;
use futures_util::StreamExt;
use futures_util::future::Either;
use futures_util::stream::FuturesUnordered;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, mpsc, oneshot};
use wasmtime_v4 as wasmtime;

use wasmtime::component::{Component, Linker};
use wasmtime::{Store, UpdateDeadline};
use wasmtime_wasi_v4::{FsPerms, WasiCtx, WasiCtxBuilder};

use crate::manifest::{PluginManifest, PluginRuntimeKind};
use crate::plugin::PluginRegisterState;
use crate::storage::PluginStorage;
use crate::v4::bindings::PsysWorldV4;
use crate::v4::bindings::astrobox::psys_host_v4::ui as ui_bindings;
use crate::v4::bindings::exports::astrobox::psys_plugin_v4::event as plugin_event;
use crate::v4::bindings_canopusconnect::PsysPluginCanopusconnectExport;
use crate::v4::bindings_http::PsysPluginHttpExport;
use crate::v4::bindings_resource_install::PsysPluginResourceInstallExport;
use crate::v4::ctx::PluginCtxV4;
use crate::v4::engine::PLUGIN_EPOCH_TICKS_PER_CALL;
#[cfg(test)]
use crate::v4::engine::create_engine;
use crate::v4::http_server::{HttpDispatch, HttpServerRegistry};
use crate::v4::socket::{SocketDispatch, SocketRegistry};
use crate::v4::stdio::PluginStdioStreamV4;
use crate::v4::websocket::{WebSocketRegistry, WsDispatch};
use crate::v5::{
    self, PsysWebV5Bindings,
    script::{ScriptDispatch, ScriptRuntime},
};

const PRECOMPILE_INDEX_FILE: &str = "precompiled-index-v4.json";

/// Level 4 专用的 tokio 运行时。
///
/// 独立线程池是安全要求而不是性能优化，理由见模块头注释。
pub(crate) fn v4_runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        let mut builder = tokio::runtime::Builder::new_multi_thread();
        builder.thread_name("astrobox-psys-v4").enable_all();
        #[cfg(any(target_os = "android", target_os = "ios"))]
        builder.worker_threads(2);
        builder
            .build()
            .expect("failed to build the API level 4 plugin runtime")
    })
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

impl PrecompiledIndex {
    fn load(root: &Path) -> Self {
        let path = root.join(PRECOMPILE_INDEX_FILE);
        let Ok(data) = fs::read_to_string(&path) else {
            return Self::default();
        };
        serde_json::from_str(&data).unwrap_or_default()
    }

    fn save(&self, root: &Path) -> Result<()> {
        let path = root.join(PRECOMPILE_INDEX_FILE);
        let data = serde_json::to_string_pretty(self)
            .context("failed to serialize the level 4 precompile index")?;
        fs::write(&path, data)
            .with_context(|| format!("failed to persist precompile index to {}", path.display()))
    }
}

fn precompiled_artifact_path(entry_wasm: &Path) -> PathBuf {
    // 与 Level 2/3 的 `.cwasm` 分开：两个 wasmtime 版本的产物互不兼容。
    entry_wasm.with_extension("cwasm4")
}

pub(crate) fn purge_precompiled_component(plugin_dir: &Path, manifest: &PluginManifest) {
    let root = plugin_dir.parent().unwrap_or(plugin_dir);
    let artifact = precompiled_artifact_path(&manifest.entry_wasm_path(plugin_dir));
    if artifact.exists() {
        if let Err(err) = fs::remove_file(&artifact) {
            log::warn!(
                "Failed to remove level 4 precompiled artifact {}: {err}",
                artifact.display()
            );
        }
    }

    let mut index = PrecompiledIndex::load(root);
    if index.entries.remove(&manifest.name).is_some() {
        let _ = index.save(root);
    }
}

fn ensure_precompiled_component(
    engine: &wasmtime::Engine,
    plugin_dir: &Path,
    manifest: &PluginManifest,
    entry_wasm: &Path,
) -> Result<PathBuf> {
    let root = plugin_dir.parent().unwrap_or(plugin_dir).to_path_buf();
    let mut index = PrecompiledIndex::load(&root);

    let wasm_bytes = fs::read(entry_wasm).with_context(|| {
        format!(
            "failed to read plugin wasm component {}",
            entry_wasm.display()
        )
    })?;
    let wasm_hash = {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(&wasm_bytes);
        hex::encode(hasher.finalize())
    };
    let engine_hash = {
        let mut hasher = DefaultHasher::new();
        engine.precompile_compatibility_hash().hash(&mut hasher);
        hasher.finish()
    };
    let artifact_path = precompiled_artifact_path(entry_wasm);

    let needs_recompile = index
        .entries
        .get(&manifest.name)
        .map(|cached| cached.wasm_sha256 != wasm_hash || cached.engine_hash != engine_hash)
        .unwrap_or(true)
        || !artifact_path.is_file();

    if needs_recompile {
        log::info!(
            "[plugin:{}] Precompiling wasm (api level 4) for faster startup...",
            manifest.name
        );
        let compiled = engine
            .precompile_component(&wasm_bytes)
            .map_err(anyhow::Error::from)
            .with_context(|| {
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
            manifest.name.clone(),
            PrecompiledRecord {
                wasm_sha256: wasm_hash,
                engine_hash,
            },
        );
        index.save(&root)?;
    }

    Ok(artifact_path)
}

fn load_precompiled_component(
    engine: &wasmtime::Engine,
    artifact_path: &Path,
) -> Result<Component> {
    // Windows 上从字节加载，避免 mmap 占着 .cwasm4 句柄导致热重载改名失败；
    // 非 Windows（含 Android/iOS/macOS/Linux）直接 mmap，大幅降低常驻堆内存。
    #[cfg(target_os = "windows")]
    {
        let artifact = fs::read(artifact_path).with_context(|| {
            format!(
                "Failed to read precompiled plugin component: {}",
                artifact_path.display()
            )
        })?;
        unsafe {
            Component::deserialize(engine, artifact)
                .map_err(anyhow::Error::from)
                .with_context(|| {
                    format!(
                        "Failed to load precompiled plugin component: {}",
                        artifact_path.display()
                    )
                })
        }
    }

    #[cfg(not(target_os = "windows"))]
    unsafe {
        Component::deserialize_file(engine, artifact_path)
            .map_err(anyhow::Error::from)
            .with_context(|| {
                format!(
                    "Failed to load precompiled plugin component: {}",
                    artifact_path.display()
                )
            })
    }
}

/// 投给 driver 的一条工作。
pub(crate) enum V4Command {
    WebRequest {
        method: String,
        payload: String,
        reply: oneshot::Sender<Result<String, String>>,
        _permit: tokio::sync::OwnedSemaphorePermit,
    },
    Event {
        event_type: plugin_event::EventType,
        payload: String,
    },
    UiEvent {
        event_id: String,
        event: ui_bindings::Event,
        payload: String,
    },
    UiRender {
        element_id: String,
    },
    CardRender {
        card_id: String,
    },
    CanopusConnectMessage {
        addr: String,
        module: String,
        payload: crate::v4::bindings::astrobox::psys_host_v4::canopusconnect::Payload,
    },
    /// 资源「下载/安装」按钮被这个插件接管：交给插件的 `on-install`，结果经 `reply` 送回。
    ResourceInstall {
        request: crate::resource_install::ResourceInstallRequest,
        reply: oneshot::Sender<Result<crate::resource_install::ResourceInstallOutcome, String>>,
    },
}

pub(crate) struct DriverHandle {
    pub(crate) cmd_tx: mpsc::UnboundedSender<V4Command>,
    pub(crate) task: tokio::task::JoinHandle<()>,
    pub(crate) generation: u64,
}

enum Program {
    Component(Component),
    Script(ScriptRuntime),
}

pub(crate) struct PluginRuntimeV4 {
    name: String,
    engine: wasmtime::Engine,
    api_level: u32,
    program: Program,
    web_html: Option<String>,
    web_slots: Arc<tokio::sync::Semaphore>,
    plugin_root: PathBuf,
    storage: PluginStorage,
    app_handle: AppHandle,
    register_state: Arc<PluginRegisterState>,
    permissions: Arc<Vec<String>>,
    _epoch_owner: Arc<()>,
    driver: Mutex<Option<DriverHandle>>,
    http_servers: Arc<HttpServerRegistry>,
    websockets: Arc<WebSocketRegistry>,
    sockets: Arc<SocketRegistry>,
}

impl PluginRuntimeV4 {
    pub(crate) fn initialise(
        path: &Path,
        manifest: &PluginManifest,
        app_handle: AppHandle,
        mut storage: PluginStorage,
        register_state: Arc<PluginRegisterState>,
        permissions: Arc<Vec<String>>,
    ) -> Result<Self> {
        let entry_path = manifest.entry_wasm_path(path);
        if !entry_path.is_file() {
            return Err(corelib::anyhow_site!(
                "plugin entry file does not exist: {}",
                entry_path.display()
            ));
        }

        // Level 4 与 Level 5 共用同一份 wasmtime 52 宿主引擎，避免每个插件各建一份
        // Engine 造成内存膨胀和重复的 epoch 注册。
        let load_started = std::time::Instant::now();
        let (engine, epoch_owner) = v5::engine()?;
        let (program, web_html) = if manifest.api_level == 5 {
            let entry_path = v5::package_file(path, &manifest.entry)?;
            let program = match manifest.runtime_kind()? {
                PluginRuntimeKind::Component => {
                    // Only validate/compile Wasm. Level 5 never deserializes native code from the plugin directory.
                    let component = Component::from_file(&engine, entry_path)
                        .map_err(anyhow::Error::from)
                        .context("compile API level 5 component")?;
                    for (name, _) in component.component_type().imports(&engine) {
                        let (interface, version) = name.split_once('@').unwrap_or((name, ""));
                        anyhow::ensure!(
                            !matches!(
                                interface,
                                "astrobox:psys-host-v4/ui" | "astrobox:psys-host-v4/register"
                            ),
                            "API level 5 does not support the legacy UI interface"
                        );
                        anyhow::ensure!(
                            interface != "astrobox:psys-host-v4/socket"
                                && (!interface.starts_with("wasi:sockets/")
                                    || version.starts_with("0.3.")),
                            "API level 5 requires wasi:sockets 0.3 for raw networking (found {name})"
                        );
                    }
                    Program::Component(component)
                }
                kind => Program::Script(ScriptRuntime::new(&engine, kind, &manifest.entry)?),
            };
            (
                program,
                manifest
                    .web_entry
                    .as_deref()
                    .map(|entry| v5::load_html(path, entry))
                    .transpose()?,
            )
        } else {
            let artifact_path = ensure_precompiled_component(&engine, path, manifest, &entry_path)?;
            (
                Program::Component(load_precompiled_component(&engine, &artifact_path)?),
                None,
            )
        };

        // 脚本没有组件导入表，文件目录由清单显式启用。
        let mount_dirs = manifest
            .storage_dirs
            .or_else(|| (!manifest.install_extensions.is_empty()).then_some(true));
        match &program {
            Program::Component(component) => storage.configure_mounts(
                mount_dirs,
                component
                    .component_type()
                    .imports(&engine)
                    .map(|(name, _)| name),
            ),
            Program::Script(_) => storage.configure_mounts(mount_dirs, std::iter::empty()),
        }

        log::info!(
            "[plugin:{}] Ready (api_level={}, kind={}, elapsed={}ms)",
            manifest.name,
            manifest.api_level,
            match &program {
                Program::Component(_) => "component",
                Program::Script(_) => "script",
            },
            load_started.elapsed().as_millis()
        );

        Ok(Self {
            name: manifest.name.clone(),
            engine,
            api_level: manifest.api_level,
            program,
            web_html,
            web_slots: Arc::new(tokio::sync::Semaphore::new(v5::MAX_WEB_PENDING)),
            plugin_root: path.to_path_buf(),
            storage,
            app_handle,
            register_state,
            permissions,
            _epoch_owner: epoch_owner,
            driver: Mutex::new(None),
            http_servers: Arc::new(HttpServerRegistry::new()),
            websockets: Arc::new(WebSocketRegistry::new()),
            sockets: Arc::new(SocketRegistry::new()),
        })
    }

    pub(crate) fn relocate(&mut self, path: PathBuf) {
        self.plugin_root = path;
    }

    fn build_wasi_ctx(&self) -> Result<WasiCtx> {
        self.storage.ensure_dirs()?;
        let mut builder = WasiCtxBuilder::new();
        builder.stdout(PluginStdioStreamV4::new(
            &self.name,
            crate::plugin::PluginStdioKind::Stdout,
        ));
        builder.stderr(PluginStdioStreamV4::new(
            &self.name,
            crate::plugin::PluginStdioKind::Stderr,
        ));
        builder
            .preopened_dir(&self.plugin_root, ".", FsPerms::ReadWrite)
            .map_err(anyhow::Error::from)
            .with_context(|| {
                format!(
                    "Failed to pre-open directory for plugin: {}",
                    self.plugin_root.display()
                )
            })?;
        for (guest, path) in self.storage.mounts() {
            builder
                .preopened_dir(path, guest, FsPerms::ReadWrite)
                .map_err(anyhow::Error::from)
                .with_context(|| format!("Failed to pre-open plugin directory {guest}"))?;
        }
        if self.api_level == 5 {
            v5::wasi_network::configure(
                &mut builder,
                self.app_handle.clone(),
                self.name.clone(),
                Arc::clone(&self.permissions),
            );
        }
        Ok(builder.build())
    }

    fn build_linker(&self) -> Result<Linker<PluginCtxV4>> {
        Self::build_linker_for(&self.engine, self.api_level)
    }

    fn build_linker_for(engine: &wasmtime::Engine, api_level: u32) -> Result<Linker<PluginCtxV4>> {
        let mut linker = Linker::new(engine);

        // p2 与 p3 都装上：即使插件本身是 p3 世界，它的语言运行时（wasi-libc、
        // SpiderMonkey、CPython 等）很可能仍然按 p2 链接标准库，两边都提供才不会
        // 在实例化时报缺少导入。
        if api_level == 5 {
            v5::wasi_network::add_p2_compat(&mut linker)
        } else {
            wasmtime_wasi_v4::p2::add_to_linker_async(&mut linker)
        }
        .map_err(anyhow::Error::from)
        .context("Failed to register WASI p2")?;
        if api_level == 5 {
            v5::wasi_network::add_to_linker(&mut linker)
        } else {
            wasmtime_wasi_v4::p3::add_to_linker(&mut linker)
        }
        .map_err(anyhow::Error::from)
        .context("Failed to register WASI p3")?;
        wasmtime_wasi_http_v4::p2::add_only_http_to_linker_async(&mut linker)
            .map_err(anyhow::Error::from)
            .context("Failed to register wasi-http p2 with the level 4 linker")?;
        wasmtime_wasi_http_v4::p3::add_to_linker(&mut linker)
            .map_err(anyhow::Error::from)
            .context("Failed to register wasi-http p3 with the level 4 linker")?;

        if api_level == 5 {
            v5::add_component_imports(&mut linker)
                .map_err(anyhow::Error::from)
                .context("Failed to register API level 5 component imports")?;
            PsysWebV5Bindings::add_to_linker::<PluginCtxV4, PluginCtxV4>(&mut linker, |ctx| ctx)
                .map_err(anyhow::Error::from)
                .context("Failed to register API level 5 web IPC")?;
        } else {
            PsysWorldV4::add_to_linker::<PluginCtxV4, PluginCtxV4>(&mut linker, |ctx| ctx)
                .map_err(anyhow::Error::from)
                .context("Failed to register the level 4 plugin host interface")?;
        }
        crate::v4::host::storage::PsysStorage::add_to_linker::<
            PluginCtxV4,
            wasmtime::component::HasSelf<PluginStorage>,
        >(&mut linker, |ctx| &mut ctx.storage)
        .map_err(anyhow::Error::from)
        .context("Failed to register the plugin storage interface")?;

        Ok(linker)
    }

    fn create_store(
        &self,
        generation: u64,
        http_dispatch_tx: mpsc::UnboundedSender<HttpDispatch>,
        ws_dispatch_tx: mpsc::UnboundedSender<WsDispatch>,
        socket_dispatch_tx: mpsc::UnboundedSender<SocketDispatch>,
    ) -> Result<Store<PluginCtxV4>> {
        let wasi_ctx = self.build_wasi_ctx()?;
        let mut store = Store::new(
            &self.engine,
            PluginCtxV4::new(
                wasi_ctx,
                self.app_handle.clone(),
                self.plugin_root.clone(),
                self.storage.clone(),
                self.name.clone(),
                Arc::clone(&self.register_state),
                Arc::clone(&self.permissions),
                generation,
                Arc::clone(&self.http_servers),
                http_dispatch_tx,
                Arc::clone(&self.websockets),
                ws_dispatch_tx,
                Arc::clone(&self.sockets),
                socket_dispatch_tx,
            ),
        );
        if self.api_level == 5 {
            // Standard sockets use WASI resource handles, not the v4 registry quota.
            store.data_mut().table.set_max_capacity(512);
        }
        store.limiter(|ctx| ctx.store_limits());
        // driver 是常驻的，超时不能 trap，否则一个慢插件跑够 ticks 就把自己弄死了。
        // 改成让出给事件循环并续上新的额度：跑飞的 guest 会被反复打断，但其它任务
        // 仍有机会推进。
        store.epoch_deadline_callback(|_| Ok(UpdateDeadline::Yield(PLUGIN_EPOCH_TICKS_PER_CALL)));
        store.set_epoch_deadline(PLUGIN_EPOCH_TICKS_PER_CALL);
        Ok(store)
    }

    /// 启动插件：实例化 + on-load，然后把 driver 挂起来常驻。
    pub(crate) async fn run(&self, generation: u64) -> Result<()> {
        self.stop().await;
        let (http_tx, mut http_rx) = mpsc::unbounded_channel::<HttpDispatch>();
        // Each run owns its push channels; tasks from old generations cannot reach a replacement.
        let (ws_tx, mut ws_rx) = mpsc::unbounded_channel::<WsDispatch>();
        let (socket_tx, mut socket_rx) = mpsc::unbounded_channel::<SocketDispatch>();
        let mut store = self.create_store(generation, http_tx, ws_tx, socket_tx)?;
        let component = match &self.program {
            Program::Component(component) => component,
            Program::Script(script) => {
                let sources = ScriptDispatch {
                    http: http_rx,
                    websocket: ws_rx,
                };
                match script
                    .run(store, &self.plugin_root, sources, generation)
                    .await
                {
                    Ok(handle) => {
                        *self.driver.lock().await = Some(handle);
                        return Ok(());
                    }
                    Err(error) => {
                        self.stop().await;
                        return Err(error);
                    }
                }
            }
        };
        let api_level = self.api_level;
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<V4Command>();
        let linker = self.build_linker()?;
        let component = component.clone();
        let plugin_name = self.name.clone();
        let register_state = Arc::clone(&self.register_state);

        let (ready_tx, ready_rx) = oneshot::channel::<Result<()>>();

        let task = v4_runtime().spawn(async move {
            // 手动走 pre + instantiate，是为了拿到 raw `Instance`：HTTP 处理导出要在
            // 它上面单独做一次**可失败**的查找，没实现的插件不能因此实例化失败。
            let instance = match linker.instantiate_pre(&component) {
                Ok(pre) => match pre.instantiate_async(&mut store).await {
                    Ok(instance) => instance,
                    Err(err) => {
                        let _ = ready_tx.send(Err(anyhow::anyhow!(
                            "Failed to instantiate plugin component for api_level=4. detail: {err:#}"
                        )));
                        return;
                    }
                },
                Err(err) => {
                    let _ = ready_tx.send(Err(anyhow::anyhow!(
                        "Failed to link plugin component for api_level=4. detail: {err:#}"
                    )));
                    return;
                }
            };

            let world = match if api_level == 5 {
                PsysWebV5Bindings::new(&mut store, &instance).map(GuestWorld::V5)
            } else {
                PsysWorldV4::new(&mut store, &instance).map(GuestWorld::V4)
            } {
                Ok(world) => world,
                Err(err) => {
                    let _ = ready_tx.send(Err(anyhow::anyhow!(
                        "Failed to load api level {api_level} world exports. detail: {err:#}"
                    )));
                    return;
                }
            };

            // 没导出就是 None，调用 http-server.start 时再报错给插件。
            let http_export = match PsysPluginHttpExport::new(&mut store, &instance) {
                Ok(export) => Some(export),
                Err(_) => {
                    log::debug!(
                        "[plugin:{plugin_name}] no http handler export; http-server is unavailable"
                    );
                    None
                }
            };

            // CanopusConnect 消息处理导出同理：没有就是 None，`listen` 时由登记表报错。
            let canopus_export = match PsysPluginCanopusconnectExport::new(&mut store, &instance) {
                Ok(export) => Some(export),
                Err(_) => None,
            };
            register_state.set_canopus_export(canopus_export.is_some());

            // 资源安装处理导出：没有就是 None，前端调用时拿到明确的「插件不支持」。
            let resource_export = match PsysPluginResourceInstallExport::new(&mut store, &instance) {
                Ok(export) => Some(export),
                Err(_) => None,
            };
            register_state.set_resource_export(resource_export.is_some());

            let result = store
                .run_concurrent(async |accessor| {
                    if let Err(err) = world.on_load(accessor).await {
                        let _ = ready_tx.send(Err(anyhow::anyhow!(
                            "Failed to execute the plugin on-load callback: {err:#}"
                        )));
                        return;
                    }
                    let _ = ready_tx.send(Ok(()));

                    let events = &world;
                    let http = http_export
                        .as_ref()
                        .map(|export| export.astrobox_psys_plugin_v4_http());
                    let canopus = canopus_export
                        .as_ref()
                        .map(|export| export.astrobox_psys_plugin_v4_canopusconnect());
                    let resource = resource_export
                        .as_ref()
                        .map(|export| export.astrobox_psys_plugin_v4_resource_install());
                    let mut in_flight = FuturesUnordered::new();

                    // 各通道共用一个实例，在等待宿主回调时继续接收其他事件。
                    loop {
                        tokio::select! {
                            command = cmd_rx.recv() => {
                                let Some(command) = command else { break };
                                in_flight.push(Either::Left(Either::Left(
                                    dispatch(&plugin_name, events, canopus, resource, accessor, command),
                                )));
                            }
                            request = http_rx.recv() => {
                                let Some(request) = request else { continue };
                                match http {
                                    Some(http) => in_flight.push(Either::Left(Either::Right(
                                        dispatch_http(&plugin_name, http, accessor, request),
                                    ))),
                                    None => {
                                        let _ = request.reply.send(Err(
                                            "plugin does not export astrobox:psys-plugin-v4/http"
                                                .to_string(),
                                        ));
                                    }
                                }
                            }
                            message = ws_rx.recv() => {
                                // 发送端在 Store 里，driver 活着它就不会关。
                                let Some(message) = message else { continue };
                                in_flight.push(Either::Right(Either::Left(
                                    dispatch_ws(&plugin_name, events, accessor, message),
                                )));
                            }
                            message = socket_rx.recv() => {
                                let Some(message) = message else { continue };
                                in_flight.push(Either::Right(Either::Right(
                                    dispatch_socket(&plugin_name, events, accessor, message),
                                )));
                            }
                            // 只在有在途调用时才 poll，否则 FuturesUnordered 会立刻
                            // 返回 None 把这里变成忙等。
                            Some(()) = in_flight.next(), if !in_flight.is_empty() => {}
                        }
                    }

                    // 通道关闭说明插件正在停，等在途的调用收尾再退出。
                    while in_flight.next().await.is_some() {}
                })
                .await;

            if let Err(err) = result {
                log::error!("[plugin:{plugin_name}] api level 4 driver exited with error: {err}");
            }
        });

        let ready = if api_level == 5 {
            match tokio::time::timeout(std::time::Duration::from_secs(30), ready_rx).await {
                Ok(ready) => ready,
                Err(_) => Ok(Err(anyhow::anyhow!("API level 5 startup timed out"))),
            }
        } else {
            ready_rx.await
        };
        // 启动失败时释放已申请的网络资源，避免影响回滚后的实例。
        match ready {
            Ok(Ok(())) => {
                let mut guard = self.driver.lock().await;
                *guard = Some(DriverHandle {
                    cmd_tx,
                    task,
                    generation,
                });
                Ok(())
            }
            Ok(Err(err)) => {
                task.abort();
                self.sockets.close_all();
                self.websockets.close_all();
                self.http_servers.stop_all().await;
                Err(err)
            }
            Err(_) => {
                task.abort();
                self.sockets.close_all();
                self.websockets.close_all();
                self.http_servers.stop_all().await;
                Err(anyhow::anyhow!(
                    "api level 4 driver for plugin '{}' exited before reporting readiness",
                    self.name
                ))
            }
        }
    }

    pub(crate) async fn stop(&self) {
        // 先停监听、断开连接，避免插件都停了端口还开着、消息还往已经没了的 driver 里送。
        self.sockets.close_all();
        self.websockets.close_all();
        self.http_servers.stop_all().await;

        let handle = {
            let mut guard = self.driver.lock().await;
            guard.take()
        };
        if let Some(handle) = handle {
            // 丢掉发送端让 driver 自己收尾，再等它结束；卡住就硬停。
            drop(handle.cmd_tx);
            let mut task = handle.task;
            if tokio::time::timeout(std::time::Duration::from_secs(5), &mut task)
                .await
                .is_err()
            {
                log::warn!(
                    "[plugin:{}] api level 4 driver did not stop in time; aborting",
                    self.name
                );
                // 等待旧实例释放预打开的目录句柄，再清理缓存或替换插件。
                task.abort();
                let _ = tokio::time::timeout(std::time::Duration::from_secs(1), task).await;
            }
        }
    }

    pub(crate) fn web_html(&self) -> Option<&str> {
        self.web_html.as_deref()
    }

    pub(crate) async fn web_request(
        &self,
        generation: u64,
        method: String,
        payload: String,
    ) -> Result<String> {
        anyhow::ensure!(self.web_html.is_some(), "plugin has no web frontend");
        v5::validate_name(&method)?;
        v5::validate_json(&payload)?;
        let permit = Arc::clone(&self.web_slots)
            .try_acquire_owned()
            .context("plugin web IPC queue is full")?;
        let (reply, response) = oneshot::channel();
        {
            let driver = self.driver.lock().await;
            let handle = driver
                .as_ref()
                .filter(|handle| handle.generation == generation)
                .context("plugin web frontend is no longer active")?;
            handle
                .cmd_tx
                .send(V4Command::WebRequest {
                    method,
                    payload,
                    reply,
                    _permit: permit,
                })
                .map_err(|_| anyhow::anyhow!("plugin backend is no longer running"))?;
        }
        let result = tokio::time::timeout(std::time::Duration::from_secs(15), response)
            .await
            .context("plugin web IPC timed out")??
            .map_err(anyhow::Error::msg)?;
        v5::validate_json(&result)?;
        Ok(result)
    }

    pub(crate) async fn send(&self, command: V4Command) -> Result<()> {
        let guard = self.driver.lock().await;
        let Some(handle) = guard.as_ref() else {
            return Err(anyhow::anyhow!(
                "Plugin '{}' instance is not initialized",
                self.name
            ));
        };
        handle
            .cmd_tx
            .send(command)
            .map_err(|_| anyhow::anyhow!("Plugin '{}' driver is no longer running", self.name))
    }
}

enum GuestWorld {
    V4(PsysWorldV4),
    V5(PsysWebV5Bindings),
}

impl GuestWorld {
    async fn on_load(&self, accessor: &wasmtime::component::Accessor<PluginCtxV4>) -> Result<()> {
        match self {
            Self::V4(world) => world
                .astrobox_psys_plugin_v4_lifecycle()
                .call_on_load(accessor)
                .await
                .map_err(anyhow::Error::from),
            Self::V5(world) => world
                .astrobox_psys_web_v5_backend()
                .call_on_load(accessor)
                .await
                .map_err(anyhow::Error::from)?
                .map_err(anyhow::Error::msg),
        }
    }

    async fn on_event(
        &self,
        accessor: &wasmtime::component::Accessor<PluginCtxV4>,
        kind: plugin_event::EventType,
        payload: String,
    ) -> wasmtime::Result<()> {
        match self {
            Self::V4(world) => world
                .astrobox_psys_plugin_v4_event()
                .call_on_event(accessor, kind, payload)
                .await
                .map(|_| ()),
            Self::V5(world) => {
                world
                    .astrobox_psys_web_v5_backend()
                    .call_on_event(accessor, v5::event_kind(kind).0, payload)
                    .await
            }
        }
    }

    fn legacy_ui(&self) -> wasmtime::Result<&plugin_event::Guest> {
        match self {
            Self::V4(world) => Ok(world.astrobox_psys_plugin_v4_event()),
            Self::V5(_) => Err(wasmtime::Error::msg("API level 5 has no legacy UI")),
        }
    }
}

/// 把一次 HTTP 请求交给插件的 handler，结果回给 hyper 侧。
async fn dispatch_http(
    plugin_name: &str,
    http: &crate::v4::bindings_http::exports::astrobox::psys_plugin_v4::http::Guest,
    accessor: &wasmtime::component::Accessor<PluginCtxV4>,
    dispatch: HttpDispatch,
) {
    let HttpDispatch {
        server_id,
        request,
        reply,
    } = dispatch;
    let result = http
        .call_handle(accessor, server_id, request)
        .await
        .map_err(|err| {
            log::error!("[plugin:{plugin_name}] http handler failed: {err}");
            err.to_string()
        });
    let _ = reply.send(result);
}

/// 推送方式的一条 WebSocket 消息：作为插件消息交给 `on-event`，处理完再放读任务去读下一条。
/// 回调失败也要放行，否则这个连接就再也不读了。
async fn dispatch_ws(
    plugin_name: &str,
    events: &GuestWorld,
    accessor: &wasmtime::component::Accessor<PluginCtxV4>,
    dispatch: WsDispatch,
) {
    let WsDispatch { message, done } = dispatch;
    if let Err(err) = events
        .on_event(accessor, plugin_event::EventType::PluginMessage, message)
        .await
    {
        log::error!("[plugin:{plugin_name}] websocket message handler failed: {err}");
    }
    let _ = done.send(());
}

/// 推送方式的一条原始 Socket 事件：同样作为带 `host: true` 的插件消息交给 `on-event`，
/// 处理完再放读/监听任务继续下一条。
async fn dispatch_socket(
    plugin_name: &str,
    events: &GuestWorld,
    accessor: &wasmtime::component::Accessor<PluginCtxV4>,
    dispatch: SocketDispatch,
) {
    let SocketDispatch { message, done } = dispatch;
    if let Err(err) = events
        .on_event(accessor, plugin_event::EventType::PluginMessage, message)
        .await
    {
        log::error!("[plugin:{plugin_name}] socket event handler failed: {err}");
    }
    let _ = done.send(());
}

/// 执行一条命令；错误只记日志，不能让 driver 退出。
async fn dispatch(
    plugin_name: &str,
    events: &GuestWorld,
    canopus: Option<&crate::v4::bindings_canopusconnect::exports::astrobox::psys_plugin_v4::canopusconnect::Guest>,
    resource: Option<&crate::v4::bindings_resource_install::exports::astrobox::psys_plugin_v4::resource_install::Guest>,
    accessor: &wasmtime::component::Accessor<PluginCtxV4>,
    command: V4Command,
) {
    let result = match command {
        V4Command::WebRequest {
            method,
            payload,
            reply,
            _permit,
        } => {
            if !reply.is_closed() {
                let result = match events {
                    GuestWorld::V5(world) => world
                        .astrobox_psys_web_v5_backend()
                        .call_on_web_request(accessor, method, payload)
                        .await
                        .map_err(|error| error.to_string())
                        .and_then(|result| result),
                    GuestWorld::V4(_) => Err("plugin has no API level 5 web backend".to_string()),
                };
                let _ = reply.send(result);
            }
            return;
        }
        V4Command::Event {
            event_type,
            payload,
        } => events.on_event(accessor, event_type, payload).await,
        V4Command::UiEvent {
            event_id,
            event,
            payload,
        } => match events.legacy_ui() {
            Ok(ui) => ui
                .call_on_ui_event(accessor, event_id, event, payload)
                .await
                .map(|_| ()),
            Err(err) => Err(err),
        },
        V4Command::UiRender { element_id } => match events.legacy_ui() {
            Ok(ui) => ui.call_on_ui_render(accessor, element_id).await,
            Err(err) => Err(err),
        },
        V4Command::CardRender { card_id } => match events.legacy_ui() {
            Ok(ui) => ui.call_on_card_render(accessor, card_id).await,
            Err(err) => Err(err),
        },
        V4Command::CanopusConnectMessage {
            addr,
            module,
            payload,
        } => match canopus {
            Some(canopus) => {
                canopus
                    .call_on_message(accessor, addr, module, payload)
                    .await
            }
            None => {
                log::debug!(
                    "[plugin:{plugin_name}] no canopusconnect handler export; message dropped"
                );
                Ok(())
            }
        },
        V4Command::ResourceInstall { request, reply } => {
            // 结果要回给等着的前端，不走下面「只记日志」的通用收尾。
            let outcome = match resource {
                Some(resource) => resource
                    .call_on_install(accessor, request.into())
                    .await
                    .map(Into::into)
                    .map_err(|err| {
                        log::error!(
                            "[plugin:{plugin_name}] resource install handler failed: {err}"
                        );
                        err.to_string()
                    }),
                None => Err(
                    "plugin does not export astrobox:psys-plugin-v4/resource-install".to_string(),
                ),
            };
            let _ = reply.send(outcome);
            return;
        }
    };

    if let Err(err) = result {
        log::error!("[plugin:{plugin_name}] api level 4 callback failed: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn level4_storage_import_is_optional() {
        let engine = create_engine().unwrap();
        let linker = PluginRuntimeV4::build_linker_for(&engine, 4).unwrap();
        for wat in crate::api::host::storage::test_components("psys-host-v4") {
            let component = Component::new(&engine, wat).unwrap();
            linker.instantiate_pre(&component).unwrap();
        }
    }

    #[test]
    fn v5_linker_does_not_link_the_v4_socket_interface() {
        let engine = create_engine().unwrap();
        let component = Component::new(&engine, r#"
            (component
              (type $socket (instance
                (export "tcp-set-nodelay" (func (param "id" u32) (param "nodelay" bool) (result (result (error string)))))
              ))
              (import "astrobox:psys-host-v4/socket" (instance (type $socket)))
            )
        "#).unwrap();
        assert!(
            PluginRuntimeV4::build_linker_for(&engine, 4)
                .unwrap()
                .instantiate_pre(&component)
                .is_ok()
        );
        assert!(
            PluginRuntimeV4::build_linker_for(&engine, 5)
                .unwrap()
                .instantiate_pre(&component)
                .is_err()
        );
    }

    #[test]
    #[ignore = "needs a prebuilt level 5 component; set ASTROBOX_V5_TEST_COMPONENT"]
    fn level5_component_satisfies_host_contract() {
        let path =
            std::env::var_os("ASTROBOX_V5_TEST_COMPONENT").expect("build e2e/guest-v5 first");
        let (engine, _) = v5::engine().expect("engine");
        let component = Component::from_file(&engine, path).expect("compile v5 component");
        for expected in [
            "wasi:sockets/types@0.3.0",
            "wasi:sockets/ip-name-lookup@0.3.0",
        ] {
            assert!(
                component
                    .component_type()
                    .imports(&engine)
                    .any(|(name, _)| name == expected)
            );
        }
        PluginRuntimeV4::build_linker_for(&engine, 5)
            .expect("actual v5 host linker")
            .instantiate_pre(&component)
            .expect("link v5 component");
        assert!(
            component
                .component_type()
                .exports(&engine)
                .any(|(name, _)| name == "astrobox:psys-web-v5/backend")
        );
        assert!(
            !component
                .component_type()
                .imports(&engine)
                .any(|(name, _)| name == "astrobox:psys-host-v4/ui"
                    || name == "astrobox:psys-host-v4/register")
        );
    }

    /// 用真实的 Level 4 插件组件校验宿主契约。
    ///
    /// `instantiate_pre` 会把组件声明的**全部导入**拿去和 linker 里注册的做类型匹配，
    /// 因此这条断言同时覆盖了：v4 的 15 个宿主接口签名是否与 WIT 一致、WASI p2/p3
    /// 是否都装齐（Rust guest 的 std 仍按 p2 链接）、以及 `async func` 的类型是否对得上。
    ///
    /// 需要先构建被测组件，默认跳过：
    ///   cargo build --release --target wasm32-wasip2   # 在插件工程里
    ///   ASTROBOX_V4_TEST_COMPONENT=/path/to/plugin.wasm \
    ///     cargo test -p pluginsystem --manifest-path src-tauri/Cargo.toml \
    ///     v4::runtime::tests::level4_component_satisfies_host_contract -- --ignored --nocapture
    #[test]
    #[ignore = "needs a prebuilt level 4 component; set ASTROBOX_V4_TEST_COMPONENT"]
    fn level4_component_satisfies_host_contract() {
        let Ok(path) = std::env::var("ASTROBOX_V4_TEST_COMPONENT") else {
            panic!("set ASTROBOX_V4_TEST_COMPONENT to a built level 4 plugin component");
        };
        let bytes = fs::read(&path).expect("read component");

        let engine = create_engine().expect("engine");
        let component = Component::new(&engine, &bytes).expect("compile component");

        let linker = PluginRuntimeV4::build_linker_for(&engine, 4).expect("actual v4 host linker");

        // 这一步就是契约校验：缺任何一个导入、或签名对不上都会在这里报错。
        linker
            .instantiate_pre(&component)
            .expect("level 4 component imports must be fully satisfied by the host");

        // 若被测组件用的是 `psys-world-v4-http`，顺带确认 HTTP 处理导出真的在，
        // 也就是宿主查找用的名字和 WIT 对得上。
        let exports: Vec<_> = component
            .component_type()
            .exports(&engine)
            .map(|(name, _)| name.to_string())
            .collect();
        if std::env::var("ASTROBOX_V4_TEST_EXPECT_HTTP").is_ok() {
            assert!(
                exports
                    .iter()
                    .any(|name| name.starts_with("astrobox:psys-plugin-v4/http")),
                "component should export astrobox:psys-plugin-v4/http, got: {exports:?}"
            );
        }
    }
}
