//! 每个插件独占一个宿主管理的 JSON 对象。保留值的原始 JSON，避免大整数经过浮点转换。

use serde_json::value::RawValue;
use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, Weak},
};
use tokio::sync::Mutex as AsyncMutex;

const MAX_KEY_BYTES: usize = 256;
const MAX_VALUE_BYTES: usize = 128 * 1024;
const MAX_STORE_BYTES: usize = 1024 * 1024;

type Values = BTreeMap<String, Box<RawValue>>;
type StoreLocks = HashMap<PathBuf, Weak<AsyncMutex<()>>>;

#[derive(Clone, Debug)]
pub(crate) struct KvStore {
    path: PathBuf,
    lock: Arc<AsyncMutex<()>>,
}

impl KvStore {
    pub(crate) fn new(path: PathBuf) -> Self {
        // 热重载时，新旧实例和未结束的阻塞任务可能同时持有同一路径。
        static LOCKS: LazyLock<Mutex<StoreLocks>> = LazyLock::new(Mutex::default);
        let mut locks = LOCKS.lock().unwrap_or_else(|e| e.into_inner());
        let lock = locks.get(&path).and_then(Weak::upgrade).unwrap_or_else(|| {
            locks.retain(|_, lock| lock.strong_count() > 0);
            let lock = Arc::new(AsyncMutex::new(()));
            locks.insert(path.clone(), Arc::downgrade(&lock));
            lock
        });
        Self { path, lock }
    }

    async fn run<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&Path) -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        let path = self.path.clone();
        let guard = self.lock.clone().lock_owned().await;
        tokio::task::spawn_blocking(move || {
            // 调用方被取消后，仍需让阻塞任务持锁到文件操作结束。
            let _guard = guard;
            check_location(&path)?;
            operation(&path)
        })
        .await
        .map_err(|_| "plugin storage task failed")?
    }

    // 插件停止后，已提交的写入仍可能占用文件。
    pub(crate) async fn wait_idle(&self) {
        drop(self.lock.lock().await);
    }

    pub(crate) async fn get(&self, key: String) -> Result<Option<String>, String> {
        check_key(&key)?;
        self.run(move |path| Ok(load(path)?.get(&key).map(|value| value.get().to_owned())))
            .await
    }

    pub(crate) async fn has(&self, key: String) -> Result<bool, String> {
        check_key(&key)?;
        self.run(move |path| Ok(load(path)?.contains_key(&key)))
            .await
    }

    pub(crate) async fn keys(&self) -> Result<Vec<String>, String> {
        self.run(|path| Ok(load(path)?.into_keys().collect())).await
    }

    pub(crate) async fn set(&self, key: String, value: String) -> Result<(), String> {
        check_key(&key)?;
        if value.len() > MAX_VALUE_BYTES {
            return Err("plugin storage value exceeds 128 KiB".into());
        }
        self.run(move |path| {
            let value = RawValue::from_string(value).map_err(|_| "invalid JSON value")?;
            let mut values = load(path)?;
            values.insert(key, value);
            persist(path, &values)
        })
        .await
    }

    pub(crate) async fn remove(&self, key: String) -> Result<(), String> {
        check_key(&key)?;
        self.run(move |path| {
            let mut values = load(path)?;
            if values.remove(&key).is_some() {
                persist(path, &values)?;
            }
            Ok(())
        })
        .await
    }

    pub(crate) async fn clear(&self) -> Result<(), String> {
        // 用户显式清空时，损坏或超限的文件也允许删除。
        self.run(|path| match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(_) => Err("cannot clear plugin storage".into()),
        })
        .await
    }
}

fn check_key(key: &str) -> Result<(), String> {
    if key.len() > MAX_KEY_BYTES {
        return Err("plugin storage key exceeds 256 bytes".into());
    }
    Ok(())
}

fn check_location(path: &Path) -> Result<(), String> {
    let parent = path.parent().ok_or("missing plugin storage directory")?;
    match fs::symlink_metadata(parent) {
        Ok(meta) if meta.is_dir() => {}
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        _ => return Err("invalid plugin storage directory".into()),
    }
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        _ => Err("invalid plugin storage file".into()),
    }
}

