//! Pass a short-lived sandbox path, never a host file path, to resource-install.
use crate::plugin::Plugin;
use crate::resource_install::{ResourceInstallOutcome, ResourceInstallRequest};
use anyhow::{Result, ensure};
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;

impl Plugin {
    pub fn accepts_drop(&self, path: &Path) -> bool {
        !self.state.disabled
            && self.state.loaded
            && self.manifest.handles_install_file(path)
            && self.runtime.has_resource_install_handler()
    }

    pub fn drop_cache(&self) -> Result<PathBuf> {
        self.storage.ensure_dirs()?;
        Ok(self.storage.cache_dir().to_owned())
    }
}

fn stage(source: &Path, cache: &Path) -> Result<NamedTempFile> {
    ensure!(
        source.symlink_metadata()?.is_file(),
        "expected a regular file"
    );
    let mut input = std::fs::File::open(source)?;
    ensure!(input.metadata()?.is_file(), "expected a regular file");
    let suffix = source.extension().and_then(|v| v.to_str()).unwrap_or("");
    ensure!(
        !suffix.is_empty()
            && suffix
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-')),
        "invalid extension"
    );
    let mut file = tempfile::Builder::new()
        .prefix("drop-")
        .suffix(&format!(".{suffix}"))
        .tempfile_in(cache)?;
    std::io::copy(&mut input, &mut file)?;
    Ok(file)
}

impl crate::plugin::PluginRuntime {
    pub async fn install_drop(
        &self,
        path: PathBuf,
        cache: PathBuf,
        targets: Vec<String>,
    ) -> Result<Vec<ResourceInstallOutcome>> {
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| anyhow::anyhow!("invalid filename"))?
            .to_owned();
        let staged = tokio::task::spawn_blocking(move || stage(&path, &cache)).await??;
        let token = staged.path().file_name().unwrap().to_string_lossy();
        let data =
            serde_json::json!({ "path": format!("/cache/{token}"), "fileName": name }).to_string();
        let mut results = Vec::new();
        for (index, device_addr) in targets.into_iter().enumerate() {
            let request = ResourceInstallRequest {
                request_id: format!("{token}-{index}"),
                provider: "LocalFile".into(),
                resource_id: token.to_string(),
                resource_name: name.clone(),
                resource_type: "other".into(),
                download_key: String::new(),
                version: String::new(),
                version_code: None,
                device_addr,
                is_update: false,
                data: data.clone(),
            };
            request.validate().map_err(anyhow::Error::msg)?;
            let result = self
                .call_resource_install(request)
                .await
                .unwrap_or_else(|e| ResourceInstallOutcome::Failed {
                    message: e.to_string(),
                });
            let stop = !matches!(result, ResourceInstallOutcome::Queued);
            results.push(result);
            if stop {
                break;
            }
        }
        Ok(results)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stages_only_a_copy_until_the_handler_returns() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("example.xyz");
        std::fs::write(&src, b"sample").unwrap();
        let file = stage(&src, dir.path()).unwrap();
        let tmp = file.path().to_owned();
        assert_eq!(std::fs::read(&tmp).unwrap(), b"sample");
        assert_ne!(tmp, src);
        drop(file);
        assert!(!tmp.exists());
        assert!(src.exists());
        assert!(stage(dir.path(), dir.path()).is_err());
    }
}
