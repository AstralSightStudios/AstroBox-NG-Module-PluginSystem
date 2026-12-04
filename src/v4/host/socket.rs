//! Level 4 的原始 TCP / UDP 套接字宿主绑定与权限校验层。
//!
//! 权限分级：
//!  * `socket.tcp`        —— 向公网发起 TCP / TLS 连接与域名解析；
//!  * `socket.tcp.listen` —— 启动 TCP 服务端监听（默认仅本机回环）；
//!  * `socket.udp`        —— 创建 UDP 套接字并与公网通信；
//!  * `socket.lan`        —— 高风险权限：本机回环 / 局域网 / 私网 / 链路本地目标、
//!                           绑定所有网卡（0.0.0.0 / ::）、UDP 广播与组播。

use std::time::Duration;

use serde_json::json;
use wasmtime::component::Accessor;
use wasmtime_v4 as wasmtime;

use crate::api::host::permission::{check_permission_declared, is_permission_declared};
use crate::v4::bindings::astrobox::psys_host_v4::socket;
use crate::v4::ctx::PluginCtxV4;
use crate::v4::socket::{
    MAX_UDP_DATAGRAM_BYTES, plan_tcp_connect, plan_tcp_listen, plan_udp_bind, resolve_targets,
    resolve_timeout,
};

const PERM_TCP: &str = "socket.tcp";
const PERM_TCP_LISTEN: &str = "socket.tcp.listen";
const PERM_UDP: &str = "socket.udp";
const PERM_LAN: &str = "socket.lan";

const UDP_RESOLVE_TIMEOUT: Duration = Duration::from_secs(10);

fn udp_scope_label(scope: socket::UdpBindScope) -> &'static str {
    match scope {
        socket::UdpBindScope::PublicClient => "public-client",
        socket::UdpBindScope::Loopback => "loopback",
        socket::UdpBindScope::AllInterfaces => "all-interfaces",
    }
}

impl socket::Host for PluginCtxV4 {
    fn tcp_set_nodelay(&mut self, id: u32, nodelay: bool) -> wasmtime::Result<Result<(), String>> {
        Ok(self.sockets().tcp_set_nodelay(id, nodelay))
    }

    fn tcp_set_ttl(&mut self, id: u32, ttl: u32) -> wasmtime::Result<Result<(), String>> {
        Ok(self.sockets().tcp_set_ttl(id, ttl))
    }

    fn tcp_set_keepalive(
        &mut self,
        id: u32,
        keepalive: Option<socket::TcpKeepalive>,
    ) -> wasmtime::Result<Result<(), String>> {
        Ok(self.sockets().tcp_set_keepalive(id, keepalive))
    }

    fn get_tcp_info(&mut self, id: u32) -> wasmtime::Result<Result<socket::TcpInfo, String>> {
        Ok(self.sockets().tcp_info(id))
    }

    fn get_tcp_listener_info(
        &mut self,
        listener_id: u32,
    ) -> wasmtime::Result<Result<socket::TcpListenerInfo, String>> {
        Ok(self.sockets().tcp_listener_info(listener_id))
    }

    fn udp_set_ttl(&mut self, id: u32, ttl: u32) -> wasmtime::Result<Result<(), String>> {
        Ok(self.sockets().udp_set_ttl(id, ttl))
    }

    fn udp_set_multicast_ttl_v4(
        &mut self,
        id: u32,
        ttl: u32,
    ) -> wasmtime::Result<Result<(), String>> {
        Ok(self.sockets().udp_set_multicast_ttl_v4(id, ttl))
    }

    fn udp_set_multicast_loop_v4(
        &mut self,
        id: u32,
        enabled: bool,
    ) -> wasmtime::Result<Result<(), String>> {
        Ok(self.sockets().udp_set_multicast_loop_v4(id, enabled))
    }

    fn udp_set_multicast_loop_v6(
        &mut self,
        id: u32,
        enabled: bool,
    ) -> wasmtime::Result<Result<(), String>> {
        Ok(self.sockets().udp_set_multicast_loop_v6(id, enabled))
    }

