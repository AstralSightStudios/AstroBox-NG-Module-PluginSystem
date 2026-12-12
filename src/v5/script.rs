//! The bundled interpreters are ordinary WASI preview 1 command modules. Each
//! plugin has its own instance and private pipes; script callbacks run serially.

use std::io::{Cursor, Read};
use std::path::Path;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream};
use tokio::sync::{mpsc, oneshot};
use wasmtime_v4::{Engine, Linker, Module, Store, StoreLimits, StoreLimitsBuilder};
use wasmtime_wasi_v4::cli::{AsyncStdinStream, AsyncStdoutStream};
use wasmtime_wasi_v4::{FsPerms, WasiCtxBuilder, p1::WasiP1Ctx};

use super::script_bridge::{self, ScriptAccessor, wire};
use crate::manifest::PluginRuntimeKind;
use crate::resource_install::ResourceInstallOutcome;
use crate::v4::bindings::astrobox::psys_host_v4::http_server::Response;
use crate::v4::bindings_resource_install::exports::astrobox::psys_plugin_v4::resource_install::{
    InstallOutcome, InstallRequest,
};
use crate::v4::ctx::PluginCtxV4;
use crate::v4::http_server::HttpDispatch;
use crate::v4::runtime::{DriverHandle, V4Command, v4_runtime};
use crate::v4::stdio::PluginStdioStreamV4;
use crate::v4::websocket::WsDispatch;
use crate::v5;

const QUICKJS: &[u8] = include_bytes!("../../runtime-assets/quickjs-ng-0.18.0.wasm");
const CPYTHON: &[u8] = include_bytes!("../../runtime-assets/cpython-3.15.2-wasi-sdk-33.zip");
// A 16 MiB HTTP body fits after base64 plus headers. Web IPC keeps its separate 256 KiB limit.
const MAX_FRAME: usize = 24 << 20;
const GUEST_TURN_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_HOST_CALLS: usize = 4096;

pub(crate) struct ScriptDispatch {
    pub(crate) http: mpsc::UnboundedReceiver<HttpDispatch>,
    pub(crate) websocket: mpsc::UnboundedReceiver<WsDispatch>,
}

struct Assets {
    module: Module,
    dir: tempfile::TempDir,
}

impl Assets {
    fn load(engine: &Engine, kind: PluginRuntimeKind) -> Result<Arc<Self>> {
        static JS: Mutex<Weak<Assets>> = Mutex::new(Weak::new());
        static PY: Mutex<Weak<Assets>> = Mutex::new(Weak::new());
        let mut cache = match kind {
            PluginRuntimeKind::JavaScript => &JS,
            PluginRuntimeKind::Python => &PY,
            PluginRuntimeKind::Component => anyhow::bail!("not a script interpreter"),
        }
        .lock()
        .unwrap_or_else(|err| err.into_inner());
        if let Some(assets) = cache.upgrade() {
            return Ok(assets);
        }

        let dir = tempfile::Builder::new()
            .prefix("astrobox-interpreter-")
            .tempdir()?;
        std::fs::write(dir.path().join("host-catalog.json"), script_bridge::CATALOG)?;
        let module = match kind {
            PluginRuntimeKind::JavaScript => {
                std::fs::write(
                    dir.path().join("bootstrap.mjs"),
                    include_str!("bootstrap.mjs"),
                )?;
                Module::new(engine, QUICKJS).map_err(anyhow::Error::from)?
            }
            PluginRuntimeKind::Python => {
                let mut zip = zip::ZipArchive::new(Cursor::new(CPYTHON))?;
                let mut wasm = Vec::new();
                zip.by_name("python.wasm")?.read_to_end(&mut wasm)?;
                for index in 0..zip.len() {
                    let mut file = zip.by_index(index)?;
                    let path = file
                        .enclosed_name()
                        .context("invalid path in bundled CPython")?;
                    if file.is_file() && path.starts_with("lib") {
                        let dest = dir.path().join(path);
                        if let Some(parent) = dest.parent() {
                            std::fs::create_dir_all(parent)?;
                        }
                        std::io::copy(&mut file, &mut std::fs::File::create(dest)?)?;
                    }
                }
                std::fs::write(
                    dir.path().join("bootstrap.py"),
                    include_str!("bootstrap.py"),
                )?;
                Module::new(engine, wasm).map_err(anyhow::Error::from)?
            }
            PluginRuntimeKind::Component => unreachable!(),
        };
        let assets = Arc::new(Self { module, dir });
        *cache = Arc::downgrade(&assets);
        Ok(assets)
    }
}

