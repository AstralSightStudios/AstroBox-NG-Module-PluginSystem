wasmtime_v4::component::bindgen!({
    path: "wit",
    world: "psys-storage",
    wasmtime_crate: wasmtime_v4,
    imports: { default: async },
});

crate::api::host::storage::impl_storage_host!(astrobox::psys_host::storage::Host);
