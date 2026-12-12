wit_bindgen::generate!({
    path: "../../wit",
    world: "psys-world-v5-sockets",
    generate_all,
});

use exports::astrobox::psys_web_v5::backend::{EventType, Guest};

struct Plugin;
export!(Plugin);

impl Guest for Plugin {
    async fn on_load() -> Result<(), String> {
        Ok(())
    }

    async fn on_event(_kind: EventType, _payload: String) {}

    async fn on_web_request(method: String, payload: String) -> Result<String, String> {
        if method == "network-contract" {
            use wasi::sockets::{ip_name_lookup, types};
            let _socket = types::TcpSocket::create(types::IpAddressFamily::Ipv4)
                .map_err(|error| format!("cannot create socket: {error:?}"))?;
            return ip_name_lookup::resolve_addresses("localhost".to_owned())
                .await
                .map(|_| "null".into())
                .map_err(|error| format!("cannot resolve localhost: {error:?}"));
        }
        if method != "echo" {
            return Err("unknown method".into());
        }
        astrobox::psys_web_v5::host::emit("echo.received", &payload)?;
        Ok(payload)
    }
}