pub(crate) struct ScriptRuntime {
    kind: PluginRuntimeKind,
    entry: String,
    assets: Arc<Assets>,
}

struct WasiState {
    wasi: WasiP1Ctx,
    limits: StoreLimits,
}

impl ScriptRuntime {
    pub(crate) fn new(engine: &Engine, kind: PluginRuntimeKind, entry: &str) -> Result<Self> {
        Ok(Self {
            kind,
            entry: entry.to_owned(),
            assets: Assets::load(engine, kind)?,
        })
    }

    pub(crate) async fn run(
        &self,
        mut host_store: Store<PluginCtxV4>,
        plugin_root: &Path,
        sources: ScriptDispatch,
        generation: u64,
    ) -> Result<DriverHandle> {
        let name = host_store.data().plugin_name().to_owned();
        let (runner, pipe) = self.start(
            host_store.engine(),
            plugin_root,
            &name,
            host_store.data().storage.mounts(),
        )?;
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ready_tx, ready_rx) = oneshot::channel();
        let websockets = host_store.data().websockets();
        let servers = host_store.data().http_servers();
        let registrations = host_store.data().register_state();
        let task = v4_runtime().spawn(async move {
            let result = tokio::select! {
                result = runner => result,
                result = host_store.run_concurrent(async |accessor| {
                    let accessor = accessor.with_getter::<PluginCtxV4>(|ctx| ctx);
                    supervise(pipe, &accessor, cmd_rx, sources, ready_tx).await
                }) => result.map_err(anyhow::Error::from).and_then(|result| result),
            };
            if let Err(error) = result {
                log::error!("[plugin:{name}] script driver exited: {error:#}");
            }
            websockets.close_all();
            servers.stop_all().await;
            registrations.reset_runtime_state().await;
        });
        match ready_rx.await {
            Ok(Ok(())) => Ok(DriverHandle {
                cmd_tx,
                task,
                generation,
            }),
            Ok(Err(error)) => {
                task.abort();
                Err(error)
            }
            Err(_) => {
                task.abort();
                anyhow::bail!("WASI script interpreter exited during startup; see the host logs")
            }
        }
    }

    fn start<'a>(
        &self,
        engine: &Engine,
        plugin_root: &Path,
        name: &str,
        mounts: impl Iterator<Item = (&'static str, &'a Path)>,
    ) -> Result<(impl Future<Output = Result<()>> + Send + 'static, Pipe)> {
        let (stdin, guest_stdin) = tokio::io::duplex(64 << 10);
        let (guest_stdout, stdout) = tokio::io::duplex(64 << 10);
        let mut wasi = WasiCtxBuilder::new();
        // 解释器先加载内置引导脚本，再从插件包读取清单指定的入口。
        let entry = format!("/plugin/{}", self.entry);
        match self.kind {
            PluginRuntimeKind::JavaScript => {
                wasi.args(&["qjs", "-m", "/astrobox-runtime/bootstrap.mjs", &entry]);
            }
            PluginRuntimeKind::Python => {
                wasi.env("PYTHONHOME", "/astrobox-runtime")
                    .env("PYTHONIOENCODING", "utf-8")
                    .args(&[
                        "python",
                        "-B",
                        "-S",
                        "/astrobox-runtime/bootstrap.py",
                        &entry,
                    ]);
            }
            PluginRuntimeKind::Component => unreachable!(),
        }
        // 解释器和插件包只读，清单启用的存储目录可读写。
        wasi.preopened_dir(
            self.assets.dir.path(),
            "/astrobox-runtime",
            FsPerms::ReadOnly,
        )
        .map_err(anyhow::Error::from)?;
        wasi.preopened_dir(plugin_root, "/plugin", FsPerms::ReadOnly)
            .map_err(anyhow::Error::from)?;
        for (guest, path) in mounts {
            wasi.preopened_dir(path, guest, FsPerms::ReadWrite)
                .map_err(anyhow::Error::from)
                .with_context(|| format!("Failed to pre-open plugin directory {guest}"))?;
        }
        // 标准输入输出承载宿主调用，脚本日志由标准错误流单独转发。
        wasi.stdin(AsyncStdinStream::new(guest_stdin))
            .stdout(AsyncStdoutStream::new(64 << 10, guest_stdout))
            .stderr(PluginStdioStreamV4::new(
                name,
                crate::plugin::PluginStdioKind::Stderr,
            ));
        #[cfg(test)]
        wasi.inherit_stderr();
        let mut store = Store::new(
            engine,
            WasiState {
                wasi: wasi.build_p1(),
                limits: StoreLimitsBuilder::new().memory_size(256 << 20).build(),
            },
        );
        store.limiter(|state| &mut state.limits);
        store.epoch_deadline_async_yield_and_update(1);
        store.set_epoch_deadline(1);
        let mut linker = Linker::new(engine);
        wasmtime_wasi_v4::p1::add_to_linker_async(&mut linker, |state: &mut WasiState| {
            &mut state.wasi
        })
        .map_err(anyhow::Error::from)?;
        let pre = linker
            .instantiate_pre(&self.assets.module)
            .map_err(anyhow::Error::from)?;
        // 运行期间保留解释器资源，供脚本按需加载标准库。
        let assets = Arc::clone(&self.assets);
        let runner = async move {
            let _assets = assets;
            let instance = pre
                .instantiate_async(&mut store)
                .await
                .map_err(anyhow::Error::from)?;
            let start = instance
                .get_typed_func::<(), ()>(&mut store, "_start")
                .map_err(anyhow::Error::from)?;
            // Both returning normally and calling proc_exit(0) are successful
            // WASI command exits. The supervisor handles an unexpected EOF.
            match start.call_async(&mut store, ()).await {
                Ok(()) => Ok(()),
                Err(error)
                    if error
                        .downcast_ref::<wasmtime_wasi_v4::I32Exit>()
                        .is_some_and(|exit| exit.0 == 0) =>
                {
                    Ok(())
                }
                Err(error) => {
                    Err(anyhow::Error::from(error)).context("run bundled WASI interpreter")
                }
            }
        };
        Ok((
            runner,
            Pipe {
                stdin,
                stdout: BufReader::new(stdout),
            },
        ))
    }
}

