use std::{
    fs::File,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use anyhow::Ok;
use pilota_build::BoxClonePlugin;
use volo::FastStr;

use crate::{
    model::{self, Entry},
    util::{
        DEFAULT_CONFIG_FILE, DEFAULT_DIR, ServiceBuilder, collect_no_service_paths,
        download_repos_to_target, get_service_builders_from_services, read_config_from_file,
    },
};

pub struct ConfigBuilder {
    filename: PathBuf,
    plugins: Vec<BoxClonePlugin>,
    out_dir: Option<PathBuf>,
}

#[allow(clippy::large_enum_variant)]
pub enum InnerBuilder {
    Protobuf(
        crate::Builder<crate::grpc_backend::MkGrpcBackend, pilota_build::parser::ProtobufParser>,
    ),
    Thrift(
        crate::Builder<crate::thrift_backend::MkThriftBackend, pilota_build::parser::ThriftParser>,
    ),
}

impl InnerBuilder {
    fn thrift() -> Self {
        InnerBuilder::Thrift(crate::Builder::thrift())
    }

    fn protobuf() -> Self {
        InnerBuilder::Protobuf(crate::Builder::protobuf())
    }

    fn plugin<P: pilota_build::Plugin + 'static>(self, p: P) -> Self {
        match self {
            InnerBuilder::Protobuf(inner) => InnerBuilder::Protobuf(inner.plugin(p)),
            InnerBuilder::Thrift(inner) => InnerBuilder::Thrift(inner.plugin(p)),
        }
    }

    fn write(self) -> anyhow::Result<()> {
        match self {
            InnerBuilder::Protobuf(inner) => inner.write(),
            InnerBuilder::Thrift(inner) => inner.write(),
        }
    }

    fn init_service(self) -> anyhow::Result<(String, String)> {
        match self {
            InnerBuilder::Protobuf(inner) => inner.init_service(),
            InnerBuilder::Thrift(inner) => inner.init_service(),
        }
    }

    fn filename(self, filename: PathBuf) -> Self {
        match self {
            InnerBuilder::Protobuf(inner) => InnerBuilder::Protobuf(inner.filename(filename)),
            InnerBuilder::Thrift(inner) => InnerBuilder::Thrift(inner.filename(filename)),
        }
    }

    fn includes(self, includes: Vec<PathBuf>) -> Self {
        match self {
            InnerBuilder::Protobuf(inner) => InnerBuilder::Protobuf(inner.include_dirs(includes)),
            InnerBuilder::Thrift(inner) => InnerBuilder::Thrift(inner.include_dirs(includes)),
        }
    }

    fn out_dir<P: AsRef<Path>>(self, out_dir: P) -> Self {
        match self {
            InnerBuilder::Protobuf(inner) => InnerBuilder::Protobuf(inner.out_dir(&out_dir)),
            InnerBuilder::Thrift(inner) => InnerBuilder::Thrift(inner.out_dir(&out_dir)),
        }
    }

    pub fn add_service<P>(self, path: P) -> Self
    where
        P: AsRef<Path>,
    {
        match self {
            InnerBuilder::Protobuf(inner) => InnerBuilder::Protobuf(inner.add_service(path)),
            InnerBuilder::Thrift(inner) => InnerBuilder::Thrift(inner.add_service(path)),
        }
    }

    pub fn add_services(mut self, service_builders: Vec<ServiceBuilder>) -> Self {
        for ServiceBuilder {
            path,
            includes,
            touch,
            keep_unknown_fields,
        } in service_builders
        {
            self = self.add_service(path.clone()).includes(includes);
            if !touch.is_empty() {
                self = self.touch([(path.clone(), touch)]);
            }
            if keep_unknown_fields {
                self = self.keep_unknown_fields([path]);
            }
        }
        self
    }

    pub fn touch(self, items: impl IntoIterator<Item = (PathBuf, Vec<impl Into<String>>)>) -> Self {
        match self {
            InnerBuilder::Protobuf(inner) => InnerBuilder::Protobuf(inner.touch(items)),
            InnerBuilder::Thrift(inner) => InnerBuilder::Thrift(inner.touch(items)),
        }
    }

    pub fn ignore_unused(self, ignore_unused: bool) -> Self {
        match self {
            InnerBuilder::Protobuf(inner) => {
                InnerBuilder::Protobuf(inner.ignore_unused(ignore_unused))
            }
            InnerBuilder::Thrift(inner) => InnerBuilder::Thrift(inner.ignore_unused(ignore_unused)),
        }
    }

    pub fn touch_files(self, paths: impl IntoIterator<Item = PathBuf>) -> Self {
        match self {
            InnerBuilder::Protobuf(inner) => InnerBuilder::Protobuf(inner.touch_files(paths)),
            InnerBuilder::Thrift(inner) => InnerBuilder::Thrift(inner.touch_files(paths)),
        }
    }

    pub fn keep_unknown_fields(self, keep: impl IntoIterator<Item = PathBuf>) -> Self {
        match self {
            InnerBuilder::Protobuf(inner) => {
                InnerBuilder::Protobuf(inner.keep_unknown_fields(keep))
            }
            InnerBuilder::Thrift(inner) => InnerBuilder::Thrift(inner.keep_unknown_fields(keep)),
        }
    }

    pub fn split_generated_files(self, split_generated_files: bool) -> Self {
        match self {
            InnerBuilder::Protobuf(inner) => {
                InnerBuilder::Protobuf(inner.split_generated_files(split_generated_files))
            }
            InnerBuilder::Thrift(inner) => {
                InnerBuilder::Thrift(inner.split_generated_files(split_generated_files))
            }
        }
    }

    pub fn common_crate_name(self, name: FastStr) -> Self {
        match self {
            InnerBuilder::Protobuf(inner) => InnerBuilder::Protobuf(inner.common_crate_name(name)),
            InnerBuilder::Thrift(inner) => InnerBuilder::Thrift(inner.common_crate_name(name)),
        }
    }

    pub fn special_namings(self, namings: impl IntoIterator<Item = FastStr>) -> Self {
        match self {
            InnerBuilder::Protobuf(inner) => InnerBuilder::Protobuf(inner.special_namings(namings)),
            InnerBuilder::Thrift(inner) => InnerBuilder::Thrift(inner.special_namings(namings)),
        }
    }

    pub fn dedup(self, dedup_list: Vec<FastStr>) -> Self {
        match self {
            InnerBuilder::Protobuf(inner) => InnerBuilder::Protobuf(inner.dedup(dedup_list)),
            InnerBuilder::Thrift(inner) => InnerBuilder::Thrift(inner.dedup(dedup_list)),
        }
    }

    pub fn with_descriptor(self, with_descriptor: bool) -> Self {
        match self {
            InnerBuilder::Protobuf(inner) => {
                InnerBuilder::Protobuf(inner.with_descriptor(with_descriptor))
            }
            InnerBuilder::Thrift(inner) => {
                InnerBuilder::Thrift(inner.with_descriptor(with_descriptor))
            }
        }
    }

    pub fn with_field_mask(self, with_field_mask: bool) -> Self {
        match self {
            InnerBuilder::Protobuf(inner) => {
                InnerBuilder::Protobuf(inner.with_field_mask(with_field_mask))
            }
            InnerBuilder::Thrift(inner) => {
                InnerBuilder::Thrift(inner.with_field_mask(with_field_mask))
            }
        }
    }

    pub fn with_comments(self, with_comments: bool) -> Self {
        match self {
            InnerBuilder::Protobuf(inner) => {
                InnerBuilder::Protobuf(inner.with_comments(with_comments))
            }
            InnerBuilder::Thrift(inner) => InnerBuilder::Thrift(inner.with_comments(with_comments)),
        }
    }
}

