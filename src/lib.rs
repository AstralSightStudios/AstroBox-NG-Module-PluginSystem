use anyhow::Result;
use futures_util::FutureExt;
use manager::PluginManager;
use once_cell::sync::{Lazy, OnceCell};
use serde::Serialize;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::{
    Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::{cell::RefCell, path::PathBuf, thread};
use frontbridge::runtime::AppHandle;
use tauri::Emitter;
use tokio::sync::{mpsc, oneshot};

pub mod account_bridge;
pub mod api;
pub mod bindings {
    wasmtime::component::bindgen!({
        path: "wit",
        world: "psys-world",
        with:{
            "astrobox:psys-host/ui/element": crate::api::host::ui::Element,
            "astrobox:psys-host/ui-v3/element": crate::api::host::v3::ui::Element,
        },
        imports: {
            "astrobox:psys-host/os/arch": async | store,
            "astrobox:psys-host/os/hostname": async | store,
            "astrobox:psys-host/os/locale": async | store,
            "astrobox:psys-host/os/platform": async | store,
            "astrobox:psys-host/os/version": async | store,
            "astrobox:psys-host/os/astrobox-language": async | store,
            "astrobox:psys-host/os/appearance": async | store,
            "astrobox:psys-host/os/timezone-offset-minutes": async | store,
            "astrobox:psys-host/transport/send": async | store,
            "astrobox:psys-host/transport/request": async | store,
            "astrobox:psys-host/clipboard/read-text": async | store,
            "astrobox:psys-host/clipboard/write-text": async | store,
            "astrobox:psys-host/dialog/show-dialog": async | store,
            "astrobox:psys-host/dialog/pick-file": async | store,
            "astrobox:psys-host/dialog/save-file-start": async | store,
            "astrobox:psys-host/dialog/save-file-write-chunk": async | store,
            "astrobox:psys-host/dialog/save-file-finish": async | store,
            "astrobox:psys-host/dialog/save-file-abort": async | store,
            "astrobox:psys-host/device/get-device-list": async | store,
            "astrobox:psys-host/device/get-connected-device-list": async | store,
            "astrobox:psys-host/device/disconnect-device": async | store,
            "astrobox:psys-host/register/register-transport-recv": async | store,
            "astrobox:psys-host/register/register-interconnect-recv": async | store,
            "astrobox:psys-host/register/register-deeplink-action": async | store,
            "astrobox:psys-host/register/register-provider": async | store,
            "astrobox:psys-host/register/register-card": async | store,
            "astrobox:psys-host/timer/set-timeout": async | store,
            "astrobox:psys-host/timer/set-interval": async | store,
            "astrobox:psys-host/timer/clear-timer": async | store,
            "astrobox:psys-host/interconnect/send-qaic-message": async | store,
            "astrobox:psys-host/thirdpartyapp/launch-qa": async | store,
            "astrobox:psys-host/thirdpartyapp/get-thirdparty-app-list": async | store,
            "astrobox:psys-host/watchface/get-watchface-list": async | store,
            "astrobox:psys-host/watchface/set-current-watchface": async | store,
            "astrobox:psys-host/i18n/load-json": async | store,
            "astrobox:psys-host/ui-v3/get-render-size": async | store,
            default: trappable
        },
        exports: {
            default: async,
        }
    });
}
pub mod bindings_v3 {
    wasmtime::component::bindgen!({
        path: "wit",
        world: "psys-world-v3",
        with:{
            "astrobox:psys-host/ui-v3/element": crate::api::host::v3::ui::Element,
        },
        imports: {
            "astrobox:psys-host/os/arch": async | store,
            "astrobox:psys-host/os/hostname": async | store,
            "astrobox:psys-host/os/locale": async | store,
            "astrobox:psys-host/os/platform": async | store,
            "astrobox:psys-host/os/version": async | store,
            "astrobox:psys-host/os/astrobox-language": async | store,
            "astrobox:psys-host/os/appearance": async | store,
            "astrobox:psys-host/os/timezone-offset-minutes": async | store,
            "astrobox:psys-host/transport/send": async | store,
            "astrobox:psys-host/transport/request": async | store,
            "astrobox:psys-host/clipboard/read-text": async | store,
            "astrobox:psys-host/clipboard/write-text": async | store,
            "astrobox:psys-host/dialog/show-dialog": async | store,
            "astrobox:psys-host/dialog/pick-file": async | store,
            "astrobox:psys-host/dialog/save-file-start": async | store,
            "astrobox:psys-host/dialog/save-file-write-chunk": async | store,
            "astrobox:psys-host/dialog/save-file-finish": async | store,
            "astrobox:psys-host/dialog/save-file-abort": async | store,
            "astrobox:psys-host/device/get-device-list": async | store,
            "astrobox:psys-host/device/get-connected-device-list": async | store,
            "astrobox:psys-host/device/disconnect-device": async | store,
            "astrobox:psys-host/register/register-transport-recv": async | store,
            "astrobox:psys-host/register/register-interconnect-recv": async | store,
            "astrobox:psys-host/register/register-deeplink-action": async | store,
            "astrobox:psys-host/register/register-provider": async | store,
            "astrobox:psys-host/register/register-card": async | store,
            "astrobox:psys-host/timer/set-timeout": async | store,
            "astrobox:psys-host/timer/set-interval": async | store,
            "astrobox:psys-host/timer/clear-timer": async | store,
            "astrobox:psys-host/interconnect/send-qaic-message": async | store,
            "astrobox:psys-host/thirdpartyapp/launch-qa": async | store,
            "astrobox:psys-host/thirdpartyapp/get-thirdparty-app-list": async | store,
            "astrobox:psys-host/watchface/get-watchface-list": async | store,
            "astrobox:psys-host/watchface/set-current-watchface": async | store,
            "astrobox:psys-host/i18n/load-json": async | store,
            "astrobox:psys-host/ui-v3/get-render-size": async | store,
            default: trappable
        },
        exports: {
            default: async,
        }
    });
}
pub mod interconnect_link;
pub mod manager;
pub mod manifest;
pub mod plugin;
pub mod provider_action_bridge;
pub mod resource_install;
mod file_install;
pub mod storage;
mod transport_runtime;
mod v4;
pub mod v5;

pub const PLUGINSYSTEM_READY_EVENT: &str = "astrobox://pluginsystem/ready";
pub const PLUGINSYSTEM_PROGRESS_EVENT: &str = "astrobox://pluginsystem/progress";
// Shared with the frontend so every WebView can refresh its plugin list and
// rerender an active plugin after a runtime replacement.
pub const PLUGIN_LIST_CHANGED_EVENT: &str = "astrobox:plugin-list-changed";

#[derive(Debug, Serialize, Clone)]
struct PluginSystemReadyPayload {
    ok: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    errors: Vec<String>,
}

#[derive(Debug, Serialize, Clone)]
pub struct PluginSystemProgressPayload {
    pub plugin: String,
    pub stage: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

type PluginManagerFuture<'pm, R> = Pin<Box<dyn Future<Output = R> + Send + 'pm>>;
type CommandFuture<'pm> = Pin<Box<dyn Future<Output = ()> + Send + 'pm>>;
enum Command {
    Exec(Box<dyn for<'pm> FnOnce(&'pm mut PluginManager) -> CommandFuture<'pm> + Send>),
}
static PLUGIN_TX: OnceCell<mpsc::UnboundedSender<Command>> = OnceCell::new();
static PLUGINSYSTEM_INIT_STATE: Lazy<Mutex<Option<PluginSystemReadyPayload>>> =
    Lazy::new(|| Mutex::new(None));
static RESOURCE_TRANSFER_PAUSE_COUNT: AtomicUsize = AtomicUsize::new(0);

pub struct ResourceTransferGuard;

pub fn begin_resource_transfer() -> ResourceTransferGuard {
    RESOURCE_TRANSFER_PAUSE_COUNT.fetch_add(1, Ordering::AcqRel);
    ResourceTransferGuard
}

impl Drop for ResourceTransferGuard {
    fn drop(&mut self) {
        RESOURCE_TRANSFER_PAUSE_COUNT.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(crate) async fn wait_for_plugin_initialization_slot() {
    while RESOURCE_TRANSFER_PAUSE_COUNT.load(Ordering::Acquire) > 0 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

thread_local! {
    static PM_IN_THREAD: RefCell<Option<*mut PluginManager>> = const { RefCell::new(None) };
}
static PLUGIN_THREAD_ID: OnceCell<thread::ThreadId> = OnceCell::new();

fn store_init_state(payload: &PluginSystemReadyPayload) {
    let mut guard = PLUGINSYSTEM_INIT_STATE
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    *guard = Some(payload.clone());
}

fn panic_payload_to_string(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        return (*message).to_string();
    }
    if let Some(message) = payload.downcast_ref::<String>() {
        return message.clone();
    }
    "unknown panic payload".to_string()
}

pub fn emit_last_init_state(app_handle: &AppHandle) -> bool {
    let payload = {
        let guard = PLUGINSYSTEM_INIT_STATE
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        guard.clone()
    };

    if let Some(payload) = payload {
        if let Err(err) = app_handle.emit(PLUGINSYSTEM_READY_EVENT, &payload) {
            log::error!("Failed to emit plugin system init event: {err}");
        }
        return true;
    }

    false
}

pub fn init(dir: PathBuf, app_handle: AppHandle) -> Result<()> {
    let (tx, mut rx) = mpsc::unbounded_channel::<Command>();

    std::thread::spawn(move || {
        log::info!("Building multi_thread plugin runtime...");
        let mut rt_builder = tokio::runtime::Builder::new_multi_thread();
        rt_builder.thread_name("astrobox-psys").enable_all();
        #[cfg(any(target_os = "android", target_os = "ios"))]
        rt_builder.worker_threads(2);
        let runtime = match rt_builder.build() {
            Ok(rt) => rt,
            Err(e) => {
                log::error!("Failed to build runtime: {e}");
                let payload = PluginSystemReadyPayload {
                    ok: false,
                    errors: vec![format!("Failed to build plugin runtime: {e}")],
                };
                store_init_state(&payload);
                if let Err(err) = app_handle.emit(PLUGINSYSTEM_READY_EVENT, &payload) {
                    log::error!("Failed to emit plugin system init event: {err}");
                }
                return;
            }
        };

        let dir_cl = dir.clone();
        runtime.block_on(async move {
            let app_handle_for_event = app_handle.clone();
            let mut pm = PluginManager::new(dir, app_handle);

            tokio::task::block_in_place(|| {
                PM_IN_THREAD.with(|cell| *cell.borrow_mut() = Some(&mut pm as *mut _));
                if PLUGIN_THREAD_ID.set(thread::current().id()).is_err() {
                    log::error!("PLUGIN_THREAD_ID 已设置");
                }
            });

            log::info!(
                "Loading plugins from dir {}",
                dir_cl.to_string_lossy().to_string()
            );
            let init_report = AssertUnwindSafe(pm.load_from_dir()).catch_unwind().await;
            let payload = match init_report {
                Ok(Ok(ref errors)) => PluginSystemReadyPayload {
                    ok: errors.is_empty(),
                    errors: errors.clone(),
                },
                Ok(Err(ref err)) => {
                    log::error!("PluginManager init failed: {err}");
                    PluginSystemReadyPayload {
                        ok: false,
                        errors: vec![err.to_string()],
                    }
                }
                Err(panic_payload) => {
                    let detail = panic_payload_to_string(panic_payload.as_ref());
                    log::error!("PluginManager init panicked: {detail}");
                    PluginSystemReadyPayload {
                        ok: false,
                        errors: vec![format!("Plugin manager init panicked: {detail}")],
                    }
                }
            };

            store_init_state(&payload);
            if let Err(err) = app_handle_for_event.emit(PLUGINSYSTEM_READY_EVENT, &payload) {
                log::error!("Failed to emit plugin system init event: {err}");
            }

            while let Some(cmd) = rx.recv().await {
                match cmd {
                    Command::Exec(task) => {
                        let task_result = AssertUnwindSafe(task(&mut pm)).catch_unwind().await;
                        if let Err(panic_payload) = task_result {
                            let detail = panic_payload_to_string(panic_payload.as_ref());
                            log::error!("Plugin command panicked: {detail}");
                        }
                    }
                }
            }
        });
    });

    PLUGIN_TX
        .set(tx)
        .map_err(|_| corelib::anyhow_site!("Plugin system already initialised"))
}

pub fn with_plugin_manager_sync<F, R>(f: F) -> Result<R>
where
    F: FnOnce(&mut PluginManager) -> R,
{
    debug_assert_eq!(
        Some(thread::current().id()),
        PLUGIN_THREAD_ID.get().copied(),
        "with_plugin_manager_sync must be called from the plugin thread"
    );

    unsafe {
        PM_IN_THREAD.with(|cell| {
            let pm_ptr = cell
                .borrow()
                .ok_or_else(|| corelib::anyhow_site!("PluginManager TLS not set"))?
                as *mut PluginManager;
            Ok(f(&mut *pm_ptr))
        })
    }
}

pub async fn with_plugin_manager_async<F, R>(f: F) -> Result<R>
where
    F: for<'pm> FnOnce(&'pm mut PluginManager) -> PluginManagerFuture<'pm, R> + Send + 'static,
    R: Send + 'static,
{
    // 通过插件命令队列来路由异步工作。
    // 这可以避免在之前的Guest任务仍在运行时重新进入PluginManager

    let (tx, rx) = oneshot::channel();
    let cmd = Command::Exec(Box::new(move |pm| {
        let fut = f(pm);
        Box::pin(async move {
            let result = fut.await;
            let _ = tx.send(result);
        })
    }));

    PLUGIN_TX
        .get()
        .ok_or_else(|| corelib::anyhow_site!("Plugin system not initialised"))?
        .send(cmd)
        .map_err(|e| corelib::anyhow_site!("Plugin thread unexpectedly closed. error={:?}", e))?;

    rx.await
        .map_err(|_| corelib::anyhow_site!("Plugin thread dropped the response"))
}
