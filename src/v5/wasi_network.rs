//! WASI 0.3 sockets backed by Wasmtime. AstroBox supplies policy, not a socket implementation.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use frontbridge::runtime::AppHandle;
use serde_json::json;
use wasmtime_v4::component::{Accessor, Linker};
use wasmtime_wasi_v4::WasiCtxBuilder;
use wasmtime_wasi_v4::p3::bindings::sockets::{ip_name_lookup, types};
use wasmtime_wasi_v4::sockets::{SocketAddrUse, WasiSockets, WasiSocketsView};

use crate::api::host::permission::{check_permission_declared, is_permission_declared};
use crate::v4::ctx::PluginCtxV4;
use crate::v4::socket::{IpScope, classify_ip};

const TCP: &str = "socket.tcp";
const LISTEN: &str = "socket.tcp.listen";
const UDP: &str = "socket.udp";
const LAN: &str = "socket.lan";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Access {
    Deny,
    // Binding a TCP address alone does not authorize connect or listen.
    TcpBind {
        lan: bool,
    },
    // The listener itself was already authorized before reaching accept.
    AcceptedConnection,
    Prompt {
        key: &'static str,
        lan: bool,
        action: &'static str,
    },
}

fn socket_access(addr: SocketAddr, usage: SocketAddrUse) -> Access {
    use Access::{AcceptedConnection, Deny, Prompt};
    use SocketAddrUse::*;
    let ip = addr.ip().to_canonical();
    let wildcard = ip.is_unspecified();
    let ephemeral = wildcard && addr.port() == 0;
    let scope = classify_ip(ip);
    match usage {
        TcpBind | TcpListen | UdpBind if (1..1024).contains(&addr.port()) => Deny,
        TcpBind => Access::TcpBind {
            lan: !ip.is_loopback() && !ephemeral,
        },
        TcpListen => Prompt {
            key: LISTEN,
            lan: !ip.is_loopback(),
            action: "tcp-listen",
        },
        UdpBind => Prompt {
            key: UDP,
            lan: !ip.is_loopback() && !ephemeral,
            action: "udp-bind",
        },
        TcpAccept if matches!(scope, IpScope::Public | IpScope::LocalOrPrivate) => {
            AcceptedConnection
        }
        TcpConnect if matches!(scope, IpScope::Public | IpScope::LocalOrPrivate) => Prompt {
            key: TCP,
            lan: scope != IpScope::Public,
            action: "tcp-connect",
        },
        UdpSend | UdpReceive if scope != IpScope::Forbidden => Prompt {
            key: UDP,
            lan: scope != IpScope::Public,
            action: if matches!(usage, UdpSend) {
                "udp-send"
            } else {
                "udp-receive"
            },
        },
        _ => Deny,
    }
}

#[derive(Clone)]
struct NetworkPermissions {
    app: AppHandle,
    name: String,
    permissions: Arc<Vec<String>>,
}

impl NetworkPermissions {
    fn declared(&self, key: &str) -> bool {
        is_permission_declared(&self.permissions, key)
    }

    async fn request(&self, key: &str, params: serde_json::Value) -> bool {
        // Reject absent manifest declarations before opening a permission dialog.
        self.declared(key)
            && check_permission_declared(&self.app, &self.permissions, key, params).await
    }

    async fn check_address(&self, addr: SocketAddr, usage: SocketAddrUse) -> bool {
        // A socket may use an explicit local address before either connect or listen.
        // The operation that actually opens traffic always checks its own grant again.
        match socket_access(addr, usage) {
            Access::Deny => false,
            Access::TcpBind { lan } => {
                (self.declared(TCP) || self.declared(LISTEN)) && (!lan || self.request(LAN, json!({ "plugin": self.name, "ip": addr.ip().to_string(), "port": addr.port(), "action": "tcp-bind" })).await)
            }
            Access::AcceptedConnection => self.declared(LISTEN),
            Access::Prompt { key, lan, action } => {
                if lan && !self.declared(LAN) {
                    return false;
                }
                let params = json!({ "plugin": self.name, "ip": addr.ip().to_string(), "port": addr.port(), "action": action });
                self.request(key, params.clone()).await && (!lan || self.request(LAN, params).await)
            }
        }
    }
}