    fn udp_leave_multicast_v4(
        &mut self,
        id: u32,
        multicast_addr: String,
        interface_ip: Option<String>,
    ) -> wasmtime::Result<Result<(), String>> {
        Ok(self
            .sockets()
            .udp_leave_multicast_v4(id, &multicast_addr, interface_ip.as_deref()))
    }

    fn udp_leave_multicast_v6(
        &mut self,
        id: u32,
        multicast_addr: String,
        interface_index: u32,
    ) -> wasmtime::Result<Result<(), String>> {
        Ok(self
            .sockets()
            .udp_leave_multicast_v6(id, &multicast_addr, interface_index))
    }

    fn get_udp_info(&mut self, id: u32) -> wasmtime::Result<Result<socket::UdpInfo, String>> {
        Ok(self.sockets().udp_info(id))
    }

    fn list_sockets(&mut self) -> wasmtime::Result<socket::SocketSummary> {
        Ok(self.sockets().list())
    }
}

impl socket::HostWithStore<PluginCtxV4> for PluginCtxV4 {
    // ── TCP 客户端与流操作 ───────────────────────────────────────────

    async fn tcp_connect(
        accessor: &Accessor<PluginCtxV4, Self>,
        options: socket::TcpConnectOptions,
    ) -> wasmtime::Result<Result<socket::TcpInfo, String>> {
        let plan = match plan_tcp_connect(options) {
            Ok(plan) => plan,
            Err(err) => return Ok(Err(err)),
        };

        let (app_handle, plugin_name, permissions, registry, push_tx) =
            accessor.with(|mut access| {
                let ctx = access.get();
                (
                    ctx.app_handle(),
                    ctx.plugin_name().to_string(),
                    ctx.permissions(),
                    ctx.sockets(),
                    ctx.socket_dispatch_tx(),
                )
            });

        let params = json!({
            "plugin": plugin_name,
            "host": plan.host,
            "port": plan.port,
            "tls": plan.tls.is_some(),
        });
        if !check_permission_declared(&app_handle, permissions.as_ref(), PERM_TCP, params).await {
            return Ok(Err("permission denied".to_string()));
        }

        let targets = match resolve_targets(
            &plan.host,
            plan.port,
            plan.ip_version,
            plan.timeout,
            true,
        )
        .await
        {
            Ok(targets) => targets,
            Err(err) => return Ok(Err(err)),
        };

        let allow_lan = if targets.public.is_empty() && targets.has_non_public_tcp() {
            let first_ip = targets
                .local
                .first()
                .map(|a| a.ip().to_string())
                .unwrap_or_default();
            let lan_params = json!({
                "plugin": plugin_name,
                "action": "tcp-connect",
                "host": plan.host,
                "ip": first_ip,
                "port": plan.port,
            });
            if !check_permission_declared(&app_handle, permissions.as_ref(), PERM_LAN, lan_params)
                .await
            {
                return Ok(Err(
                    "permission denied for connecting to local/LAN address (requires socket.lan)"
                        .to_string(),
                ));
            }
            true
        } else {
            false
        };

        let candidates = targets.tcp_candidates(allow_lan);
        Ok(registry
            .tcp_connect_resolved(plugin_name, plan, candidates, push_tx)
            .await)
    }

    async fn tcp_write(
        accessor: &Accessor<PluginCtxV4, Self>,
        id: u32,
        data: Vec<u8>,
        timeout_ms: Option<u32>,
    ) -> wasmtime::Result<Result<u32, String>> {
        let registry = accessor.with(|mut access| access.get().sockets());
        Ok(registry.tcp_write(id, data, timeout_ms).await)
    }

    async fn tcp_flush(
        accessor: &Accessor<PluginCtxV4, Self>,
        id: u32,
        timeout_ms: Option<u32>,
    ) -> wasmtime::Result<Result<(), String>> {
        let registry = accessor.with(|mut access| access.get().sockets());
        Ok(registry.tcp_flush(id, timeout_ms).await)
    }

    async fn tcp_read(
        accessor: &Accessor<PluginCtxV4, Self>,
        id: u32,
        max_bytes: u32,
        timeout_ms: Option<u64>,
    ) -> wasmtime::Result<Result<Option<socket::TcpReadResult>, String>> {
        let registry = accessor.with(|mut access| access.get().sockets());
        Ok(registry.tcp_read(id, max_bytes, timeout_ms).await)
    }

