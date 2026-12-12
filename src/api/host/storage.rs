//! 两套 Wasmtime 分别生成绑定，共享同一份 WIT 和键值操作。

wasmtime::component::bindgen!({
    path: "wit",
    world: "psys-storage",
    imports: { default: async },
});

macro_rules! impl_storage_host {
    ($host:path) => {
        impl $host for $crate::storage::PluginStorage {
            async fn get(&mut self, key: String) -> Result<Option<String>, String> {
                self.kv().get(key).await
            }

            async fn set(&mut self, key: String, value: String) -> Result<(), String> {
                self.kv().set(key, value).await
            }

            async fn remove(&mut self, key: String) -> Result<(), String> {
                self.kv().remove(key).await
            }

            async fn has(&mut self, key: String) -> Result<bool, String> {
                self.kv().has(key).await
            }

            async fn keys(&mut self) -> Result<Vec<String>, String> {
                self.kv().keys().await
            }

            async fn clear(&mut self) -> Result<(), String> {
                self.kv().clear().await
            }
        }
    };
}

pub(crate) use impl_storage_host;
impl_storage_host!(astrobox::psys_host::storage::Host);

#[cfg(test)]
pub(crate) fn test_components(host: &str) -> [String; 2] {
    let event = format!(
        r#"(import "astrobox:{host}/event" (instance
            (export "send-event" (func (param "event-name" string) (param "payload" string)))))"#
    );
    let storage = r#"(import "astrobox:psys-host/storage" (instance
        (export "get" (func (param "key" string) (result (result (option string) (error string)))))
        (export "set" (func (param "key" string) (param "value" string) (result (result (error string)))))
        (export "remove" (func (param "key" string) (result (result (error string)))))
        (export "has" (func (param "key" string) (result (result bool (error string)))))
        (export "keys" (func (result (result (list string) (error string)))))
        (export "clear" (func (result (result (error string)))))))"#;
    [
        format!("(component {event})"),
        format!("(component {event} {storage})"),
    ]
}