impl ConfigBuilder {
    pub fn new(filename: PathBuf) -> Self {
        ConfigBuilder {
            filename,
            plugins: Vec::new(),
            out_dir: None,
        }
    }

    pub fn plugin<P: pilota_build::ClonePlugin + 'static>(mut self, p: P) -> Self {
        self.plugins.push(BoxClonePlugin::new(p));

        self
    }

    /// Overrides the output directory used by the underlying code generator.
    /// This also relocates downloaded IDL repos from `${OUT_DIR}/idl` to `<out_dir>/idl`.
    pub fn out_dir<P: AsRef<Path>>(mut self, out_dir: P) -> Self {
        self.out_dir = Some(out_dir.as_ref().to_path_buf());
        self
    }

    fn get_out_dir(&self) -> anyhow::Result<PathBuf> {
        if let Some(out_dir) = &self.out_dir {
            return Ok(out_dir.clone());
        }

        // Default to OUT_DIR derived from `DEFAULT_DIR` (which is `${OUT_DIR}/idl`).
        // We intentionally don't check `OUT_DIR` here, because `DEFAULT_DIR` already
        // provides a clear panic message when used outside build.rs.
        Ok(PathBuf::from(DEFAULT_DIR.parent().expect(
            "DEFAULT_DIR should always have a parent directory",
        )))
    }

    fn read_config(&self) -> anyhow::Result<model::SingleConfig> {
        match File::open(&self.filename) {
            Result::Ok(mut file) => {
                // Read-only opens can succeed for directories, including zero-length ones.
                if file.metadata()?.is_dir() {
                    return Err(std::io::Error::from(ErrorKind::IsADirectory).into());
                }
                Ok(read_config_from_file(&mut file)?)
            }
            Err(error) => {
                let parent = self
                    .filename
                    .parent()
                    .filter(|path| !path.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("."));
                // Preserve empty-config behavior without creating files in the source tree.
                // Invalid paths and dangling symlinks must still report the original error.
                if error.kind() == ErrorKind::NotFound
                    // file_name() normalizes trailing separators and `/.`; reject those paths.
                    && self.filename.file_name().is_some_and(|name| {
                        self.filename
                            .as_os_str()
                            .as_encoded_bytes()
                            .ends_with(name.as_encoded_bytes())
                    })
                    && parent.is_dir()
                    && matches!(self.filename.symlink_metadata(), Err(e) if e.kind() == ErrorKind::NotFound)
                {
                    return Ok(model::SingleConfig::new());
                }
                Err(error.into())
            }
        }
    }

    /// Generates code without creating or modifying the input configuration file.
    ///
    /// A missing configuration is treated as empty if its parent directory exists.
    /// Other I/O errors, including dangling symbolic links, are returned to the caller.
    pub fn write(self) -> anyhow::Result<()> {
        println!("cargo:rerun-if-changed={}", self.filename.display());
        let config = self.read_config()?;
        let out_dir = self.get_out_dir()?;
        let idl_dir = out_dir.join("idl");
        config
            .entries
            .into_iter()
            .try_for_each(|(entry_name, entry)| {
                let mut builder = match entry.protocol {
                    model::IdlProtocol::Thrift => InnerBuilder::thrift(),
                    model::IdlProtocol::Protobuf => InnerBuilder::protobuf(),
                }
                .filename(entry.filename.clone())
                .out_dir(&out_dir);

                for p in self.plugins.iter() {
                    builder = builder.plugin(p.clone());
                }

                // download repos and get the repo paths
                let target_dir = idl_dir.join(&entry_name);
                let repo_dir_map = download_repos_to_target(&entry.repos, target_dir)?;

                // collect per-IDL no_service flags from `codegen_option.config.no_service`
                let no_service_paths = collect_no_service_paths(&entry.services, &repo_dir_map);

                // get idl builders from services
                let service_builders =
                    get_service_builders_from_services(&entry.services, &repo_dir_map);

                // add build options to the builder and build
                let mut builder = builder.add_services(service_builders);
                if !no_service_paths.is_empty() {
                    builder = builder.touch_files(no_service_paths);
                }
                builder
                    .ignore_unused(!entry.common_option.touch_all)
                    .special_namings(entry.common_option.special_namings)
                    .split_generated_files(entry.common_option.split_generated_files)
                    .dedup(entry.common_option.dedups)
                    .with_descriptor(entry.common_option.with_descriptor)
                    .with_field_mask(entry.common_option.with_field_mask)
                    .with_comments(entry.common_option.with_comments)
                    .write()?;

                Ok(())
            })?;
        Ok(())
    }
}