    async fn tcp_read_exact(
        accessor: &Accessor<PluginCtxV4, Self>,
        id: u32,
        exact_bytes: u32,
        timeout_ms: Option<u64>,
    ) -> wasmtime::Result<Result<Option<socket::TcpReadResult>, String>> {
        let registry = accessor.with(|mut access| access.get().sockets());
        Ok(registry.tcp_read_exact(id, exact_bytes, timeout_ms).await)
    }

    async fn tcp_read_until(
        accessor: &Accessor<PluginCtxV4, Self>,
        id: u32,
        delimiter: Vec<u8>,
        max_bytes: u32,
        timeout_ms: Option<u64>,
    ) -> wasmtime::Result<Result<Option<socket::TcpReadResult>, String>> {
        let registry = accessor.with(|mut access| access.get().sockets());
        Ok(registry
            .tcp_read_until(id, delimiter, max_bytes, timeout_ms)
            .await)
    }

    async fn tcp_peek(
        accessor: &Accessor<PluginCtxV4, Self>,
        id: u32,
        max_bytes: u32,
        timeout_ms: Option<u64>,
    ) -> wasmtime::Result<Result<Option<socket::TcpReadResult>, String>> {
        let registry = accessor.with(|mut access| access.get().sockets());
        Ok(registry.tcp_peek(id, max_bytes, timeout_ms).await)
    }

    async fn tcp_upgrade_tls(
        accessor: &Accessor<PluginCtxV4, Self>,
        id: u32,
        options: socket::TlsOptions,
        timeout_ms: Option<u32>,
    ) -> wasmtime::Result<Result<socket::TcpInfo, String>> {
        let registry = accessor.with(|mut access| access.get().sockets());
        Ok(registry.tcp_upgrade_tls(id, options, timeout_ms).await)
    }

    async fn tcp_start_push(
        accessor: &Accessor<PluginCtxV4, Self>,
        id: u32,
        event_name: String,
        push_chunk_size: Option<u32>,
    ) -> wasmtime::Result<Result<socket::TcpInfo, String>> {
        let (plugin_name, registry, push_tx) = accessor.with(|mut access| {
            let ctx = access.get();
            (
                ctx.plugin_name().to_string(),
                ctx.sockets(),
                ctx.socket_dispatch_tx(),
            )
        });
        Ok(registry
            .tcp_start_push(plugin_name, id, event_name, push_chunk_size, push_tx)
            .await)
    }

    async fn tcp_shutdown(
        accessor: &Accessor<PluginCtxV4, Self>,
        id: u32,
        mode: socket::ShutdownMode,
    ) -> wasmtime::Result<Result<(), String>> {
        let registry = accessor.with(|mut access| access.get().sockets());
        Ok(registry.tcp_shutdown(id, mode).await)
    }

    async fn tcp_close(
        accessor: &Accessor<PluginCtxV4, Self>,
        id: u32,
    ) -> wasmtime::Result<Result<(), String>> {
        let registry = accessor.with(|mut access| access.get().sockets());
        Ok(registry.tcp_close(id).await)
    }

    // ── TCP 服务端监听 ───────────────────────────────────────────────

    async fn tcp_listen(
        accessor: &Accessor<PluginCtxV4, Self>,
        options: socket::TcpListenOptions,
    ) -> wasmtime::Result<Result<socket::TcpListenerInfo, String>> {
        let plan = match plan_tcp_listen(options) {
            Ok(plan) => plan,
            Err(err) => return Ok(Err(err)),
        };

        let (app_handle, plugin_name, permissions, registry, push_tx) =
            accessor.with(|mut access| {
                let ctx = access.get();
                (
                    ctx.app_handle(),
                    ctx.plugin_name().to_string(),
                    ctx.permissions(),
                    ctx.sockets(),
                    ctx.socket_dispatch_tx(),
                )
            });

        let params = json!({
            "plugin": plugin_name,
            "port": plan.bind_addr.port(),
            "bindAllInterfaces": plan.bind_all_interfaces,
        });
        if !check_permission_declared(&app_handle, permissions.as_ref(), PERM_TCP_LISTEN, params)
            .await
        {
            return Ok(Err("permission denied".to_string()));
        }

        if plan.bind_all_interfaces {
            let lan_params = json!({
                "plugin": plugin_name,
                "action": "tcp-listen",
                "port": plan.bind_addr.port(),
            });
            if !check_permission_declared(&app_handle, permissions.as_ref(), PERM_LAN, lan_params)
                .await
            {
                return Ok(Err(
                    "permission denied for binding all interfaces (requires socket.lan)"
                        .to_string(),
                ));
            }
        }

        Ok(registry.tcp_listen(plugin_name, plan, push_tx).await)
    }