pub(crate) fn configure(
    builder: &mut WasiCtxBuilder,
    app: AppHandle,
    name: String,
    permissions: Arc<Vec<String>>,
) {
    let policy = NetworkPermissions {
        app,
        name,
        permissions,
    };
    builder
        .allow_tcp(policy.declared(TCP) || policy.declared(LISTEN))
        .allow_udp(policy.declared(UDP))
        // v5 loads only the permission-checked p3 resolver into a usable import.
        .allow_ip_name_lookup(policy.declared(TCP) || policy.declared(UDP))
        .socket_addr_check(move |addr, usage| {
            let policy = policy.clone();
            Box::pin(async move { policy.check_address(addr, usage).await })
        });
}

// Wasmtime's address hook covers socket I/O, not DNS. Wrap only the standard
// resolver so it cannot disclose local addresses or perform a lookup before consent.
impl ip_name_lookup::Host for PluginCtxV4 {}
impl ip_name_lookup::HostWithStore<PluginCtxV4> for PluginCtxV4 {
    async fn resolve_addresses(
        store: &Accessor<PluginCtxV4, Self>,
        name: String,
    ) -> wasmtime_v4::Result<Result<Vec<types::IpAddress>, ip_name_lookup::ErrorCode>> {
        let policy = store.with(|mut access| {
            let ctx = access.get();
            NetworkPermissions {
                app: ctx.app_handle(),
                name: ctx.plugin_name().to_owned(),
                permissions: ctx.permissions(),
            }
        });
        let base = if policy.declared(TCP) { TCP } else { UDP };
        let params = json!({ "plugin": policy.name, "host": name, "action": "resolve-host" });
        if !policy.request(base, params.clone()).await {
            return Ok(Err(ip_name_lookup::ErrorCode::AccessDenied));
        }
        let wasi_store = store.with_getter::<WasiSockets>(WasiSocketsView::sockets);
        let mut addresses =
            match <WasiSockets as ip_name_lookup::HostWithStore<PluginCtxV4>>::resolve_addresses(
                &wasi_store,
                name,
            )
            .await?
            {
                Ok(addresses) => addresses,
                Err(error) => return Ok(Err(error)),
            };
        let scope = |ip: &types::IpAddress| classify_ip(IpAddr::from(*ip));
        let has_local = addresses.iter().any(|addr| {
            matches!(
                scope(addr),
                IpScope::LocalOrPrivate | IpScope::Multicast | IpScope::Broadcast
            )
        });
        let allow_lan = has_local && policy.request(LAN, params).await;
        addresses.retain(|addr| match scope(addr) {
            IpScope::Public => true,
            IpScope::LocalOrPrivate | IpScope::Multicast | IpScope::Broadcast => allow_lan,
            IpScope::Forbidden => false,
        });
        if addresses.is_empty() {
            return Ok(Err(ip_name_lookup::ErrorCode::AccessDenied));
        }
        Ok(Ok(addresses))
    }
}

/// Existing language adapters can still use p2 filesystem and stdio, but
/// p2 sockets (including its unrestricted resolver) are not in the v5 linker.
pub(crate) fn add_p2_compat(linker: &mut Linker<PluginCtxV4>) -> wasmtime_v4::Result<()> {
    use wasmtime_wasi_v4::{
        cli::{WasiCli, WasiCliView},
        filesystem::{WasiFilesystem, WasiFilesystemView},
        p2::{
            self,
            bindings::{cli, filesystem, random},
        },
        random::{WasiRandom, WasiRandomView},
    };
    p2::add_to_linker_proxy_interfaces_async(linker)?;
    filesystem::types::add_to_linker::<_, WasiFilesystem>(linker, WasiFilesystemView::filesystem)?;
    filesystem::preopens::add_to_linker::<_, WasiFilesystem>(
        linker,
        WasiFilesystemView::filesystem,
    )?;
    random::insecure::add_to_linker::<_, WasiRandom>(linker, WasiRandomView::random)?;
    random::insecure_seed::add_to_linker::<_, WasiRandom>(linker, WasiRandomView::random)?;
    cli::exit::add_to_linker::<_, WasiCli>(linker, WasiCliView::cli)?;
    cli::environment::add_to_linker::<_, WasiCli>(linker, WasiCliView::cli)?;
    cli::terminal_input::add_to_linker::<_, WasiCli>(linker, WasiCliView::cli)?;
    cli::terminal_output::add_to_linker::<_, WasiCli>(linker, WasiCliView::cli)?;
    cli::terminal_stdin::add_to_linker::<_, WasiCli>(linker, WasiCliView::cli)?;
    cli::terminal_stdout::add_to_linker::<_, WasiCli>(linker, WasiCliView::cli)?;
    cli::terminal_stderr::add_to_linker::<_, WasiCli>(linker, WasiCliView::cli)?;
    Ok(())
}

