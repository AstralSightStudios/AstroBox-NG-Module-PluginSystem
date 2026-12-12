use std::path::{Component, Path, PathBuf};

use cap_std::{ambient_authority, fs::Dir};

use crate::storage::PluginStorage;

pub(crate) struct PluginPaths {
    install: PathBuf,
    data: PathBuf,
    cache: PathBuf,
    mounted: bool,
}

impl PluginPaths {
    pub(crate) fn new(install: &Path, storage: &PluginStorage) -> Self {
        Self {
            install: install.to_owned(),
            data: storage.files_dir().to_owned(),
            cache: storage.cache_dir().to_owned(),
            mounted: storage.mounted,
        }
    }

    // 挂载启用后，WASI 对 data/、cache/ 的相对路径和绝对路径使用相同的目录。
    fn mount<'a>(&self, path: &'a str) -> Option<(&Path, &'a str)> {
        if !self.mounted {
            return None;
        }
        let mut path = path.strip_prefix('/').unwrap_or(path);
        while let Some(rest) = path.strip_prefix("./") {
            path = rest;
        }
        let (name, tail) = path.split_once('/').unwrap_or((path, ""));
        match name {
            "data" => Some((&self.data, tail)),
            "cache" => Some((&self.cache, tail)),
            _ => None,
        }
    }

    pub(crate) fn resolve<'a>(&self, path: &'a str) -> Result<(&Path, &'a str), String> {
        let (root, relative) = match self.mount(path) {
            Some(mount) => mount,
            None if path.starts_with('/') => return Err("unknown plugin directory".into()),
            None => (self.install.as_path(), path),
        };
        if relative.contains([':', '\0'])
            || (!cfg!(windows) && relative.contains('\\'))
            || !Path::new(relative)
                .components()
                .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
        {
            return Err("invalid plugin path".into());
        }
        Ok((root, relative))
    }

    // 旧版队列也接受系统文件选择器返回的宿主路径。
    pub(crate) fn queue_file(&self, path: String) -> Result<String, String> {
        if self.mount(&path).is_none() {
            return Ok(path);
        }
        let (root, relative) = self.resolve(&path)?;
        Ok(resolve_plugin_file(root, relative)?
            .to_string_lossy()
            .into_owned())
    }

    pub(crate) fn copy_selected(
        &self,
        target: &str,
        file_name: &str,
        data: &[u8],
    ) -> Result<(), String> {
        let (root, relative) = self.resolve(target)?;
        let mut dest = PathBuf::from(relative);
        if dest.extension().is_none() {
            if file_name.contains(['/', '\\', ':', '\0'])
                || Path::new(file_name).file_name().is_none()
            {
                return Err("invalid selected file name".into());
            }
            dest.push(file_name);
        }

        // 所有操作相对于同一目录句柄，创建父目录和写入之间替换链接也不能越界。
        let dir = Dir::open_ambient_dir(root, ambient_authority()).map_err(|e| e.to_string())?;
        if let Some(parent) = dest.parent() {
            dir.create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        dir.write(dest, data).map_err(|e| e.to_string())
    }
}