    async fn tcp_accept(
        accessor: &Accessor<PluginCtxV4, Self>,
        listener_id: u32,
        timeout_ms: Option<u64>,
        connection_event_name: Option<String>,
        push_chunk_size: Option<u32>,
    ) -> wasmtime::Result<Result<Option<socket::TcpInfo>, String>> {
        let (plugin_name, registry, push_tx) = accessor.with(|mut access| {
            let ctx = access.get();
            (
                ctx.plugin_name().to_string(),
                ctx.sockets(),
                ctx.socket_dispatch_tx(),
            )
        });
        Ok(registry
            .tcp_accept(
                plugin_name,
                listener_id,
                timeout_ms,
                connection_event_name,
                push_chunk_size,
                push_tx,
            )
            .await)
    }

    async fn tcp_listener_close(
        accessor: &Accessor<PluginCtxV4, Self>,
        listener_id: u32,
    ) -> wasmtime::Result<Result<(), String>> {
        let registry = accessor.with(|mut access| access.get().sockets());
        Ok(registry.tcp_listener_close(listener_id).await)
    }

    // ── UDP 套接字 ───────────────────────────────────────────────────

    async fn udp_bind(
        accessor: &Accessor<PluginCtxV4, Self>,
        options: socket::UdpBindOptions,
    ) -> wasmtime::Result<Result<socket::UdpInfo, String>> {
        let plan = match plan_udp_bind(options) {
            Ok(plan) => plan,
            Err(err) => return Ok(Err(err)),
        };

        let (app_handle, plugin_name, permissions, registry, push_tx) =
            accessor.with(|mut access| {
                let ctx = access.get();
                (
                    ctx.app_handle(),
                    ctx.plugin_name().to_string(),
                    ctx.permissions(),
                    ctx.sockets(),
                    ctx.socket_dispatch_tx(),
                )
            });

        let params = json!({
            "plugin": plugin_name,
            "port": plan.bind_addr.port(),
            "scope": udp_scope_label(plan.scope),
        });
        if !check_permission_declared(&app_handle, permissions.as_ref(), PERM_UDP, params).await {
            return Ok(Err("permission denied".to_string()));
        }

        if matches!(plan.scope, socket::UdpBindScope::AllInterfaces) {
            let lan_params = json!({
                "plugin": plugin_name,
                "action": "udp-bind",
                "port": plan.bind_addr.port(),
            });
            if !check_permission_declared(&app_handle, permissions.as_ref(), PERM_LAN, lan_params)
                .await
            {
                return Ok(Err(
                    "permission denied for binding UDP on all interfaces (requires socket.lan)"
                        .to_string(),
                ));
            }
        }

        Ok(registry.udp_bind(plugin_name, plan, push_tx).await)
    }

