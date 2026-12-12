//! API Level 5 web frontend and script runtime. The old element tree never crosses this ABI.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use frontbridge::runtime::AppHandle;
use serde::Serialize;
use tauri::Emitter;
use wasmtime_v4 as wasmtime;

use crate::v4::{bindings::exports::astrobox::psys_plugin_v4::event, ctx::PluginCtxV4};

pub(crate) mod script;
mod script_bridge;
pub(crate) mod wasi_network;
pub(crate) use script_bridge::add_component_imports;

wasmtime_v4::component::bindgen!({
    path: "wit",
    world: "psys-web-v5-bindings",
    wasmtime_crate: wasmtime_v4,
    imports: {
        "astrobox:psys-web-v5/register.register-transport-recv": async | store | trappable,
        "astrobox:psys-web-v5/register.register-interconnect-recv": async | store | trappable,
        "astrobox:psys-web-v5/register.register-deeplink-action": async | store | trappable,
        "astrobox:psys-web-v5/register.register-provider": async | store | trappable,
    },
    exports: {default: async | store},
});

pub(crate) use exports::astrobox::psys_web_v5::backend;

mod register {
    use super::astrobox::psys_web_v5::register as v5;
    use crate::v4::bindings::astrobox::psys_host_v4::register as v4;
    use crate::v4::ctx::PluginCtxV4;
    use wasmtime_v4::{Result, component::Accessor};

    impl v5::Host for PluginCtxV4 {}

    impl v5::HostWithStore<PluginCtxV4> for PluginCtxV4 {
        async fn register_transport_recv(
            store: &Accessor<PluginCtxV4, Self>,
            addr: String,
            filter: v5::TransportRecvFilter,
        ) -> Result<Result<(), String>> {
            <Self as v4::HostWithStore<PluginCtxV4>>::register_transport_recv(
                store,
                addr,
                v4::TransportRecvFiler {
                    xiaomi_vela_v5_channel_id: filter.xiaomi_vela_v5_channel_id,
                    xiaomi_vela_v5_protobuf_typeid: filter.xiaomi_vela_v5_protobuf_typeid,
                },
            )
            .await
        }

        async fn register_interconnect_recv(
            store: &Accessor<PluginCtxV4, Self>,
            addr: String,
            pkg_name: String,
        ) -> Result<Result<(), String>> {
            <Self as v4::HostWithStore<PluginCtxV4>>::register_interconnect_recv(
                store, addr, pkg_name,
            )
            .await
        }

        async fn register_deeplink_action(
            store: &Accessor<PluginCtxV4, Self>,
        ) -> Result<Result<(), String>> {
            <Self as v4::HostWithStore<PluginCtxV4>>::register_deeplink_action(store).await
        }

        async fn register_provider(
            store: &Accessor<PluginCtxV4, Self>,
            name: String,
            kind: v5::ProviderType,
        ) -> Result<Result<(), String>> {
            let kind = match kind {
                v5::ProviderType::Url => v4::ProviderType::Url,
                v5::ProviderType::Custom => v4::ProviderType::Custom,
            };
            <Self as v4::HostWithStore<PluginCtxV4>>::register_provider(store, name, kind).await
        }
    }
}

const MAX_HTML: u64 = 8 << 20;
pub(crate) const MAX_MESSAGE: usize = 256 << 10;
pub(crate) const MAX_WEB_PENDING: usize = 8;

pub(crate) fn engine() -> Result<(wasmtime::Engine, std::sync::Arc<()>)> {
    type RegisteredEngine = (wasmtime::Engine, std::sync::Arc<()>);
    static ENGINE: std::sync::OnceLock<Result<RegisteredEngine, String>> =
        std::sync::OnceLock::new();
    ENGINE
        .get_or_init(|| {
            let engine =
                crate::v4::engine::create_engine().map_err(|error| format!("{error:#}"))?;
            let owner = crate::v4::engine::register_epoch_engine(&engine);
            Ok((engine, owner))
        })
        .as_ref()
        .cloned()
        .map_err(|error| anyhow::anyhow!(error.clone()))
}

#[derive(Serialize)]
pub struct WebFrontend {
    pub html: String,
    pub generation: u64,
}

#[derive(Clone, Serialize)]
struct WebMessage<'a> {
    plugin: &'a str,
    generation: u64,
    topic: &'a str,
    payload: &'a str,
}

pub(crate) fn package_file(root: &Path, path: &str) -> Result<PathBuf> {
    let root = root.canonicalize()?;
    let file = root
        .join(path)
        .canonicalize()
        .with_context(|| format!("missing plugin file: {path}"))?;
    ensure!(
        file.starts_with(&root) && file.is_file(),
        "invalid plugin file: {path}"
    );
    Ok(file)
}

pub(crate) fn load_html(root: &Path, path: &str) -> Result<String> {
    let mut html = String::new();
    File::open(package_file(root, path)?)?
        .take(MAX_HTML + 1)
        .read_to_string(&mut html)
        .context("plugin web entry is not readable UTF-8")?;
    ensure!(
        !html.is_empty() && html.len() as u64 <= MAX_HTML,
        "plugin web entry must be between 1 byte and 8 MiB"
    );
    Ok(html)
}

pub(crate) fn validate_name(name: &str) -> Result<()> {
    ensure!(
        (1..=96).contains(&name.len())
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-:".contains(&b)),
        "invalid plugin web IPC method or topic"
    );
    Ok(())
}

pub(crate) fn validate_json(payload: &str) -> Result<()> {
    ensure!(
        payload.len() <= MAX_MESSAGE,
        "plugin web IPC payload exceeds 256 KiB"
    );
    serde_json::from_str::<serde::de::IgnoredAny>(payload)
        .context("invalid plugin web IPC JSON")?;
    Ok(())
}

pub(crate) fn emit(
    app: &AppHandle,
    plugin: &str,
    generation: u64,
    topic: &str,
    payload: &str,
) -> Result<()> {
    validate_name(topic)?;
    validate_json(payload)?;
    app.emit(
        "plugin-web-message",
        WebMessage {
            plugin,
            generation,
            topic,
            payload,
        },
    )?;
    Ok(())
}

impl astrobox::psys_web_v5::host::Host for PluginCtxV4 {
    fn emit(&mut self, topic: String, payload: String) -> Result<(), String> {
        emit(
            &self.app_handle(),
            self.plugin_name(),
            self.runtime_generation(),
            &topic,
            &payload,
        )
        .map_err(|error| error.to_string())
    }
}

pub(crate) fn event_kind(kind: event::EventType) -> (backend::EventType, &'static str) {
    use backend::EventType as New;
    use event::EventType as Old;
    match kind {
        Old::PluginMessage => (New::PluginMessage, "plugin-message"),
        Old::InterconnectMessage => (New::InterconnectMessage, "interconnect-message"),
        Old::DeviceAction => (New::DeviceAction, "device-action"),
        Old::ProviderAction => (New::ProviderAction, "provider-action"),
        Old::DeeplinkAction => (New::DeeplinkAction, "deeplink-action"),
        Old::TransportPacket => (New::TransportPacket, "transport-packet"),
        Old::Timer => (New::Timer, "timer"),
    }
}