#[derive(Debug, Deserialize)]
struct ScriptExports {
    http: bool,
    canopus: bool,
    resource: bool,
}

struct Pipe {
    stdin: DuplexStream,
    stdout: BufReader<DuplexStream>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Frame {
    Exports(ScriptExports),
    Reply {
        ok: bool,
        #[serde(default)]
        payload: Value,
        error: Option<String>,
    },
    Emit {
        topic: String,
        payload: Value,
    },
    Call {
        method: String,
        payload: Value,
    },
}

impl Pipe {
    async fn send(&mut self, frame: Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(&frame)?;
        ensure!(bytes.len() < MAX_FRAME, "script command is too large");
        bytes.push(b'\n');
        self.stdin.write_all(&bytes).await?;
        Ok(())
    }

    async fn receive(&mut self) -> Result<Frame> {
        let mut bytes = Vec::new();
        (&mut self.stdout)
            .take(MAX_FRAME as u64)
            .read_until(b'\n', &mut bytes)
            .await?;
        ensure!(
            bytes.last() == Some(&b'\n'),
            "script interpreter closed its output or sent an oversized frame"
        );
        serde_json::from_slice(&bytes).context("invalid script interpreter frame")
    }

    async fn receive_turn(&mut self) -> Result<Frame> {
        tokio::time::timeout(GUEST_TURN_TIMEOUT, self.receive())
            .await
            .context("script callback stopped responding")?
    }

    async fn send_command(&mut self, command: Value) -> Result<()> {
        tokio::time::timeout(GUEST_TURN_TIMEOUT, self.send(command))
            .await
            .context("script interpreter did not read its input")?
    }

