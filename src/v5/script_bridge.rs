//! Typed dispatch to the existing component Host traits, generated from WIT.
//! Only interpreted plugin instances can use this bridge; web frames do not get it.

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use wasmtime_v4::component::Accessor;

use crate::v4::ctx::PluginCtxV4;

pub(super) mod wire;
pub(super) const CATALOG: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/script-catalog.json"));
pub(super) type ScriptAccessor = Accessor<PluginCtxV4, PluginCtxV4>;

fn arguments(payload: Value, count: usize) -> Result<std::vec::IntoIter<Value>> {
    let Value::Array(args) = payload else {
        bail!("WIT host methods take a positional argument array");
    };
    ensure!(
        args.len() == count,
        "expected {count} WIT arguments, got {}",
        args.len()
    );
    Ok(args.into_iter())
}

pub(super) async fn call(store: &ScriptAccessor, method: &str, payload: Value) -> Result<Value> {
    crate::v5::validate_name(method)?;
    // Aliases from the first v5 release; use the same permission-checked adapter.
    match method {
        "os.info" => {
            Ok(json!({ "platform": std::env::consts::OS, "arch": std::env::consts::ARCH }))
        }
        "device.list" => dispatch(store, "device.get-device-list", json!([])).await,
        "device.connected" => dispatch(store, "device.get-connected-device-list", json!([])).await,
        _ => dispatch(store, method, payload).await,
    }
}

include!(concat!(env!("OUT_DIR"), "/script-dispatch.rs"));

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v4::bindings::astrobox::psys_host_v4::{http_server, queue};

    #[test]
    fn catalog_tracks_v5_and_excludes_legacy_ui() {
        let catalog: Value = serde_json::from_slice(CATALOG).unwrap();
        assert_eq!(catalog["register"]["register-provider"], 2);
        assert_eq!(catalog["device"]["get-connected-device-list"], 0);
        assert_eq!(catalog["http-server"]["start"], 1);
        assert!(catalog["ui"].is_null());
        assert!(catalog["register"]["register-card"].is_null());
        assert!(catalog["host"].is_null());
        assert!(catalog["socket"].is_null());
        assert_eq!(catalog["websocket"]["connect"], 1);
    }

    #[test]
    fn generated_records_and_variants_round_trip() {
        let response: http_server::Response =
            wire::decode(json!({ "status": 201, "headers": [], "body": {"$bytes": "AP8="} }))
                .unwrap();
        assert_eq!(response.body, vec![0, 255]);
        assert_eq!(wire::encode(response).unwrap()["body"]["$bytes"], "AP8=");
        let source: queue::InstallSource =
            wire::decode(json!({ "tag": "bytes", "val": {"$bytes": "AAE="} })).unwrap();
        assert!(matches!(source, queue::InstallSource::Bytes(bytes) if bytes == [0, 1]));
        assert!(
            wire::decode::<http_server::Response>(
                json!({ "status": 201, "headers": [], "body": {"$bytes":"AP8="}, "typo": 0 })
            )
            .is_err()
        );
    }
}
