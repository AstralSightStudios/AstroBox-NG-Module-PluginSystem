use super::{PluginStorage, ensure_dir};
use crate::manifest::PluginManifest;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

// 归属表仅由插件管理器串行访问，安装目录内的文件不能指定存储路径。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Owner {
    key: String,
    name: String,
    id: Option<String>,
    source: Option<String>,
    retained: bool,
}

impl Owner {
    fn matches(&self, manifest: &PluginManifest) -> bool {
        !self.retained && self.name == manifest.name && self.id == manifest.id
    }
}

pub(crate) struct StorageService {
    data: PathBuf,
    cache: PathBuf,
    owners: BTreeMap<String, Owner>,
}

pub(crate) struct InstallPlan {
    pub folder: String,
    pub previous_name: Option<String>,
    pub storage: PluginStorage,
    owner: Owner,
    verified: bool,
}

impl InstallPlan {
    pub fn needs_consent(&self) -> Result<bool> {
        Ok(!self.verified && self.storage.has_contents()?)
    }
}

impl StorageService {
    pub fn validate_folder(folder: &str) -> Result<()> {
        ensure!(
            Path::new(folder).file_name().and_then(|s| s.to_str()) == Some(folder)
                && !folder.contains(['/', '\\', ':'])
                && !folder.trim().ends_with('.')
                && !folder.trim().is_empty(),
            "invalid installation folder"
        );
        Ok(())
    }

    pub fn open(app_data: &Path, app_cache: &Path) -> Result<Self> {
        let data = app_data.join("plugin-data");
        let cache = app_cache.join("plugin-cache");
        ensure_dir(&data)?;
        ensure_dir(&cache)?;
        let index = data.join("owners.json");
        let owners: BTreeMap<String, Owner> = match fs::symlink_metadata(&index) {
            Ok(meta) => {
                ensure!(meta.is_file(), "invalid storage registry");
                serde_json::from_slice(&fs::read(index)?).context("invalid storage registry")?
            }
            Err(err) if err.kind() == ErrorKind::NotFound => BTreeMap::new(),
            Err(err) => return Err(err.into()),
        };
        let mut keys = std::collections::HashSet::new();
        let mut names = std::collections::HashSet::new();
        let mut ids = std::collections::HashSet::new();
        for (folder, owner) in &owners {
            Self::validate_folder(folder)?;
            ensure!(
                names.insert(&owner.name) && owner.id.as_ref().is_none_or(|id| ids.insert(id)),
                "duplicate plugin storage identity"
            );
            ensure!(
                owner.key.len() == 32
                    && owner
                        .key
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                    && keys.insert(&owner.key),
                "invalid plugin storage key"
            );
        }
        Ok(Self {
            data,
            cache,
            owners,
        })
    }

    pub fn name_for_folder(&self, folder: &str) -> Option<&str> {
        self.owners.get(folder).map(|owner| owner.name.as_str())
    }

    // 改名更新沿用首次安装的目录。仅当备份仍是登记版本时，才恢复中断的目录替换。
    pub fn recover_backup(&self, backup: &Path, root: &Path, staging: &Path) -> Result<()> {
        let Ok(manifest) = PluginManifest::load_from_dir(backup) else {
            return Ok(fs::remove_dir_all(backup)?);
        };
        let registered = self
            .owners
            .iter()
            .find(|(_, owner)| owner.matches(&manifest));
        let folder = match registered {
            Some((folder, _)) => folder,
            None if self.owners.iter().any(|(folder, owner)| {
                folder == &manifest.name
                    || owner.name == manifest.name
                    || (manifest.id.is_some() && manifest.id == owner.id)
            }) =>
            {
                return Ok(fs::remove_dir_all(backup)?);
            }
            None => &manifest.name,
        };
        Self::validate_folder(folder)?;
        let destination = root.join(folder);
        if !destination.try_exists()? {
            return Ok(fs::rename(backup, destination)?);
        }
        let Some((_, owner)) = registered else {
            return Ok(fs::remove_dir_all(backup)?);
        };
        let current = PluginManifest::load_from_dir(&destination)?;
        if owner.matches(&current) {
            return Ok(fs::remove_dir_all(backup)?);
        }
        ensure!(
            current.name == manifest.name || (manifest.id.is_some() && current.id == manifest.id),
            "unexpected plugin in the installation directory"
        );
        fs::create_dir_all(staging)?;
        let uncommitted = staging.join(format!("{:032x}", rand::random::<u128>()));
        fs::rename(&destination, &uncommitted)?;
        if let Err(err) = fs::rename(backup, &destination) {
            fs::rename(&uncommitted, &destination)?;
            return Err(err.into());
        }
        Ok(fs::remove_dir_all(uncommitted)?)
    }