/// 插件视角的相对路径 → 宿主上的真实路径。必须落在插件目录内：不收绝对路径、`..`，
/// 也不认指到目录外的符号链接。
pub(crate) fn resolve_plugin_file(plugin_root: &Path, relative: &str) -> Result<PathBuf, String> {
    let relative = relative.trim();
    if relative.is_empty() {
        return Err("the file path is empty".to_string());
    }
    let candidate = Path::new(relative);
    let clean = candidate
        .components()
        .all(|component| matches!(component, Component::Normal(_) | Component::CurDir));
    if !clean {
        return Err("the file path must be relative to the plugin directory".to_string());
    }
    let root = plugin_root
        .canonicalize()
        .map_err(|err| format!("cannot resolve the plugin directory: {err}"))?;
    let resolved = root
        .join(candidate)
        .canonicalize()
        .map_err(|err| format!("cannot open the file: {err}"))?;
    if !resolved.starts_with(&root) {
        return Err("the file path points outside the plugin directory".to_string());
    }
    if !resolved.is_file() {
        return Err("the path is not a file".to_string());
    }
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> (Self, PluginPaths) {
            let root =
                std::env::temp_dir().join(format!("astrobox-paths-{}", rand::random::<u64>()));
            let paths = PluginPaths {
                mounted: true,
                install: root.join("install"),
                data: root.join("private/files"),
                cache: root.join("scratch"),
            };
            for dir in [&paths.install, &paths.data, &paths.cache] {
                fs::create_dir_all(dir).unwrap();
            }
            (Self(root), paths)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn a_refused_queue_file_returns_to_the_selected_mount() {
        use crate::v4::host::mass::{StagedFile, restore_staged};

        let (fixture, paths) = Fixture::new();
        for (target, file, root) in [
            ("./assets", "assets/test.bin", &paths.install),
            ("./data", "data/test.bin", &paths.data),
            ("cache", "./cache/test.bin", &paths.cache),
            ("/data", "/data/test.bin", &paths.data),
            ("/cache/sub/pkg.bin", "/cache/sub/pkg.bin", &paths.cache),
        ] {
            paths.copy_selected(target, "test.bin", b"example").unwrap();
            let (selected, relative) = paths.resolve(file).unwrap();
            assert_eq!(selected, root);
            let origin = resolve_plugin_file(selected, relative).unwrap();
            if root != &paths.install {
                assert_eq!(
                    PathBuf::from(paths.queue_file(file.into()).unwrap()),
                    origin
                );
            }
            let staged = fixture.0.join("staged.bin");
            fs::rename(&origin, &staged).unwrap();
            let file = StagedFile { origin, staged };
            restore_staged(&file, selected).await;
            assert_eq!(fs::read(root.join(relative)).unwrap(), b"example");
            assert!(!file.staged.exists());
        }
    }

    #[test]
    fn legacy_relative_paths_do_not_require_mounts() {
        let (_fixture, mut paths) = Fixture::new();
        paths.mounted = false;
        assert!(paths.resolve("/data/test.bin").is_err());
        assert!(paths.resolve("/cache/test.bin").is_err());
        assert_eq!(paths.queue_file("/data/file".into()).unwrap(), "/data/file");
        assert_eq!(paths.resolve("./data/test.bin").unwrap().0, paths.install);
    }

    #[test]
    fn rejects_other_roots_and_parent_components() {
        let (_fixture, paths) = Fixture::new();
        for path in [
            "/tmp/leak",
            "//data/file",
            "/data//other",
            "/database/x",
            "/cache-other/x",
            "C:/x",
            "../other",
            "/data/../storage.json",
            "/cache/dir/../../other",
            "/data/..\\secret",
            "/cache/C:/x",
        ] {
            assert!(paths.resolve(path).is_err(), "{path}");
        }
        assert!(paths.copy_selected("/data", "../other", b"x").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn links_cannot_cross_mounts_or_overwrite_private_files() {
        use std::os::unix::fs::symlink;

        let (fixture, paths) = Fixture::new();
        let private = fixture.0.join("private/storage.json");
        fs::write(&private, b"original").unwrap();
        symlink("../storage.json", paths.data.join("other.json")).unwrap();
        symlink(&paths.data, paths.cache.join("other")).unwrap();
        for path in ["/data/other.json", "/cache/other/file.bin"] {
            assert!(paths.copy_selected(path, "test.bin", b"x").is_err());
            let (root, relative) = paths.resolve(path).unwrap();
            assert!(resolve_plugin_file(root, relative).is_err());
            assert!(paths.queue_file(path.into()).is_err());
        }
        assert_eq!(fs::read(private).unwrap(), b"original");
        assert!(!paths.data.join("file.bin").exists());
    }
}