    async fn udp_connect(
        accessor: &Accessor<PluginCtxV4, Self>,
        id: u32,
        host: String,
        port: u16,
    ) -> wasmtime::Result<Result<socket::SocketAddr, String>> {
        if port == 0 {
            return Ok(Err("port 0 is not a valid UDP destination".to_string()));
        }
        let (app_handle, plugin_name, permissions, registry) = accessor.with(|mut access| {
            let ctx = access.get();
            (
                ctx.app_handle(),
                ctx.plugin_name().to_string(),
                ctx.permissions(),
                ctx.sockets(),
            )
        });

        let (ipv6, lan_already_granted) = match registry.udp_socket_policy(id) {
            Ok(policy) => policy,
            Err(err) => return Ok(Err(err)),
        };
        let ip_version = if ipv6 {
            socket::IpVersion::V6
        } else {
            socket::IpVersion::V4
        };
        let targets = match resolve_targets(&host, port, ip_version, UDP_RESOLVE_TIMEOUT, false)
            .await
        {
            Ok(targets) => targets,
            Err(err) => return Ok(Err(err)),
        };

        let target = if let Some(&addr) = targets.public.first() {
            addr
        } else if targets.has_non_public_udp() {
            if !lan_already_granted {
                let first_ip = targets
                    .udp_candidates(true)
                    .first()
                    .map(|a| a.ip().to_string())
                    .unwrap_or_default();
                let lan_params = json!({
                    "plugin": plugin_name,
                    "action": "udp-connect",
                    "host": host,
                    "ip": first_ip,
                    "port": port,
                });
                if !check_permission_declared(
                    &app_handle,
                    permissions.as_ref(),
                    PERM_LAN,
                    lan_params,
                )
                .await
                {
                    return Ok(Err(
                        "permission denied for local/LAN/multicast/broadcast UDP target (requires socket.lan)"
                            .to_string(),
                    ));
                }
                registry.mark_udp_lan_granted(id);
            }
            targets.udp_candidates(true)[0]
        } else {
            return Ok(Err("no permitted UDP target address".to_string()));
        };

        Ok(registry.udp_connect_resolved(id, target).await)
    }

    async fn udp_send_to(
        accessor: &Accessor<PluginCtxV4, Self>,
        id: u32,
        host: String,
        port: u16,
        data: Vec<u8>,
    ) -> wasmtime::Result<Result<u32, String>> {
        if port == 0 {
            return Ok(Err("port 0 is not a valid UDP destination".to_string()));
        }
        if data.len() > MAX_UDP_DATAGRAM_BYTES {
            return Ok(Err(format!(
                "udp datagram too large (at most {MAX_UDP_DATAGRAM_BYTES} bytes)"
            )));
        }

        let (app_handle, plugin_name, permissions, registry) = accessor.with(|mut access| {
            let ctx = access.get();
            (
                ctx.app_handle(),
                ctx.plugin_name().to_string(),
                ctx.permissions(),
                ctx.sockets(),
            )
        });

        let (ipv6, lan_already_granted) = match registry.udp_socket_policy(id) {
            Ok(policy) => policy,
            Err(err) => return Ok(Err(err)),
        };
        let ip_version = if ipv6 {
            socket::IpVersion::V6
        } else {
            socket::IpVersion::V4
        };
        let targets = match resolve_targets(&host, port, ip_version, UDP_RESOLVE_TIMEOUT, false)
            .await
        {
            Ok(targets) => targets,
            Err(err) => return Ok(Err(err)),
        };

        let target = if let Some(&addr) = targets.public.first() {
            addr
        } else if targets.has_non_public_udp() {
            if !lan_already_granted {
                let first_ip = targets
                    .udp_candidates(true)
                    .first()
                    .map(|a| a.ip().to_string())
                    .unwrap_or_default();
                let lan_params = json!({
                    "plugin": plugin_name,
                    "action": "udp-send-to",
                    "host": host,
                    "ip": first_ip,
                    "port": port,
                });
                if !check_permission_declared(
                    &app_handle,
                    permissions.as_ref(),
                    PERM_LAN,
                    lan_params,
                )
                .await
                {
                    return Ok(Err(
                        "permission denied for local/LAN/multicast/broadcast UDP target (requires socket.lan)"
                            .to_string(),
                    ));
                }
                registry.mark_udp_lan_granted(id);
            }
            targets.udp_candidates(true)[0]
        } else {
            return Ok(Err("no permitted UDP target address".to_string()));
        };

        Ok(registry.udp_send_to_resolved(id, target, data).await)
    }

    async fn udp_send(
        accessor: &Accessor<PluginCtxV4, Self>,
        id: u32,
        data: Vec<u8>,
    ) -> wasmtime::Result<Result<u32, String>> {
        let registry = accessor.with(|mut access| access.get().sockets());
        Ok(registry.udp_send(id, data).await)
    }

    async fn udp_recv_from(
        accessor: &Accessor<PluginCtxV4, Self>,
        id: u32,
        timeout_ms: Option<u64>,
    ) -> wasmtime::Result<Result<Option<socket::UdpDatagram>, String>> {
        let registry = accessor.with(|mut access| access.get().sockets());
        Ok(registry.udp_recv_from(id, timeout_ms).await)
    }