impl Default for ConfigBuilder {
    fn default() -> Self {
        ConfigBuilder::new(PathBuf::from(DEFAULT_CONFIG_FILE))
    }
}

pub struct InitBuilder {
    entry: Entry,
}

impl InitBuilder {
    pub fn new(entry: Entry) -> Self {
        InitBuilder { entry }
    }

    pub fn init(self) -> anyhow::Result<(String, String)> {
        let mut builder = match self.entry.protocol {
            model::IdlProtocol::Thrift => InnerBuilder::thrift(),
            model::IdlProtocol::Protobuf => InnerBuilder::protobuf(),
        }
        .filename(self.entry.filename);

        // download repos and get the repo paths
        let temp_target_dir = tempfile::TempDir::new()?;
        let repo_dir_map = download_repos_to_target(&self.entry.repos, temp_target_dir.as_ref())?;

        // collect per-IDL no_service flags from `codegen_option.config.no_service`
        let no_service_paths = collect_no_service_paths(&self.entry.services, &repo_dir_map);

        // get idl builders from services
        let idl_builders = get_service_builders_from_services(&self.entry.services, &repo_dir_map);

        // add services to the builder
        builder = builder.add_services(idl_builders);
        if !no_service_paths.is_empty() {
            builder = builder.touch_files(no_service_paths);
        }

        builder.init_service()
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::{Path, PathBuf},
    };

