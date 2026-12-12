//! 每个插件独占一份持久化数据和缓存，键值文件仅由宿主读写。
mod kv;
mod owners;

pub(crate) use kv::KvStore;
pub(crate) use owners::{InstallPlan, StorageService};

use anyhow::{Context, Result, ensure};
use serde::Serialize;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct PluginStorage {
    data: PathBuf,
    files: PathBuf,
    cache: PathBuf,
    kv: KvStore,
    pub(crate) mounted: bool,
}

#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct StorageUsage {
    pub data_bytes: u64,
    pub cache_bytes: u64,
}

fn ensure_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path)?;
    ensure!(
        fs::symlink_metadata(path)?.is_dir(),
        "invalid plugin storage directory"
    );
    Ok(())
}

fn remove_dir(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            ensure!(meta.is_dir(), "invalid plugin storage directory");
            fs::remove_dir_all(path)?;
        }
        Err(e) if e.kind() == ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

// 用量只统计普通文件，跳过符号链接。
fn directory_bytes(root: &Path) -> Result<u64> {
    let mut total = 0u64;
    let mut pending = vec![root.to_path_buf()];
    while let Some(path) = pending.pop() {
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        if meta.is_file() {
            total = total.saturating_add(meta.len());
        } else if meta.is_dir() {
            for entry in fs::read_dir(path)? {
                pending.push(entry?.path());
            }
        }
    }
    Ok(total)
}

impl PluginStorage {
    fn new(data: PathBuf, cache: PathBuf) -> Self {
        Self {
            files: data.join("files"),
            kv: KvStore::new(data.join("storage.json")),
            mounted: false,
            data,
            cache,
        }
    }

    pub(crate) fn ensure_dirs(&self) -> Result<()> {
        ensure_dir(self.data.parent().unwrap())?;
        ensure_dir(&self.data)?;
        ensure_dir(&self.files)?;
        ensure_dir(self.cache.parent().unwrap())?;
        ensure_dir(&self.cache)
    }

    pub(crate) fn files_dir(&self) -> &Path {
        &self.files
    }
    pub(crate) fn cache_dir(&self) -> &Path {
        &self.cache
    }
    pub(crate) fn kv(&self) -> &KvStore {
        &self.kv
    }

    // WASI libc 也会将相对路径 data/、cache/ 匹配到预打开目录。
    pub(crate) fn configure_mounts<'a>(
        &mut self,
        enabled: Option<bool>,
        mut imports: impl Iterator<Item = &'a str>,
    ) {
        self.mounted =
            enabled.unwrap_or_else(|| imports.any(|name| name == "astrobox:psys-host/storage"));
    }

    pub(crate) fn mounts(&self) -> impl Iterator<Item = (&'static str, &Path)> {
        [("/data", self.files_dir()), ("/cache", self.cache_dir())]
            .into_iter()
            .filter(|_| self.mounted)
    }

    pub async fn usage(&self) -> Result<StorageUsage> {
        let storage = self.clone();
        tokio::task::spawn_blocking(move || {
            Ok(StorageUsage {
                data_bytes: directory_bytes(&storage.data)?,
                cache_bytes: directory_bytes(&storage.cache)?,
            })
        })
        .await?
    }

    fn has_contents(&self) -> Result<bool> {
        for path in [&self.files, &self.cache] {
            if path.try_exists()? {
                ensure!(
                    fs::symlink_metadata(path)?.is_dir(),
                    "invalid plugin storage directory"
                );
                if fs::read_dir(path)?.next().transpose()?.is_some() {
                    return Ok(true);
                }
            }
        }
        Ok(self.data.join("storage.json").try_exists()?)
    }

    // 调用前先停止实例，释放预打开目录及插件持有的文件句柄。
    pub(crate) async fn clear(&self, cache_only: bool, uninstall: bool) -> Result<()> {
        if !cache_only {
            self.kv.clear().await.map_err(anyhow::Error::msg)?;
        }
        let storage = self.clone();
        tokio::task::spawn_blocking(move || {
            remove_dir(&storage.cache).context("failed to clear plugin cache")?;
            if !cache_only {
                remove_dir(&storage.data).context("failed to clear plugin data")?;
            }
            if !uninstall {
                storage.ensure_dirs()?;
            }
            Ok(())
        })
        .await?
    }
}

#[cfg(test)]
mod tests;
