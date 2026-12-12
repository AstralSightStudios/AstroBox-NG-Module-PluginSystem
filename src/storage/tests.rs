use super::{PluginStorage, StorageService, StorageUsage};
use crate::manifest::PluginManifest;
use serde_json::json;
use std::{fs, path::PathBuf};

const SOURCE: &str = "https://example.org/plugins/clock/";

struct AppDirs(PathBuf);

impl AppDirs {
    fn new() -> Self {
        let path =
            std::env::temp_dir().join(format!("plugin-storage-{:032x}", rand::random::<u128>()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn open(&self) -> anyhow::Result<StorageService> {
        StorageService::open(&self.0.join("data"), &self.0.join("cache"))
    }

    fn registry(&self) -> PathBuf {
        self.0.join("data/plugin-data/owners.json")
    }
}

impl Drop for AppDirs {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn manifest(name: &str, id: Option<&str>) -> PluginManifest {
    serde_json::from_value(json!({
        "id": id, "name": name, "version": "1.0.0", "description": "", "author": "test",
        "website": "", "icon": "icon.png", "entry": "main.wasm", "api_level": 2,
        "wasi_version": 2, "permissions": []
    }))
    .unwrap()
}

#[test]
fn invalid_folder_never_enters_the_registry() {
    let dirs = AppDirs::new();
    let mut service = dirs.open().unwrap();
    for folder in [
        "",
        ".",
        ".. ",
        "/absolute",
        "nested/path",
        "invalid:folder",
        "bad.",
    ] {
        assert!(service.load(folder, &manifest("test", None)).is_err());
    }
    assert!(!dirs.registry().exists());
    service.load("known", &manifest("test", None)).unwrap();
    assert_eq!(dirs.open().unwrap().name_for_folder("known"), Some("test"));
}

#[test]
fn legacy_guest_keeps_its_package_paths_until_storage_is_enabled() {
    let dirs = AppDirs::new();
    let mut storage = install(&mut dirs.open().unwrap(), &manifest("clock", None));
    let imports = ["astrobox:psys-host/storage"];
    storage.configure_mounts(None, ["astrobox:psys-host/event"].into_iter());
    assert_eq!(storage.mounts().count(), 0);
    storage.configure_mounts(None, imports.into_iter());
    assert_eq!(
        storage.mounts().collect::<Vec<_>>(),
        [
            ("/data", storage.files_dir()),
            ("/cache", storage.cache_dir())
        ]
    );
    storage.configure_mounts(Some(false), imports.into_iter());
    assert_eq!(storage.mounts().count(), 0);
    storage.configure_mounts(Some(true), std::iter::empty());
    assert_eq!(storage.mounts().count(), 2);
}

fn install(service: &mut StorageService, manifest: &PluginManifest) -> PluginStorage {
    let plan = service.prepare(manifest, Some(SOURCE.into())).unwrap();
    assert!(!plan.needs_consent().unwrap());
    service.commit(&plan).unwrap();
    plan.storage
}

#[tokio::test]
async fn verified_update_can_add_id_and_change_api_level_without_losing_data() {
    let dirs = AppDirs::new();
    let mut service = dirs.open().unwrap();
    let old = install(&mut service, &manifest("clock", None));
    old.kv().set("volume".into(), "5".into()).await.unwrap();
    fs::write(old.files_dir().join("alarm"), b"hello").unwrap();

    let mut next = manifest("clock", Some("org.example.clock"));
    next.version = "2.0.0".into();
    next.api_level = 4;
    let updated = install(&mut service, &next);
    assert_eq!(updated.files_dir(), old.files_dir());
    let reopened = dirs.open().unwrap().load("clock", &next).unwrap();
    assert_eq!(
        reopened.kv().get("volume".into()).await.unwrap().as_deref(),
        Some("5")
    );
    assert_eq!(
        fs::read(reopened.files_dir().join("alarm")).unwrap(),
        b"hello"
    );
}

#[test]
fn stable_id_preserves_storage_after_rename_and_restart() {
    let dirs = AppDirs::new();
    let mut service = dirs.open().unwrap();
    let old = install(&mut service, &manifest("clock", Some("org.example.clock")));
    fs::write(old.files_dir().join("config"), b"yes").unwrap();
    let renamed = manifest("闹钟", Some("org.example.clock"));
    let plan = service.prepare(&renamed, Some(SOURCE.into())).unwrap();
    assert!(!plan.needs_consent().unwrap());
    assert_eq!(plan.previous_name.as_deref(), Some("clock"));
    assert_eq!(plan.folder, "clock");
    service.commit(&plan).unwrap();
    let reopened = dirs.open().unwrap().load(&plan.folder, &renamed).unwrap();
    assert_eq!(reopened.files_dir(), old.files_dir());
    assert_eq!(reopened.cache_dir(), old.cache_dir());
}

#[test]
fn failed_registry_write_does_not_publish_an_uncommitted_rename() {
    let dirs = AppDirs::new();
    let mut service = dirs.open().unwrap();
    let old = manifest("clock", Some("org.example.clock"));
    let renamed = manifest("alarm", old.id.as_deref());
    install(&mut service, &old);
    let plan = service.prepare(&renamed, Some(SOURCE.into())).unwrap();
    let registry = dirs.registry();
    let backup = dirs.0.join("owners.bak");
    fs::rename(&registry, &backup).unwrap();
    fs::create_dir(&registry).unwrap();
    assert!(service.commit(&plan).is_err());
    assert_eq!(service.name_for_folder("clock"), Some("clock"));
    assert_eq!(service.name_for_folder("alarm"), None);
    fs::remove_dir(&registry).unwrap();
    fs::rename(backup, &registry).unwrap();
    service.commit(&plan).unwrap();
    assert_eq!(dirs.open().unwrap().name_for_folder("clock"), Some("alarm"));
}

#[test]
fn interrupted_rename_uses_the_last_committed_installation() {
    let dirs = AppDirs::new();
    let root = dirs.0.join("plugins");
    let backup = dirs.0.join("backup");
    let staging = dirs.0.join("staging");
    let destination = root.join("clock");
    let mut service = dirs.open().unwrap();
    let id = Some("org.example.clock");
    let previous = manifest("alarm", id);
    let next = manifest("timer", id);
    let original = install(&mut service, &manifest("clock", id));
    install(&mut service, &previous);

    let write_package = |path: &std::path::Path, plugin: &PluginManifest| {
        fs::create_dir_all(path).unwrap();
        fs::write(
            path.join("manifest.json"),
            serde_json::to_vec(plugin).unwrap(),
        )
        .unwrap();
    };
    write_package(&backup, &previous);
    write_package(&destination, &next);
    dirs.open()
        .unwrap()
        .recover_backup(&backup, &root, &staging)
        .unwrap();
    assert_eq!(
        PluginManifest::load_from_dir(&destination).unwrap().name,
        "alarm"
    );

    fs::rename(&destination, &backup).unwrap();
    write_package(&destination, &next);
    install(&mut service, &next);
    let mut reopened = dirs.open().unwrap();
    reopened.recover_backup(&backup, &root, &staging).unwrap();
    assert_eq!(
        PluginManifest::load_from_dir(&destination).unwrap().name,
        "timer"
    );
    assert!(!backup.exists());
    assert!(!root.join("alarm").exists());
    assert_eq!(
        reopened.load("clock", &next).unwrap().files_dir(),
        original.files_dir()
    );
}

#[tokio::test]
async fn unverified_updates_need_consent_only_when_content_exists() {
    let dirs = AppDirs::new();
    let mut service = dirs.open().unwrap();
    let plugin = manifest("clock", None);
    let storage = install(&mut service, &plugin);
    let local = || {
        service
            .prepare(&plugin, None)
            .unwrap()
            .needs_consent()
            .unwrap()
    };
    assert!(!local());
    fs::write(storage.cache_dir().join("download"), b"x").unwrap();
    assert!(local());
    storage.clear(true, false).await.unwrap();
    fs::write(storage.files_dir().join("settings"), b"y").unwrap();
    assert!(local());
    storage.clear(false, false).await.unwrap();
    storage
        .kv()
        .set("color".into(), "null".into())
        .await
        .unwrap();
    assert!(local());
    let changed = service
        .prepare(&plugin, Some("https://elsewhere.example/".into()))
        .unwrap();
    assert!(changed.needs_consent().unwrap());
    assert!(
        !service
            .prepare(&plugin, Some(SOURCE.into()))
            .unwrap()
            .needs_consent()
            .unwrap()
    );
}

#[test]
fn editing_a_manifest_cannot_claim_another_installation_or_change_registered_id() {
    let dirs = AppDirs::new();
    let mut service = dirs.open().unwrap();
    let a = manifest("clock", Some("org.example.clock"));
    let b = manifest("weather", Some("org.example.weather"));
    let first = service.load("first-folder", &a).unwrap();
    let second = service.load("second-folder", &b).unwrap();
    assert_ne!(first.files_dir(), second.files_dir());
    let mut reopened = dirs.open().unwrap();
    assert!(reopened.load("first-folder", &b).is_err());
    assert!(reopened.load("other-folder", &a).is_err());
    let forged = manifest("clock", Some("org.example.weather"));
    assert!(reopened.prepare(&forged, None).is_err());
    assert!(reopened.prepare(&manifest("clock", None), None).is_err());
    assert!(
        reopened
            .prepare(&manifest("clock", Some("org.other.clock")), None)
            .is_err()
    );
    assert!(
        reopened
            .prepare(&manifest("first-folder", None), None)
            .is_err()
    );
    assert_eq!(
        reopened.load("first-folder", &a).unwrap().files_dir(),
        first.files_dir()
    );
}

#[tokio::test]
async fn retained_data_survives_uninstall_but_unverified_reinstall_requires_consent() {
    let dirs = AppDirs::new();
    let mut service = dirs.open().unwrap();
    let plugin = manifest("clock", None);
    let old = service.load("clock", &plugin).unwrap();
    old.kv().set("alarm".into(), "true".into()).await.unwrap();
    fs::write(old.files_dir().join("voice"), b"abc").unwrap();
    fs::write(old.cache_dir().join("download"), b"xyz").unwrap();
    service.uninstall("clock", true).await.unwrap();
    assert!(!old.cache_dir().exists());

    let mut reopened = dirs.open().unwrap();
    assert!(reopened.load("clock", &plugin).is_err());
    reopened.uninstall("clock", false).await.unwrap();
    let plan = reopened.prepare(&plugin, None).unwrap();
    assert!(plan.needs_consent().unwrap());
    reopened.commit(&plan).unwrap();
    let current = dirs.open().unwrap().load("clock", &plugin).unwrap();
    assert_eq!(current.files_dir(), old.files_dir());
    assert_eq!(fs::read(current.files_dir().join("voice")).unwrap(), b"abc");
    assert!(current.kv().has("alarm".into()).await.unwrap());
    assert_eq!(current.usage().await.unwrap().cache_bytes, 0);
}

#[tokio::test]
async fn default_uninstall_discards_only_the_selected_plugin() {
    let dirs = AppDirs::new();
    let mut service = dirs.open().unwrap();
    let clock = manifest("clock", None);
    let storage = install(&mut service, &clock);
    let other = service.load("weather", &manifest("weather", None)).unwrap();
    other.kv().set("units".into(), "1".into()).await.unwrap();
    storage.kv().set("alarm".into(), "1".into()).await.unwrap();
    fs::write(storage.cache_dir().join("download"), b"xyz").unwrap();
    fs::write(storage.files_dir().join("voice"), b"abc").unwrap();
    service.uninstall("clock", false).await.unwrap();
    assert!(!storage.data.exists());
    assert!(!storage.cache_dir().exists());
    assert!(other.kv().has("units".into()).await.unwrap());

    let fresh = install(&mut dirs.open().unwrap(), &clock);
    assert_ne!(fresh.files_dir(), storage.files_dir());
    assert!(!fresh.has_contents().unwrap());
}

#[tokio::test]
async fn usage_and_clear_keep_files_and_cache_separate() {
    let dirs = AppDirs::new();
    let storage = install(&mut dirs.open().unwrap(), &manifest("clock", None));
    let nested = storage.files_dir().join("nested");
    fs::create_dir(&nested).unwrap();
    fs::write(nested.join("ring"), b"12345").unwrap();
    fs::write(storage.cache_dir().join("item"), b"12").unwrap();
    storage.kv().set("x".into(), "1".into()).await.unwrap();
    assert_eq!(
        storage.usage().await.unwrap(),
        StorageUsage {
            data_bytes: 12,
            cache_bytes: 2
        }
    );
    storage.clear(true, false).await.unwrap();
    assert_eq!(
        storage.usage().await.unwrap(),
        StorageUsage {
            data_bytes: 12,
            cache_bytes: 0
        }
    );
    assert!(storage.cache_dir().is_dir());
    fs::write(storage.cache_dir().join("other"), b"x").unwrap();
    storage.clear(false, false).await.unwrap();
    assert_eq!(
        storage.usage().await.unwrap(),
        StorageUsage {
            data_bytes: 0,
            cache_bytes: 0
        }
    );
    assert!(storage.files_dir().is_dir());
    assert!(storage.cache_dir().is_dir());
    assert!(!storage.has_contents().unwrap());
}

#[test]
fn cache_eviction_does_not_destroy_persistent_files() {
    let dirs = AppDirs::new();
    let storage = install(&mut dirs.open().unwrap(), &manifest("clock", None));
    let file = storage.files_dir().join("settings");
    fs::write(&file, b"abc").unwrap();
    fs::remove_dir_all(dirs.0.join("cache")).unwrap();
    storage.ensure_dirs().unwrap();
    assert!(storage.cache_dir().is_dir());
    assert_eq!(fs::read(file).unwrap(), b"abc");
}

#[cfg(unix)]
#[tokio::test]
async fn usage_and_cleanup_do_not_follow_nested_links() {
    use std::os::unix::fs::symlink;
    let dirs = AppDirs::new();
    let storage = install(&mut dirs.open().unwrap(), &manifest("clock", None));
    let external = dirs.0.join("external");
    fs::write(&external, b"private").unwrap();
    symlink(&external, storage.files_dir().join("alias")).unwrap();
    symlink(&dirs.0, storage.cache_dir().join("loop")).unwrap();
    assert_eq!(
        storage.usage().await.unwrap(),
        StorageUsage {
            data_bytes: 0,
            cache_bytes: 0
        }
    );
    storage.clear(false, false).await.unwrap();
    assert_eq!(fs::read(external).unwrap(), b"private");
}

#[cfg(unix)]
#[test]
fn symlinked_registry_and_mount_roots_are_rejected() {
    use std::os::unix::fs::symlink;
    let dirs = AppDirs::new();
    let plugin = manifest("clock", None);
    let storage = install(&mut dirs.open().unwrap(), &plugin);
    for path in [storage.files_dir(), storage.cache_dir()] {
        fs::remove_dir(path).unwrap();
        symlink(&dirs.0, path).unwrap();
        assert!(dirs.open().unwrap().load("clock", &plugin).is_err());
        fs::remove_file(path).unwrap();
        storage.ensure_dirs().unwrap();
    }
    let external = dirs.0.join("other.json");
    fs::rename(dirs.registry(), &external).unwrap();
    symlink(external, dirs.registry()).unwrap();
    assert!(dirs.open().is_err());
}

#[test]
fn corrupt_registry_is_not_overwritten_or_used_for_storage_paths() {
    let dirs = AppDirs::new();
    install(&mut dirs.open().unwrap(), &manifest("clock", None));
    let valid: serde_json::Value =
        serde_json::from_slice(&fs::read(dirs.registry()).unwrap()).unwrap();
    let mut unsafe_key = valid.clone();
    unsafe_key["clock"]["key"] = json!("../outside");
    let mut duplicate = valid.clone();
    duplicate["weather"] = valid["clock"].clone();
    duplicate["weather"]["name"] = json!("weather");
    let mut same_name = valid.clone();
    same_name["weather"] = valid["clock"].clone();
    same_name["weather"]["key"] = json!("1".repeat(32));
    let mut same_id = same_name.clone();
    same_id["weather"]["name"] = json!("weather");
    same_id["clock"]["id"] = json!("org.example.shared");
    same_id["weather"]["id"] = json!("org.example.shared");
    let mut uppercase = valid.clone();
    uppercase["clock"]["key"] = json!("A".repeat(32));
    for bad in [
        "{".to_owned(),
        unsafe_key.to_string(),
        duplicate.to_string(),
        same_name.to_string(),
        same_id.to_string(),
        uppercase.to_string(),
        json!({"../outside": valid["clock"]}).to_string(),
    ] {
        fs::write(dirs.registry(), &bad).unwrap();
        assert!(dirs.open().is_err());
        assert_eq!(fs::read_to_string(dirs.registry()).unwrap(), bad);
    }
}