    async fn load(&mut self, store: &ScriptAccessor) -> Result<ScriptExports> {
        self.send_command(json!({ "type": "load" })).await?;
        let exports = match self.receive_turn().await? {
            Frame::Exports(exports) => exports,
            Frame::Reply {
                ok: false, error, ..
            } => anyhow::bail!("{}", error.unwrap_or_else(|| "script import failed".into())),
            _ => anyhow::bail!("script did not advertise its optional exports"),
        };
        let state = store.with(|mut access| access.get().register_state());
        // Register callbacks before invoking onLoad, so a plugin can subscribe there.
        state.set_canopus_export(exports.canopus);
        state.set_resource_export(exports.resource);
        self.send_command(json!({ "ok": true })).await?;
        self.wait_for_reply(store)
            .await?
            .map_err(anyhow::Error::msg)?;
        Ok(exports)
    }

    async fn exchange(
        &mut self,
        store: &ScriptAccessor,
        command: Value,
    ) -> Result<Result<Value, String>> {
        self.send_command(command).await?;
        self.wait_for_reply(store).await
    }

    async fn wait_for_reply(&mut self, store: &ScriptAccessor) -> Result<Result<Value, String>> {
        for _ in 0..=MAX_HOST_CALLS {
            let result = match self.receive_turn().await? {
                Frame::Reply { ok, payload, error } => {
                    return Ok(if ok {
                        Ok(payload)
                    } else {
                        Err(error.unwrap_or_else(|| "script callback failed".into()))
                    });
                }
                Frame::Emit { topic, payload } => store.with(|mut access| {
                    let ctx = access.get();
                    v5::emit(
                        &ctx.app_handle(),
                        ctx.plugin_name(),
                        ctx.runtime_generation(),
                        &topic,
                        &payload.to_string(),
                    )
                    .map(|()| Value::Null)
                }),
                Frame::Call { method, payload } => {
                    // A host operation may await user consent or I/O. It is not guest compute time.
                    script_bridge::call(store, &method, payload).await
                }
                Frame::Exports(_) => anyhow::bail!("unexpected script export frame"),
            };
            let frame = match result {
                Ok(payload) => json!({ "ok": true, "payload": payload }),
                Err(error) => json!({ "ok": false, "error": error.to_string() }),
            };
            let mut bytes = serde_json::to_vec(&frame)?;
            if bytes.len() >= MAX_FRAME {
                bytes = br#"{"ok":false,"error":"WIT response exceeds the script frame limit"}"#
                    .to_vec();
            }
            bytes.push(b'\n');
            tokio::time::timeout(GUEST_TURN_TIMEOUT, self.stdin.write_all(&bytes))
                .await
                .context("script interpreter did not read the host reply")??;
        }
        anyhow::bail!("script callback exceeded its host call limit")
    }
}

async fn dispatch_event(
    pipe: &mut Pipe,
    store: &ScriptAccessor,
    kind: &str,
    payload: String,
) -> Result<()> {
    let payload = serde_json::from_str::<Value>(&payload).unwrap_or(Value::String(payload));
    if let Err(error) = pipe
        .exchange(
            store,
            json!({ "type": "event", "kind": kind, "payload": payload }),
        )
        .await?
    {
        log::warn!(
            "[plugin:{}] script {kind}: {error}",
            store.with(|mut access| access.get().plugin_name().to_owned())
        );
    }
    Ok(())
}

async fn supervise(
    mut pipe: Pipe,
    store: &ScriptAccessor,
    mut commands: mpsc::UnboundedReceiver<V4Command>,
    mut sources: ScriptDispatch,
    ready: oneshot::Sender<Result<()>>,
) -> Result<()> {
    let exports = match pipe.load(store).await {
        Ok(exports) => exports,
        Err(error) => {
            let _ = ready.send(Err(error));
            return Ok(());
        }
    };
    if ready.send(Ok(())).is_err() {
        return Ok(());
    }

    loop {
        let command = tokio::select! {
            command = commands.recv() => match command { Some(command) => command, None => break },
            Some(HttpDispatch { server_id, request, reply }) = sources.http.recv() => {
                if reply.is_closed() { continue; }
                if !exports.http {
                    let _ = reply.send(Err("script does not export an HTTP handler".into()));
                    continue;
                }
                let result = pipe.exchange(store, json!({ "type": "http", "serverId": server_id, "request": wire::encode(request)? })).await;
                respond(result, reply, wire::decode::<Response>)?;
                continue;
            }
            Some(WsDispatch { message, done }) = sources.websocket.recv() => {
                let result = dispatch_event(&mut pipe, store, "plugin-message", message).await;
                let _ = done.send(());
                result?;
                continue;
            }
        };
        match command {
            V4Command::Event {
                event_type,
                payload,
            } => {
                dispatch_event(&mut pipe, store, v5::event_kind(event_type).1, payload).await?;
            }
            V4Command::WebRequest {
                method,
                payload,
                reply,
                _permit,
            } => {
                if reply.is_closed() {
                    continue;
                }
                let payload: Value = serde_json::from_str(&payload)?;
                let result = pipe
                    .exchange(
                        store,
                        json!({ "type": "web", "method": method, "payload": payload }),
                    )
                    .await;
                respond(result, reply, |value| Ok(value.to_string()))?;
            }
            V4Command::CanopusConnectMessage {
                addr,
                module,
                payload,
            } if exports.canopus => {
                let command = json!({ "type": "canopus", "addr": addr, "module": module, "payload": wire::encode(payload)? });
                if let Err(error) = pipe.exchange(store, command).await? {
                    log::warn!("script CanopusConnect handler: {error}");
                }
            }
            V4Command::ResourceInstall { request, reply } => {
                if reply.is_closed() {
                    continue;
                }
                if !exports.resource {
                    let _ = reply.send(Err("script does not export a resource installer".into()));
                    continue;
                }
                let command = json!({ "type": "resource", "request": wire::encode(InstallRequest::from(request))? });
                respond(pipe.exchange(store, command).await, reply, |value| {
                    wire::decode::<InstallOutcome>(value).map(ResourceInstallOutcome::from)
                })?;
            }
            // v5 scripts do not handle v2–v4 UI events.
            _ => {}
        }
    }
    Ok(())
}

fn respond<T>(
    result: Result<Result<Value, String>>,
    reply: oneshot::Sender<Result<T, String>>,
    convert: impl FnOnce(Value) -> Result<T>,
) -> Result<()> {
    match result {
        // A callback error or an invalid typed reply concerns only this request.
        Ok(result) => {
            let _ = reply
                .send(result.and_then(|value| convert(value).map_err(|err| format!("{err:#}"))));
            Ok(())
        }
        // An I/O/protocol error leaves the streams out of sync: stop the driver.
        Err(error) => {
            let _ = reply.send(Err(error.to_string()));
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn exercise(kind: PluginRuntimeKind, entry: &str, source: &str) {
        let (engine, _owner) = v5::engine().unwrap();
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("backend")).unwrap();
        std::fs::write(root.path().join(entry), source).unwrap();
        std::fs::write(
            root.path().join("backend/helper.py"),
            "def answer(n): return n + 1",
        )
        .unwrap();
        let script = ScriptRuntime::new(&engine, kind, entry).unwrap();
        let (runner, mut pipe) = script
            .start(&engine, root.path(), "script-test", std::iter::empty())
            .unwrap();
        let task = v4_runtime().spawn(async move {
            let result = runner.await;
            if let Err(error) = &result {
                eprintln!("{kind:?} runner failed: {error:#}");
            }
            result
        });
        let result = tokio::time::timeout(Duration::from_secs(15), async {
            pipe.send(json!({ "type": "load" })).await.unwrap();
            assert!(matches!(
                pipe.receive().await.unwrap(),
                Frame::Exports(ScriptExports {
                    http: true,
                    canopus: false,
                    resource: true
                })
            ));
            pipe.send(json!({ "ok": true })).await.unwrap();
            match pipe.receive().await.unwrap() {
                Frame::Call { method, payload } => {
                    assert_eq!(method, "timer.set-timeout");
                    assert_eq!(wire::decode::<u64>(payload[0].clone()).unwrap(), 20);
                    assert_eq!(payload[1], "startup");
                }
                other => panic!(
                    "expected the WIT timer call, got {}",
                    display_frame(Ok(other))
                ),
            }
            pipe.send(json!({ "ok": true, "payload": {"$int": u64::MAX.to_string()} }))
                .await
                .unwrap();
            let reply = pipe.receive().await;
            assert!(
                matches!(reply, Ok(Frame::Reply { ok: true, .. })),
                "load reply: {}",
                display_frame(reply)
            );
            for n in [41, 42] {
                pipe.send(json!({ "type": "web", "method": "ping", "payload": n }))
                    .await
                    .unwrap();
                match pipe.receive().await.unwrap() {
                    Frame::Emit { topic, payload } => {
                        assert_eq!(topic, "pong");
                        assert_eq!(payload, n);
                    }
                    other => panic!("expected emit, got {}", display_frame(Ok(other))),
                }
                pipe.send(json!({ "ok": true, "payload": null }))
                    .await
                    .unwrap();
                match pipe.receive().await.unwrap() {
                    Frame::Reply {
                        ok: true, payload, ..
                    } => assert_eq!(payload, n + 1),
                    other => panic!("bad web result: {}", display_frame(Ok(other))),
                }
            }
            pipe.send(
                json!({ "type": "http", "serverId": 3, "request": { "body": {"$bytes": "AAH/"} } }),
            )
            .await
            .unwrap();
            match pipe.receive().await.unwrap() {
                Frame::Reply {
                    ok: true, payload, ..
                } => {
                    let response: Response = wire::decode(payload).unwrap();
                    assert_eq!(response.status, 201);
                    assert_eq!(response.body, vec![0, 1, 255]);
                }
                other => panic!("bad HTTP result: {}", display_frame(Ok(other))),
            }
            pipe.send(json!({ "type": "resource", "request": {} }))
                .await
                .unwrap();
            match pipe.receive().await.unwrap() {
                Frame::Reply {
                    ok: true, payload, ..
                } => assert!(matches!(
                    wire::decode(payload).unwrap(),
                    InstallOutcome::Pass
                )),
                other => panic!("bad install result: {}", display_frame(Ok(other))),
            }
        })
        .await;
        drop(pipe);
        let runner_result = tokio::time::timeout(Duration::from_secs(5), task).await;
        assert!(
            result.is_ok(),
            "timed out waiting for {kind:?}; runner: {runner_result:?}"
        );
        assert!(runner_result.unwrap().unwrap().is_ok());
    }

    fn display_frame(frame: Result<Frame>) -> String {
        match frame {
            Ok(Frame::Reply { ok, payload, error }) => format!("reply {ok} {payload} {error:?}"),
            Ok(_) => "not a reply".into(),
            Err(error) => error.to_string(),
        }
    }

    #[tokio::test]
    async fn quickjs_runs_async_hooks_and_web_ipc() {
        exercise(
            PluginRuntimeKind::JavaScript,
            "backend/main.mjs",
            r#"
            export function onLoad(host) {
                if (host.timer.setTimeout(20n, 'startup') !== 18446744073709551615n) throw new Error('WIT u64 lost precision');
            }
            export function onHttpRequest(id, request) {
                if (id !== 3 || !(request.body instanceof Uint8Array)) throw new Error('invalid HTTP callback');
                return { status: 201, headers: [], body: request.body };
            }
            export function onResourceInstall() { return { tag: 'pass' }; }
            export async function onWebRequest(method, n, host) {
                if (method !== 'ping') throw new Error('unexpected method');
                host.emit('pong', n);
                return Promise.resolve(n + 1);
            }
        "#,
        )
        .await;
    }

    #[tokio::test]
    async fn cpython_runs_async_hooks_and_web_ipc() {
        exercise(
            PluginRuntimeKind::Python,
            "backend/main.py",
            r#"
from helper import answer

def on_load(host):
    assert host.timer.set_timeout(20, 'startup') == 18446744073709551615

def on_http_request(server_id, request, host):
    assert server_id == 3 and isinstance(request['body'], bytes)
    return {'status': 201, 'headers': [], 'body': request['body']}

def on_resource_install(request, host):
    return {'tag': 'pass'}

async def on_web_request(method, n, host):
    assert method == 'ping'
    host.emit('pong', n)
    return answer(n)
        "#,
        )
        .await;
    }
}