    fn storage(&self, owner: &Owner) -> PluginStorage {
        PluginStorage::new(self.data.join(&owner.key), self.cache.join(&owner.key))
    }

    fn save(&mut self, owners: BTreeMap<String, Owner>) -> Result<()> {
        let temporary = self
            .data
            .join(format!(".owners-{:032x}.tmp", rand::random::<u128>()));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        let result = (|| -> Result<()> {
            file.write_all(&serde_json::to_vec(&owners)?)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temporary, self.data.join("owners.json"))?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result?;
        self.owners = owners;
        Ok(())
    }

    // 冷启动只按已登记的安装目录恢复，不能通过改写 manifest 认领其他插件的数据。
    pub fn load(&mut self, folder: &str, manifest: &PluginManifest) -> Result<PluginStorage> {
        Self::validate_folder(folder)?;
        if let Some(owner) = self.owners.get(folder) {
            ensure!(owner.matches(manifest), "plugin storage identity mismatch");
            let storage = self.storage(owner);
            storage.ensure_dirs()?;
            return Ok(storage);
        }
        let mut plan = self.prepare(manifest, None)?;
        ensure!(
            plan.previous_name.is_none(),
            "plugin identity already registered"
        );
        plan.folder = folder.to_owned();
        self.commit(&plan)?;
        Ok(plan.storage)
    }

    pub fn prepare(
        &self,
        manifest: &PluginManifest,
        source: Option<String>,
    ) -> Result<InstallPlan> {
        // 名称、目录和固定 ID 必须指向同一份登记记录。
        Self::validate_folder(&manifest.name)?;
        let mut matches = self.owners.iter().filter(|(folder, owner)| {
            folder.as_str() == manifest.name
                || owner.name == manifest.name
                || (manifest.id.is_some() && owner.id == manifest.id)
        });
        let previous = matches.next();
        ensure!(
            matches.next().is_none(),
            "plugin name and id refer to different installations"
        );
        let (folder, previous_name, key, verified) = if let Some((folder, old)) = previous {
            ensure!(
                old.id.is_none() || old.id == manifest.id,
                "plugin id changed; uninstall the original plugin first"
            );
            ensure!(
                old.name == manifest.name || (old.id.is_some() && old.id == manifest.id),
                "plugin installation folder already in use"
            );
            (
                folder.clone(),
                Some(old.name.clone()),
                old.key.clone(),
                source.is_some() && old.source == source,
            )
        } else {
            (
                manifest.name.clone(),
                None,
                hex::encode(rand::random::<[u8; 16]>()),
                true,
            )
        };
        // 新归属在安装完成前只对待启动的实例生效。
        let owner = Owner {
            key,
            name: manifest.name.clone(),
            id: manifest.id.clone(),
            source,
            retained: false,
        };
        let storage = self.storage(&owner);
        storage.ensure_dirs()?;
        Ok(InstallPlan {
            folder,
            previous_name,
            storage,
            owner,
            verified,
        })
    }

    pub fn commit(&mut self, plan: &InstallPlan) -> Result<()> {
        if self.owners.get(&plan.folder) == Some(&plan.owner) {
            return Ok(());
        }
        let mut owners = self.owners.clone();
        owners.insert(plan.folder.clone(), plan.owner.clone());
        self.save(owners)
    }

    pub async fn uninstall(&mut self, folder: &str, keep_data: bool) -> Result<()> {
        let Some(owner) = self.owners.get(folder).filter(|owner| !owner.retained) else {
            return Ok(());
        };
        self.storage(owner).clear(keep_data, true).await?;
        let mut owners = self.owners.clone();
        if keep_data {
            owners.get_mut(folder).unwrap().retained = true;
        } else {
            owners.remove(folder);
        }
        self.save(owners)
    }
}