    async fn udp_recv(
        accessor: &Accessor<PluginCtxV4, Self>,
        id: u32,
        timeout_ms: Option<u64>,
    ) -> wasmtime::Result<Result<Option<Vec<u8>>, String>> {
        let registry = accessor.with(|mut access| access.get().sockets());
        Ok(registry.udp_recv(id, timeout_ms).await)
    }

    async fn udp_peek_from(
        accessor: &Accessor<PluginCtxV4, Self>,
        id: u32,
        timeout_ms: Option<u64>,
    ) -> wasmtime::Result<Result<Option<socket::UdpDatagram>, String>> {
        let registry = accessor.with(|mut access| access.get().sockets());
        Ok(registry.udp_peek_from(id, timeout_ms).await)
    }

    async fn udp_set_broadcast(
        accessor: &Accessor<PluginCtxV4, Self>,
        id: u32,
        enabled: bool,
    ) -> wasmtime::Result<Result<(), String>> {
        let (app_handle, plugin_name, permissions, registry) = accessor.with(|mut access| {
            let ctx = access.get();
            (
                ctx.app_handle(),
                ctx.plugin_name().to_string(),
                ctx.permissions(),
                ctx.sockets(),
            )
        });
        if enabled {
            let (_, lan_already_granted) = match registry.udp_socket_policy(id) {
                Ok(policy) => policy,
                Err(err) => return Ok(Err(err)),
            };
            if !lan_already_granted {
                let lan_params = json!({
                    "plugin": plugin_name,
                    "action": "udp-broadcast",
                });
                if !check_permission_declared(
                    &app_handle,
                    permissions.as_ref(),
                    PERM_LAN,
                    lan_params,
                )
                .await
                {
                    return Ok(Err(
                        "permission denied for UDP broadcast (requires socket.lan)".to_string(),
                    ));
                }
            }
        }
        Ok(registry.udp_set_broadcast(id, enabled))
    }