    use tempfile::tempdir;

    use super::ConfigBuilder;

    fn write_thrift(path: &Path, namespace: &str, type_name: &str) {
        fs::write(
            path,
            format!(
                "namespace rs {namespace}\n\nstruct {type_name} {{\n    1: required string \
                 value,\n}}\n"
            ),
        )
        .unwrap();
    }

    #[test]
    fn write_respects_service_level_no_service_per_path() {
        let dir = tempdir().unwrap();
        let target_idl = dir.path().join("target.thrift");
        let ignored_idl = dir.path().join("ignored.thrift");
        let config_path = dir.path().join("volo.yml");
        let out_dir = dir.path().join("out");

        write_thrift(&target_idl, "no_service_target", "WantedRecord");
        write_thrift(&ignored_idl, "no_service_ignored", "IgnoredRecord");

        fs::write(
            &config_path,
            format!(
                "entries:\n  sample:\n    filename: generated.rs\n    protocol: thrift\n    services:\n      - idl:\n          source: local\n          path: {}\n        codegen_option:\n          config:\n            no_service: true\n      - idl:\n          source: local\n          path: {}\n",
                target_idl.display(),
                ignored_idl.display()
            ),
        )
        .unwrap();

        ConfigBuilder::new(config_path)
            .out_dir(&out_dir)
            .write()
            .unwrap();

        let generated = fs::read_to_string(out_dir.join("generated.rs")).unwrap();
        assert!(generated.contains("WantedRecord"));
        assert!(!generated.contains("IgnoredRecord"));
    }

    #[test]
    fn get_out_dir_prefers_explicit_out_dir() {
        let explicit = tempfile::tempdir()
            .unwrap()
            .path()
            .join("volo-build-explicit-out");

        let out_dir = ConfigBuilder::new(PathBuf::from("volo.yml"))
            .out_dir(&explicit)
            .get_out_dir()
            .unwrap();

        assert_eq!(out_dir, explicit);
    }

    #[test]
    fn write_reads_read_only_config() {
        let dir = tempdir().unwrap();
        let idl_path = dir.path().join("input.thrift");
        let config_path = dir.path().join("volo.yml");
        let out_dir = dir.path().join("out");
        write_thrift(&idl_path, "readonly_config", "GeneratedFromReadonly");
        let config = format!(
            "entries:\n  sample:\n    filename: generated.rs\n    protocol: thrift\n    \
             touch_all: true\n    services:\n      - idl:\n          source: local\n          \
             path: {}\n",
            idl_path.display(),
        );
        fs::write(&config_path, &config).unwrap();
        let original_permissions = fs::metadata(&config_path).unwrap().permissions();
        let mut permissions = original_permissions.clone();
        permissions.set_readonly(true);
        fs::set_permissions(&config_path, permissions).unwrap();

        let result = ConfigBuilder::new(config_path.clone())
            .out_dir(&out_dir)
            .write();
        let remained_readonly = fs::metadata(&config_path).unwrap().permissions().readonly();
        fs::set_permissions(&config_path, original_permissions).unwrap();

        result.unwrap();
        assert!(remained_readonly);
        assert_eq!(fs::read_to_string(&config_path).unwrap(), config);
        let generated = fs::read_to_string(out_dir.join("generated.rs")).unwrap();
        assert!(generated.contains("GeneratedFromReadonly"));
    }

    #[test]
    fn write_missing_config_does_not_create_file() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("volo.yml");

        ConfigBuilder::new(config_path.clone())
            .out_dir(dir.path().join("out"))
            .write()
            .unwrap();