fn load(path: &Path) -> Result<Values, String> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Values::new()),
        Err(_) => return Err("cannot open plugin storage".into()),
    };
    let mut json = String::new();
    file.take((MAX_STORE_BYTES + 1) as u64)
        .read_to_string(&mut json)
        .map_err(|_| "cannot read plugin storage")?;
    if json.len() > MAX_STORE_BYTES {
        return Err("plugin storage exceeds 1 MiB".into());
    }
    let values: Values = serde_json::from_str(&json).map_err(|_| "invalid plugin storage JSON")?;
    if values
        .iter()
        .any(|(k, v)| k.len() > MAX_KEY_BYTES || v.get().len() > MAX_VALUE_BYTES)
    {
        return Err("invalid plugin storage entry".into());
    }
    Ok(values)
}

fn persist(path: &Path, values: &Values) -> Result<(), String> {
    let bytes = serde_json::to_vec(values).map_err(|_| "cannot encode plugin storage")?;
    if bytes.len() > MAX_STORE_BYTES {
        return Err("plugin storage exceeds 1 MiB".into());
    }

    // 目录仅由插件管理器创建，卸载后未完成的写入不能重建目录。
    let temporary = path.with_file_name(format!(".storage-{:032x}.tmp", rand::random::<u128>()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&temporary)
        .map_err(|_| "cannot create plugin storage")?;
    let result = (|| {
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result.map_err(|_| "cannot save plugin storage".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            let root =
                std::env::temp_dir().join(format!("plugin-kv-{:032x}", rand::random::<u128>()));
            fs::create_dir(&root).unwrap();
            Self(root)
        }

        fn store(&self) -> KvStore {
            KvStore::new(self.0.join("storage.json"))
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn round_trip_preserves_json_and_distinguishes_null_from_missing() {
        let dir = TestDirectory::new();
        let kv = dir.store();
        assert!(kv.keys().await.unwrap().is_empty());
        assert_eq!(kv.get("missing".into()).await.unwrap(), None);
        assert!(!kv.path.exists());

        let json = r#"{"id":123456789012345678901234567890,"list":[true, 1.2300, "中文"]}"#;
        kv.set("profile".into(), json.into()).await.unwrap();
        kv.set("other".into(), "null".into()).await.unwrap();
        drop(kv);

        let reopened = dir.store();
        assert_eq!(reopened.keys().await.unwrap(), ["other", "profile"]);
        assert!(reopened.has("other".into()).await.unwrap());
        assert_eq!(
            reopened.get("other".into()).await.unwrap().as_deref(),
            Some("null")
        );
        assert_eq!(
            reopened.get("profile".into()).await.unwrap().as_deref(),
            Some(json)
        );
        reopened
            .set("profile".into(), "false".into())
            .await
            .unwrap();
        reopened.remove("other".into()).await.unwrap();
        reopened.remove("other".into()).await.unwrap();
        assert!(!reopened.has("other".into()).await.unwrap());
        assert_eq!(
            fs::read_to_string(&reopened.path).unwrap(),
            r#"{"profile":false}"#
        );
        reopened.clear().await.unwrap();
        reopened.clear().await.unwrap();
        assert!(!reopened.path.exists());
    }

    #[tokio::test]
    async fn invalid_and_oversized_inputs_do_not_overwrite_previous_state() {
        let dir = TestDirectory::new();
        let kv = dir.store();
        let key = "中".repeat(85) + "x";
        let value = format!("{:?}", "x".repeat(MAX_VALUE_BYTES - 2));
        kv.set(key.clone(), value.clone()).await.unwrap();
        let original = fs::read(&kv.path).unwrap();
        assert!(kv.set(key.clone(), "not-json".into()).await.is_err());
        assert!(kv.set(key.clone(), value.clone() + " ").await.is_err());
        let long_key = key + "a";
        assert!(kv.set(long_key.clone(), "1".into()).await.is_err());
        assert!(kv.get(long_key.clone()).await.is_err());
        assert!(kv.has(long_key.clone()).await.is_err());
        assert!(kv.remove(long_key).await.is_err());
        assert_eq!(fs::read(&kv.path).unwrap(), original);
    }

    #[tokio::test]
    async fn quota_includes_encoded_keys_and_json_overhead() {
        let dir = TestDirectory::new();
        let kv = dir.store();
        let value = format!("{:?}", "x".repeat(MAX_VALUE_BYTES - 2));
        for n in 0..7 {
            kv.set(n.to_string(), value.clone()).await.unwrap();
        }
        let used = fs::metadata(&kv.path).unwrap().len() as usize;
        let remaining = MAX_STORE_BYTES - used - r#","7":"""#.len();
        kv.set("7".into(), format!("{:?}", "x".repeat(remaining)))
            .await
            .unwrap();
        assert_eq!(
            fs::metadata(&kv.path).unwrap().len(),
            MAX_STORE_BYTES as u64
        );
        assert!(kv.set("8".into(), "0".into()).await.is_err());
        assert_eq!(kv.keys().await.unwrap().len(), 8);
        kv.remove("7".into()).await.unwrap();
        kv.set("8".into(), "0".into()).await.unwrap();
    }

    #[tokio::test]
    async fn malformed_or_oversized_files_require_explicit_reset() {
        let dir = TestDirectory::new();
        let kv = dir.store();
        for bad in [
            "{".to_owned(),
            "null".to_owned(),
            " ".repeat(MAX_STORE_BYTES) + "{}",
        ] {
            fs::write(&kv.path, &bad).unwrap();
            assert!(kv.keys().await.is_err());
            assert!(kv.set("next".into(), "true".into()).await.is_err());
            assert!(kv.remove("old".into()).await.is_err());
            assert_eq!(fs::read_to_string(&kv.path).unwrap(), bad);
            kv.clear().await.unwrap();
            assert!(!kv.path.exists());
        }
    }

    #[tokio::test]
    async fn concurrent_handles_preserve_all_writes_and_isolate_plugins() {
        let a = TestDirectory::new();
        let b = TestDirectory::new();
        let mut tasks = tokio::task::JoinSet::new();
        for i in 0..16 {
            let kv = a.store();
            tasks.spawn(async move { kv.set(i.to_string(), "true".into()).await });
        }
        b.store().set("0".into(), "false".into()).await.unwrap();
        while let Some(result) = tasks.join_next().await {
            result.unwrap().unwrap();
        }
        assert_eq!(a.store().keys().await.unwrap().len(), 16);
        assert_eq!(
            a.store().get("0".into()).await.unwrap().as_deref(),
            Some("true")
        );
        a.store().clear().await.unwrap();
        assert_eq!(
            b.store().get("0".into()).await.unwrap().as_deref(),
            Some("false")
        );
    }

    #[tokio::test]
    async fn cancelled_call_holds_lock_until_worker_exits() {
        let dir = TestDirectory::new();
        let kv = dir.store();
        let (entered, started) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let caller = tokio::spawn(async move {
            kv.run(move |_| {
                entered.send(()).unwrap();
                wait.recv().unwrap();
                Ok(())
            })
            .await
        });
        started.await.unwrap();
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        let reopened = dir.store();
        assert!(reopened.lock.try_lock().is_err());
        release.send(()).unwrap();
        reopened.clear().await.unwrap();
    }

    #[tokio::test]
    async fn failed_write_leaves_no_temporary_file_or_recreated_directory() {
        let dir = TestDirectory::new();
        let kv = dir.store();
        fs::create_dir(&kv.path).unwrap();
        assert!(persist(&kv.path, &Values::new()).is_err());
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
        fs::remove_dir_all(&dir.0).unwrap();
        let error = kv.set("x".into(), "true".into()).await.unwrap_err();
        assert!(!error.contains(dir.0.to_str().unwrap()));
        assert!(!dir.0.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn storage_rejects_file_and_directory_symlinks() {
        use std::os::unix::fs::symlink;
        let a = TestDirectory::new();
        let b = TestDirectory::new();
        let target = b.store();
        target.set("x".into(), "1".into()).await.unwrap();
        symlink(&target.path, a.store().path).unwrap();
        let alias = a.0.join("alias");
        symlink(&b.0, &alias).unwrap();
        for kv in [a.store(), KvStore::new(alias.join("storage.json"))] {
            assert!(kv.get("x".into()).await.is_err());
            assert!(kv.set("x".into(), "2".into()).await.is_err());
            assert!(kv.clear().await.is_err());
        }
        assert_eq!(target.get("x".into()).await.unwrap().as_deref(), Some("1"));
    }
}