pub(crate) fn add_to_linker(linker: &mut Linker<PluginCtxV4>) -> wasmtime_v4::Result<()> {
    // In v5 this is the only definition for `wasi:sockets/ip-name-lookup@0.3.0`.
    // TCP and UDP remain Wasmtime's implementation.
    use wasmtime_wasi_v4::p3;
    p3::cli::add_to_linker(linker)?;
    p3::clocks::add_to_linker(linker)?;
    p3::filesystem::add_to_linker(linker)?;
    p3::random::add_to_linker(linker)?;
    types::add_to_linker::<_, WasiSockets>(linker, WasiSocketsView::sockets)?;
    ip_name_lookup::add_to_linker::<PluginCtxV4, PluginCtxV4>(linker, |ctx| ctx)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use SocketAddrUse::*;

    fn plan(addr: &str, usage: SocketAddrUse) -> Access {
        socket_access(addr.parse().unwrap(), usage)
    }

    #[test]
    fn tcp_bind_does_not_authorize_listening_and_lan_is_separate() {
        assert_eq!(plan("0.0.0.0:0", TcpBind), Access::TcpBind { lan: false });
        assert_eq!(
            plan("0.0.0.0:0", TcpListen),
            Access::Prompt {
                key: LISTEN,
                lan: true,
                action: "tcp-listen"
            }
        );
        assert_eq!(
            plan("127.0.0.1:8000", TcpListen),
            Access::Prompt {
                key: LISTEN,
                lan: false,
                action: "tcp-listen"
            }
        );
        assert_eq!(plan("127.0.0.1:443", TcpListen), Access::Deny);
        assert_eq!(
            plan("[::ffff:192.168.0.1]:8000", TcpConnect),
            Access::Prompt {
                key: TCP,
                lan: true,
                action: "tcp-connect"
            }
        );
    }

    #[tokio::test]
    async fn official_wasi_tcp_bind_respects_address_hook() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use types::HostTcpSocket;
        use wasmtime_v4::component::{Resource, ResourceTable};
        use wasmtime_wasi_v4::{WasiCtx, WasiCtxView, WasiView};

        struct State(WasiCtx, ResourceTable);
        impl WasiView for State {
            fn ctx(&mut self) -> WasiCtxView<'_> {
                WasiCtxView {
                    ctx: &mut self.0,
                    table: &mut self.1,
                }
            }
        }

        let allow = Arc::new(AtomicBool::new(false));
        let gate = Arc::clone(&allow);
        let ctx = WasiCtxBuilder::new()
            .allow_tcp(true)
            .socket_addr_check(move |addr, usage| {
                let permitted = gate.load(Ordering::Acquire)
                    && addr.ip().is_loopback()
                    && matches!(usage, TcpBind);
                Box::pin(async move { permitted })
            })
            .build();
        let mut state = State(ctx, ResourceTable::new());
        let mut sockets = state.sockets();
        let socket = sockets.create(types::IpAddressFamily::Ipv4).unwrap();
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let error = sockets
            .bind(Resource::new_borrow(socket.rep()), addr.into())
            .await
            .unwrap_err();
        assert!(matches!(
            error.downcast().unwrap(),
            types::ErrorCode::AccessDenied
        ));
        allow.store(true, Ordering::Release);
        sockets
            .bind(Resource::new_borrow(socket.rep()), addr.into())
            .await
            .unwrap();
        let local: SocketAddr = sockets
            .get_local_address(Resource::new_borrow(socket.rep()))
            .unwrap()
            .into();
        assert!(local.ip().is_loopback() && local.port() != 0);
    }

    #[test]
    fn udp_client_has_no_implicit_lan_grant() {
        assert_eq!(
            plan("[::]:0", UdpBind),
            Access::Prompt {
                key: UDP,
                lan: false,
                action: "udp-bind"
            }
        );
        assert_eq!(
            plan("0.0.0.0:8000", UdpBind),
            Access::Prompt {
                key: UDP,
                lan: true,
                action: "udp-bind"
            }
        );
        assert_eq!(
            plan("192.168.0.1:8000", UdpReceive),
            Access::Prompt {
                key: UDP,
                lan: true,
                action: "udp-receive"
            }
        );
        assert_eq!(plan("[::]:8000", UdpSend), Access::Deny);
    }
}