    async fn udp_join_multicast_v4(
        accessor: &Accessor<PluginCtxV4, Self>,
        id: u32,
        multicast_addr: String,
        interface_ip: Option<String>,
    ) -> wasmtime::Result<Result<(), String>> {
        let multi = match multicast_addr.trim().parse::<std::net::Ipv4Addr>() {
            Ok(ip) if ip.is_multicast() => ip,
            Ok(ip) => return Ok(Err(format!("{ip} is not an IPv4 multicast address"))),
            Err(_) => {
                return Ok(Err(format!(
                    "invalid IPv4 multicast address {multicast_addr:?}"
                )));
            }
        };
        if let Some(iface) = interface_ip.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            if iface.parse::<std::net::Ipv4Addr>().is_err() {
                return Ok(Err(format!("invalid IPv4 interface address {iface:?}")));
            }
        }
        let (app_handle, plugin_name, permissions, registry) = accessor.with(|mut access| {
            let ctx = access.get();
            (
                ctx.app_handle(),
                ctx.plugin_name().to_string(),
                ctx.permissions(),
                ctx.sockets(),
            )
        });
        let (ipv6, lan_already_granted) = match registry.udp_socket_policy(id) {
            Ok(policy) => policy,
            Err(err) => return Ok(Err(err)),
        };
        if ipv6 {
            return Ok(Err(
                "udp-join-multicast-v4 requires an IPv4 socket".to_string()
            ));
        }
        if !lan_already_granted {
            let lan_params = json!({
                "plugin": plugin_name,
                "action": "udp-multicast",
                "ip": multi.to_string(),
            });
            if !check_permission_declared(&app_handle, permissions.as_ref(), PERM_LAN, lan_params)
                .await
            {
                return Ok(Err(
                    "permission denied for UDP multicast (requires socket.lan)".to_string(),
                ));
            }
        }
        Ok(registry.udp_join_multicast_v4(id, &multicast_addr, interface_ip.as_deref()))
    }

    async fn udp_join_multicast_v6(
        accessor: &Accessor<PluginCtxV4, Self>,
        id: u32,
        multicast_addr: String,
        interface_index: u32,
    ) -> wasmtime::Result<Result<(), String>> {
        let multi = match multicast_addr.trim().parse::<std::net::Ipv6Addr>() {
            Ok(ip) if ip.is_multicast() => ip,
            Ok(ip) => return Ok(Err(format!("{ip} is not an IPv6 multicast address"))),
            Err(_) => {
                return Ok(Err(format!(
                    "invalid IPv6 multicast address {multicast_addr:?}"
                )));
            }
        };
        let (app_handle, plugin_name, permissions, registry) = accessor.with(|mut access| {
            let ctx = access.get();
            (
                ctx.app_handle(),
                ctx.plugin_name().to_string(),
                ctx.permissions(),
                ctx.sockets(),
            )
        });
        let (ipv6, lan_already_granted) = match registry.udp_socket_policy(id) {
            Ok(policy) => policy,
            Err(err) => return Ok(Err(err)),
        };
        if !ipv6 {
            return Ok(Err(
                "udp-join-multicast-v6 requires an IPv6 socket".to_string()
            ));
        }
        if !lan_already_granted {
            let lan_params = json!({
                "plugin": plugin_name,
                "action": "udp-multicast",
                "ip": multi.to_string(),
            });
            if !check_permission_declared(&app_handle, permissions.as_ref(), PERM_LAN, lan_params)
                .await
            {
                return Ok(Err(
                    "permission denied for UDP multicast (requires socket.lan)".to_string(),
                ));
            }
        }
        Ok(registry.udp_join_multicast_v6(id, &multicast_addr, interface_index))
    }

    async fn udp_close(
        accessor: &Accessor<PluginCtxV4, Self>,
        id: u32,
    ) -> wasmtime::Result<Result<(), String>> {
        let registry = accessor.with(|mut access| access.get().sockets());
        Ok(registry.udp_close(id).await)
    }

    // ── DNS 解析 ─────────────────────────────────────────────────────

    async fn resolve_host(
        accessor: &Accessor<PluginCtxV4, Self>,
        host: String,
        ip_version: socket::IpVersion,
        timeout_ms: Option<u32>,
    ) -> wasmtime::Result<Result<Vec<String>, String>> {
        let (app_handle, plugin_name, permissions) = accessor.with(|mut access| {
            let ctx = access.get();
            (
                ctx.app_handle(),
                ctx.plugin_name().to_string(),
                ctx.permissions(),
            )
        });

        let base_perm = if is_permission_declared(permissions.as_ref(), PERM_TCP) {
            PERM_TCP
        } else if is_permission_declared(permissions.as_ref(), PERM_UDP) {
            PERM_UDP
        } else {
            return Ok(Err(
                "permission denied (requires socket.tcp or socket.udp)".to_string(),
            ));
        };
        let params = json!({
            "plugin": plugin_name,
            "host": host,
        });
        if !check_permission_declared(&app_handle, permissions.as_ref(), base_perm, params).await {
            return Ok(Err("permission denied".to_string()));
        }

        let targets = match resolve_targets(
            &host,
            0,
            ip_version,
            resolve_timeout(timeout_ms),
            false,
        )
        .await
        {
            Ok(targets) => targets,
            Err(err) => return Ok(Err(err)),
        };

        let mut ips: Vec<String> = targets.public.iter().map(|a| a.ip().to_string()).collect();

        if targets.has_non_public_udp() && is_permission_declared(permissions.as_ref(), PERM_LAN) {
            let lan_params = json!({
                "plugin": plugin_name,
                "action": "resolve-host",
                "host": host,
            });
            if check_permission_declared(&app_handle, permissions.as_ref(), PERM_LAN, lan_params)
                .await
            {
                for addr in targets
                    .local
                    .iter()
                    .chain(targets.multicast.iter())
                    .chain(targets.broadcast.iter())
                {
                    let ip = addr.ip().to_string();
                    if !ips.contains(&ip) {
                        ips.push(ip);
                    }
                }
            }
        }

        if ips.is_empty() {
            return Ok(Err(
                "permission denied for resolving local/LAN address (requires socket.lan)"
                    .to_string(),
            ));
        }

        Ok(Ok(ips))
    }
}