        assert!(!config_path.exists());
    }

    #[test]
    fn write_accepts_empty_config() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("volo.yml");
        fs::write(&config_path, "").unwrap();

        ConfigBuilder::new(config_path.clone())
            .out_dir(dir.path().join("out"))
            .write()
            .unwrap();

        assert_eq!(fs::read(&config_path).unwrap(), b"");
    }

    #[test]
    fn write_rejects_missing_parent_and_empty_path() {
        let dir = tempdir().unwrap();
        for config_path in [dir.path().join("missing/volo.yml"), PathBuf::new()] {
            let error = ConfigBuilder::new(config_path)
                .out_dir(dir.path().join("out"))
                .write()
                .unwrap_err();

            assert_eq!(
                error.downcast_ref::<std::io::Error>().unwrap().kind(),
                std::io::ErrorKind::NotFound,
            );
        }
        assert!(!dir.path().join("missing").exists());
    }

    #[test]
    fn write_rejects_invalid_yaml() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("volo.yml");
        fs::write(&config_path, "entries: [").unwrap();

        let error = ConfigBuilder::new(config_path.clone())
            .out_dir(dir.path().join("out"))
            .write()
            .unwrap_err();

        assert!(error.downcast_ref::<serde_yaml::Error>().is_some());
        assert_eq!(fs::read_to_string(config_path).unwrap(), "entries: [");
    }

    #[test]
    fn write_rejects_directory_paths() {
        let dir = tempdir().unwrap();
        for config_path in [
            dir.path().to_path_buf(),
            dir.path().join("missing/"),
            dir.path().join("missing/."),
        ] {
            assert!(
                ConfigBuilder::new(config_path)
                    .out_dir(dir.path().join("out"))
                    .write()
                    .is_err()
            );
        }
        assert!(!dir.path().join("missing").exists());
    }

    #[cfg(unix)]
    #[test]
    fn write_returns_io_error_for_directory_and_symlink() {
        let dir = tempdir().unwrap();
        let link_path = dir.path().join("directory-link");
        std::os::unix::fs::symlink(dir.path(), &link_path).unwrap();

        for config_path in [dir.path().to_path_buf(), link_path] {
            let error = ConfigBuilder::new(config_path)
                .out_dir(dir.path().join("out"))
                .write()
                .unwrap_err();

            assert_eq!(
                error.downcast_ref::<std::io::Error>().unwrap().kind(),
                std::io::ErrorKind::IsADirectory,
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn write_missing_config_in_read_only_directory_does_not_create_file() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let source_dir = dir.path().join("source");
        fs::create_dir(&source_dir).unwrap();
        let original_permissions = fs::metadata(&source_dir).unwrap().permissions();
        fs::set_permissions(&source_dir, fs::Permissions::from_mode(0o555)).unwrap();

        let result = ConfigBuilder::new(source_dir.join("volo.yml"))
            .out_dir(dir.path().join("out"))
            .write();
        let source_permissions = fs::metadata(&source_dir).unwrap().permissions();
        fs::set_permissions(&source_dir, original_permissions).unwrap();

        result.unwrap();
        assert_eq!(source_permissions.mode() & 0o777, 0o555);
        assert_eq!(fs::read_dir(&source_dir).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn write_reads_symlink_to_read_only_config() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let config_path = dir.path().join("volo.yml");
        let link_path = dir.path().join("config-link");
        let config = "entries: {}\n";
        fs::write(&config_path, config).unwrap();
        std::os::unix::fs::symlink(&config_path, &link_path).unwrap();
        let original_permissions = fs::metadata(&config_path).unwrap().permissions();
        fs::set_permissions(&config_path, fs::Permissions::from_mode(0o444)).unwrap();

        let result = ConfigBuilder::new(link_path.clone())
            .out_dir(dir.path().join("out"))
            .write();
        let config_permissions = fs::metadata(&config_path).unwrap().permissions();
        fs::set_permissions(&config_path, original_permissions).unwrap();

        result.unwrap();
        assert_eq!(config_permissions.mode() & 0o777, 0o444);
        assert_eq!(fs::read_to_string(&config_path).unwrap(), config);
        assert_eq!(fs::read_link(&link_path).unwrap(), config_path);
    }

    #[cfg(unix)]
    #[test]
    fn write_does_not_create_target_of_dangling_symlink() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("volo.yml");
        let target_path = dir.path().join("missing.yml");
        std::os::unix::fs::symlink(&target_path, &config_path).unwrap();

        let error = ConfigBuilder::new(config_path)
            .out_dir(dir.path().join("out"))
            .write()
            .unwrap_err();

        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::NotFound,
        );
        assert!(!target_path.exists());
    }
}
