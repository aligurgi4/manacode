//! Bounded, descriptor-anchored, atomic workspace file mutations.

use super::{
    display_components, open_directory, open_file, parse_relative, read_bounded, sensitive_content,
    sensitive_path, split_parent, text_from_bytes, Fd, ToolError, WorkspaceRegistry,
};
use nix::{
    errno::Errno,
    fcntl::{openat2, renameat, AtFlags, OFlag, OpenHow, ResolveFlag},
    sys::stat::{fchmod, fstat, fstatat, FileStat, Mode, SFlag},
    unistd::{fsync, unlinkat, UnlinkatFlags},
};
use serde::Serialize;
use std::{
    fs::OpenOptions,
    io::Write,
    os::{fd::RawFd, unix::fs::PermissionsExt},
    sync::atomic::{AtomicU64, Ordering},
};

const MAX_TEMP_ATTEMPTS: usize = 32;
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Result of creating or atomically replacing one workspace file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WriteResult {
    /// Workspace-relative path using `/` separators.
    pub path: String,
    /// Number of UTF-8 bytes written.
    pub bytes: usize,
    /// Whether the target did not exist before the write.
    pub created: bool,
}

/// Result of one atomic workspace edit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EditResult {
    /// Workspace-relative path using `/` separators.
    pub path: String,
    /// Number of UTF-8 bytes in the resulting file.
    pub bytes: usize,
    /// Number of exact text occurrences replaced.
    pub replacements: usize,
}

/// Result of deleting one regular workspace file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeleteResult {
    /// Workspace-relative path using `/` separators.
    pub path: String,
    /// Size in bytes of the removed regular file.
    pub bytes: usize,
}

impl WorkspaceRegistry {
    /// Atomically creates or replaces a bounded UTF-8 regular file.
    ///
    /// Parent directories must already exist inside the workspace. Existing
    /// targets must be single-link regular files; symlinks, directories,
    /// special files, hard links, and sensitive paths/content are rejected.
    pub fn write_file(
        &self,
        workspace_id: &str,
        path: &str,
        content: &str,
    ) -> Result<WriteResult, ToolError> {
        let limits = self.snapshot_limits();
        let limit = limits.max_file_write_bytes as usize;
        let components = parse_relative(path, false)?;
        if sensitive_path(&components) {
            return Err(ToolError::Sensitive);
        }
        let bytes = content.as_bytes();
        if bytes.len() > limit {
            return Err(ToolError::TooLarge { limit });
        }
        if content.contains('\0') {
            return Err(ToolError::Binary);
        }
        if sensitive_content(bytes) {
            return Err(ToolError::Sensitive);
        }
        let root = self.pinned_root(workspace_id)?;
        let (parent, name) = split_parent(&components)?;
        let parent_fd = open_directory(root.0, parent)?;
        let existing = checked_existing_target(parent_fd.0, name)?;
        let created = existing.is_none();
        let mode = existing.map_or(0o600, |stat| stat.st_mode & 0o777);
        atomic_replace(parent_fd.0, name, bytes, mode)?;
        Ok(WriteResult {
            path: display_components(&components),
            bytes: bytes.len(),
            created,
        })
    }

    /// Atomically replaces exact text in an existing bounded UTF-8 file.
    ///
    /// The edit fails closed unless the target is a single-link regular file
    /// with non-sensitive path and content. With `replace_all == false`, the
    /// edit requires `old_text` to occur exactly once.
    pub fn edit_file(
        &self,
        workspace_id: &str,
        path: &str,
        old_text: &str,
        new_text: &str,
        replace_all: bool,
    ) -> Result<EditResult, ToolError> {
        if old_text.is_empty() {
            return Err(ToolError::InvalidArguments);
        }
        let limits = self.snapshot_limits();
        let limit = limits.max_file_write_bytes as usize;
        if old_text.len() > limit || new_text.len() > limit {
            return Err(ToolError::TooLarge { limit });
        }
        if new_text.contains('\0') {
            return Err(ToolError::Binary);
        }
        let components = parse_relative(path, false)?;
        if sensitive_path(&components) {
            return Err(ToolError::Sensitive);
        }
        let root = self.pinned_root(workspace_id)?;
        let (parent, name) = split_parent(&components)?;
        let parent_fd = open_directory(root.0, parent)?;
        checked_existing_target(parent_fd.0, name)?.ok_or(ToolError::NotFound)?;
        let file_fd = open_file(parent_fd.0, name)?;
        let stat = fstat(file_fd.0).map_err(|_| ToolError::Io)?;
        let kind = SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT;
        if kind != SFlag::S_IFREG {
            return Err(ToolError::NotFile);
        }
        if stat.st_nlink > 1 {
            return Err(ToolError::HardLink);
        }
        if stat.st_size < 0 || stat.st_size as usize > limit {
            return Err(ToolError::TooLarge { limit });
        }
        let bytes = read_bounded(file_fd.0, limit)?;
        let text = text_from_bytes(&bytes)?;
        if sensitive_content(&bytes) {
            return Err(ToolError::Sensitive);
        }
        let matches = text.matches(old_text).count();
        if matches == 0 {
            return Err(ToolError::NoMatch);
        }
        if matches > 1 && !replace_all {
            return Err(ToolError::AmbiguousMatch);
        }
        let replaced_count = if replace_all { matches } else { 1 };
        let output_len = old_text
            .len()
            .checked_mul(replaced_count)
            .and_then(|removed| text.len().checked_sub(removed))
            .and_then(|remaining| {
                new_text
                    .len()
                    .checked_mul(replaced_count)
                    .and_then(|added| remaining.checked_add(added))
            })
            .ok_or(ToolError::TooLarge { limit })?;
        if output_len > limit {
            return Err(ToolError::TooLarge { limit });
        }
        let replaced = if replace_all {
            text.replace(old_text, new_text)
        } else {
            text.replacen(old_text, new_text, 1)
        };
        let result = replaced.as_bytes();
        if result.len() > limit {
            return Err(ToolError::TooLarge { limit });
        }
        if replaced.contains('\0') {
            return Err(ToolError::Binary);
        }
        if sensitive_content(result) {
            return Err(ToolError::Sensitive);
        }
        let mode = stat.st_mode & 0o777;
        atomic_replace(parent_fd.0, name, result, mode)?;
        Ok(EditResult {
            path: display_components(&components),
            bytes: result.len(),
            replacements: if replace_all { matches } else { 1 },
        })
    }

    /// Deletes one regular file without removing directories or workspace roots.
    ///
    /// Only single-link regular files with non-sensitive paths are accepted.
    pub fn delete_file(&self, workspace_id: &str, path: &str) -> Result<DeleteResult, ToolError> {
        let components = parse_relative(path, false)?;
        if sensitive_path(&components) {
            return Err(ToolError::Sensitive);
        }
        let root = self.pinned_root(workspace_id)?;
        let (parent, name) = split_parent(&components)?;
        let parent_fd = open_directory(root.0, parent)?;
        let stat = checked_existing_target(parent_fd.0, name)?.ok_or(ToolError::NotFound)?;
        unlinkat(Some(parent_fd.0), name, UnlinkatFlags::NoRemoveDir).map_err(|error| {
            if error == Errno::ENOENT {
                ToolError::NotFound
            } else {
                ToolError::Io
            }
        })?;
        let _ = fsync(parent_fd.0);
        Ok(DeleteResult {
            path: display_components(&components),
            bytes: usize::try_from(stat.st_size).unwrap_or_default(),
        })
    }
}

fn target_metadata(parent: RawFd, name: &str) -> Result<Option<FileStat>, ToolError> {
    match fstatat(Some(parent), name, AtFlags::AT_SYMLINK_NOFOLLOW) {
        Ok(stat) => Ok(Some(stat)),
        Err(Errno::ENOENT) => Ok(None),
        Err(_) => Err(ToolError::NotFound),
    }
}

fn checked_existing_target(parent: RawFd, name: &str) -> Result<Option<FileStat>, ToolError> {
    let Some(stat) = target_metadata(parent, name)? else {
        return Ok(None);
    };
    let kind = SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT;
    if kind != SFlag::S_IFREG {
        return Err(ToolError::NotFile);
    }
    if stat.st_nlink > 1 {
        return Err(ToolError::HardLink);
    }
    Ok(Some(stat))
}

struct TempCleanup {
    parent: RawFd,
    name: String,
    committed: bool,
}

impl Drop for TempCleanup {
    fn drop(&mut self) {
        if !self.committed {
            let _ = unlinkat(
                Some(self.parent),
                self.name.as_str(),
                UnlinkatFlags::NoRemoveDir,
            );
        }
    }
}

fn create_temp_file(parent: RawFd) -> Result<(String, Fd), ToolError> {
    for _ in 0..MAX_TEMP_ATTEMPTS {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let name = format!(".manacode-tmp-{}-{id}", std::process::id());
        let how = OpenHow::new()
            .flags(
                OFlag::O_WRONLY
                    | OFlag::O_CREAT
                    | OFlag::O_EXCL
                    | OFlag::O_NOFOLLOW
                    | OFlag::O_CLOEXEC,
            )
            .mode(Mode::from_bits_truncate(0o600))
            .resolve(
                ResolveFlag::RESOLVE_BENEATH
                    | ResolveFlag::RESOLVE_NO_SYMLINKS
                    | ResolveFlag::RESOLVE_NO_MAGICLINKS
                    | ResolveFlag::RESOLVE_NO_XDEV,
            );
        match openat2(parent, name.as_str(), how) {
            Ok(fd) => return Ok((name, Fd(fd))),
            Err(Errno::EEXIST) => continue,
            Err(_) => return Err(ToolError::Io),
        }
    }
    Err(ToolError::Io)
}

fn atomic_replace(
    parent: RawFd,
    target_name: &str,
    bytes: &[u8],
    mode: u32,
) -> Result<(), ToolError> {
    let (temp_name, temp_fd) = create_temp_file(parent)?;
    let mut cleanup = TempCleanup {
        parent,
        name: temp_name.clone(),
        committed: false,
    };
    // The create mode passed to openat2 is filtered by the process umask.
    // Restore owner-only permissions before reopening our own descriptor.
    fchmod(temp_fd.0, Mode::from_bits_truncate(0o600)).map_err(|_| ToolError::Io)?;
    // Reopen the exact file pinned by openat2 as a std File for bounded writes.
    // `/proc/self/fd/<n>` resolves our own descriptor, never user-supplied path text.
    let proc_path = format!("/proc/self/fd/{}", temp_fd.0);
    let mut file = OpenOptions::new()
        .write(true)
        .open(&proc_path)
        .map_err(|_| ToolError::Io)?;
    file.write_all(bytes).map_err(|_| ToolError::Io)?;
    file.set_permissions(std::fs::Permissions::from_mode(mode))
        .map_err(|_| ToolError::Io)?;
    file.sync_all().map_err(|_| ToolError::Io)?;
    drop(file);
    drop(temp_fd);
    renameat(Some(parent), temp_name.as_str(), Some(parent), target_name)
        .map_err(|_| ToolError::Io)?;
    cleanup.committed = true;
    let _ = fsync(parent);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{symlink, MetadataExt as _},
        path::{Path, PathBuf},
        sync::atomic::{AtomicU64, Ordering},
    };

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("manacode-mutate-{}-{id}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn fixture_with_limits(
        limits: manacode_core::ResourceLimits,
    ) -> (TempDir, WorkspaceRegistry, String) {
        let temp = TempDir::new();
        let root = temp.path().join("project");
        fs::create_dir_all(root.join("src/nested")).unwrap();
        fs::write(root.join("src/lib.rs"), "pub fn hello() {}\n").unwrap();
        fs::write(root.join("src/nested/old.txt"), "old text\n").unwrap();
        let registry = WorkspaceRegistry::with_limits(limits).unwrap();
        let id = registry.register(&root).unwrap().id;
        (temp, registry, id)
    }

    fn fixture() -> (TempDir, WorkspaceRegistry, String) {
        fixture_with_limits(manacode_core::ResourceLimits::default())
    }

    #[test]
    fn writes_creates_and_atomically_replaces_files_without_leaving_temp_files() {
        let (temp, registry, id) = fixture();
        let root = temp.path().join("project");
        let written = registry
            .write_file(&id, "src/new.txt", "new content\n")
            .unwrap();
        assert_eq!(written.path, "src/new.txt");
        assert_eq!(written.bytes, "new content\n".len());
        assert!(written.created);
        assert_eq!(
            fs::read_to_string(root.join("src/new.txt")).unwrap(),
            "new content\n"
        );
        let replaced = registry
            .write_file(&id, "src/new.txt", "replaced\n")
            .unwrap();
        assert!(!replaced.created);
        assert_eq!(
            fs::read_to_string(root.join("src/new.txt")).unwrap(),
            "replaced\n"
        );
        let leftover: Vec<_> = fs::read_dir(root.join("src"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".manacode-tmp-"))
            .collect();
        assert!(leftover.is_empty(), "temporary files leaked: {leftover:?}");
    }

    #[test]
    fn preserves_existing_permissions_on_replace() {
        use std::os::unix::fs::PermissionsExt as _;
        let (temp, registry, id) = fixture();
        let root = temp.path().join("project");
        let path = root.join("src/executable.sh");
        fs::write(&path, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o754)).unwrap();
        registry
            .write_file(&id, "src/executable.sh", "#!/bin/sh\necho hi\n")
            .unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o754
        );
    }

    #[test]
    fn edits_exact_text_and_supports_replace_all() {
        let (temp, registry, id) = fixture();
        let root = temp.path().join("project");
        let path = root.join("src/edit.txt");
        fs::write(&path, "alpha beta alpha\n").unwrap();
        assert!(matches!(
            registry.edit_file(&id, "src/edit.txt", "alpha", "gamma", false),
            Err(ToolError::AmbiguousMatch)
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), "alpha beta alpha\n");

        let all = registry
            .edit_file(&id, "src/edit.txt", "alpha", "gamma", true)
            .unwrap();
        assert_eq!(all.replacements, 2);
        assert_eq!(fs::read_to_string(&path).unwrap(), "gamma beta gamma\n");
        let single = registry
            .edit_file(&id, "src/edit.txt", "beta", "delta", false)
            .unwrap();
        assert_eq!(single.replacements, 1);
        assert_eq!(fs::read_to_string(&path).unwrap(), "gamma delta gamma\n");
    }

    #[test]
    fn rejects_edit_expansion_beyond_limit_without_modifying_file() {
        let limit = 4096usize;
        let (temp, registry, id) = fixture_with_limits(manacode_core::ResourceLimits {
            max_file_write_bytes: limit as u32,
            ..manacode_core::ResourceLimits::default()
        });
        let root = temp.path().join("project");
        let path = root.join("src/expand.txt");
        let original = "a".repeat(1000);
        fs::write(&path, &original).unwrap();

        assert!(matches!(
            registry.edit_file(&id, "src/expand.txt", "a", "xxxxx", true),
            Err(ToolError::TooLarge { limit: 4096 })
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), original);

        let oversized_new = "x".repeat(limit + 1);
        assert!(matches!(
            registry.edit_file(&id, "src/expand.txt", "a", &oversized_new, false),
            Err(ToolError::TooLarge { limit: 4096 })
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), original);

        assert!(matches!(
            registry.edit_file(&id, "src/expand.txt", "a", "bad\0value", false),
            Err(ToolError::Binary)
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn edit_rejects_missing_and_no_match_without_changing_files() {
        let (temp, registry, id) = fixture();
        let root = temp.path().join("project");
        let original = "unchanged\n";
        fs::write(root.join("src/lib.rs"), original).unwrap();
        assert!(matches!(
            registry.edit_file(&id, "src/lib.rs", "missing", "x", false),
            Err(ToolError::NoMatch)
        ));
        assert_eq!(
            fs::read_to_string(root.join("src/lib.rs")).unwrap(),
            original
        );
        assert!(matches!(
            registry.edit_file(&id, "src/missing.rs", "x", "y", false),
            Err(ToolError::NotFound)
        ));
        assert!(matches!(
            registry.edit_file(&id, "src/lib.rs", "", "y", false),
            Err(ToolError::InvalidArguments)
        ));
    }

    #[test]
    fn deletes_regular_files_and_never_directories_or_roots() {
        let (temp, registry, id) = fixture();
        let root = temp.path().join("project");
        let deleted = registry.delete_file(&id, "src/nested/old.txt").unwrap();
        assert_eq!(deleted.path, "src/nested/old.txt");
        assert_eq!(deleted.bytes, "old text\n".len());
        assert!(!root.join("src/nested/old.txt").exists());
        assert!(root.join("src/nested").is_dir());
        assert!(matches!(
            registry.delete_file(&id, "src/nested"),
            Err(ToolError::NotFile)
        ));
        assert!(root.join("src/nested").is_dir());
        for root_path in [".", "", "src/..", "/etc/passwd", "../outside"] {
            assert!(
                matches!(
                    registry.delete_file(&id, root_path),
                    Err(ToolError::InvalidPath)
                ),
                "root path {root_path:?} must be rejected"
            );
        }
        assert!(root.is_dir());
        let removed = registry.delete_file(&id, "src/lib.rs").unwrap();
        assert!(!root.join("src/lib.rs").exists());
        assert_eq!(removed.bytes, "pub fn hello() {}\n".len());
        assert!(matches!(
            registry.delete_file(&id, "src/lib.rs"),
            Err(ToolError::NotFound)
        ));
    }

    #[test]
    fn rejects_traversal_absolute_and_missing_parent_paths() {
        let (temp, registry, id) = fixture();
        let root = temp.path().join("project");
        let outside = temp.path().join("outside.txt");
        fs::write(&outside, "outside\n").unwrap();
        for operation in ["write", "edit", "delete"] {
            for path in [
                "../outside.txt",
                "/etc/passwd",
                "src/../../outside.txt",
                ".",
                "src/bad\0name",
            ] {
                let result: Result<(), ToolError> = match operation {
                    "write" => registry.write_file(&id, path, "owned").map(drop),
                    "edit" => registry
                        .edit_file(&id, path, "outside", "owned", false)
                        .map(drop),
                    _ => registry.delete_file(&id, path).map(drop),
                };
                assert!(
                    matches!(result, Err(ToolError::InvalidPath)),
                    "{operation} {path}: {result:?}"
                );
            }
        }
        assert_eq!(fs::read_to_string(&outside).unwrap(), "outside\n");
        assert!(matches!(
            registry.write_file(&id, "missing/new.txt", "x"),
            Err(ToolError::NotFound)
        ));
        assert!(!root.join("missing").exists());
    }

    #[test]
    fn rejects_symlink_and_hardlink_targets_and_directories() {
        let (temp, registry, id) = fixture();
        let root = temp.path().join("project");
        let outside = temp.path().join("outside.txt");
        fs::write(&outside, "outside\n").unwrap();
        symlink(&outside, root.join("src/link.txt")).unwrap();
        symlink(temp.path(), root.join("src/escape-dir")).unwrap();
        fs::hard_link(&outside, root.join("src/hard.txt")).unwrap();
        assert!(fs::hard_link(&outside, root.join("src/hard2.txt")).is_ok());

        for path in ["src/link.txt", "src/escape-dir/outside.txt"] {
            assert!(matches!(
                registry.write_file(&id, path, "owned"),
                Err(ToolError::NotFile) | Err(ToolError::NotFound)
            ));
            assert!(matches!(
                registry.edit_file(&id, path, "outside", "owned", false),
                Err(ToolError::NotFile) | Err(ToolError::NotFound)
            ));
            assert!(matches!(
                registry.delete_file(&id, path),
                Err(ToolError::NotFile) | Err(ToolError::NotFound)
            ));
        }
        assert_eq!(fs::read_to_string(&outside).unwrap(), "outside\n");
        assert!(fs::symlink_metadata(root.join("src/link.txt"))
            .unwrap()
            .file_type()
            .is_symlink());

        for hard in ["src/hard.txt", "src/hard2.txt"] {
            assert!(matches!(
                registry.write_file(&id, hard, "owned"),
                Err(ToolError::HardLink)
            ));
            assert!(matches!(
                registry.edit_file(&id, hard, "outside", "owned", false),
                Err(ToolError::HardLink)
            ));
            assert!(matches!(
                registry.delete_file(&id, hard),
                Err(ToolError::HardLink)
            ));
        }
        assert_eq!(fs::read_to_string(&outside).unwrap(), "outside\n");
        assert_eq!(
            fs::read_to_string(root.join("src/hard.txt")).unwrap(),
            "outside\n"
        );
        assert!(matches!(
            registry.write_file(&id, "src", "x"),
            Err(ToolError::NotFile)
        ));
        assert!(root.join("src").is_dir());
    }

    #[test]
    fn blocks_sensitive_mutation_paths_and_content_without_leaking_values() {
        let (temp, registry, id) = fixture();
        let root = temp.path().join("project");
        let secret_value = "private-value-12345";
        let secret_file = format!("API_TOKEN={secret_value}\n");
        for path in [".env", ".env.local", ".ssh/id_rsa", ".aws/credentials"] {
            let error = registry.write_file(&id, path, "x").unwrap_err();
            assert!(matches!(error, ToolError::Sensitive), "{path}: {error}");
            assert!(!error.to_string().contains(secret_value));
        }
        let error = registry
            .write_file(&id, "src/leak.txt", &secret_file)
            .unwrap_err();
        assert!(matches!(error, ToolError::Sensitive));
        assert!(!error.to_string().contains(secret_value));
        assert!(!root.join("src/leak.txt").exists());

        fs::write(root.join("src/secret.txt"), &secret_file).unwrap();
        let error = registry
            .edit_file(&id, "src/secret.txt", "private-value", "changed", false)
            .unwrap_err();
        assert!(matches!(error, ToolError::Sensitive));
        assert!(!error.to_string().contains(secret_value));
        assert_eq!(
            fs::read_to_string(root.join("src/secret.txt")).unwrap(),
            secret_file
        );
        fs::write(root.join("src/settings.txt"), "TOKEN=placeholder\n").unwrap();
        let error = registry
            .edit_file(&id, "src/settings.txt", "placeholder", secret_value, false)
            .unwrap_err();
        assert!(matches!(error, ToolError::Sensitive));
        assert!(!error.to_string().contains(secret_value));
        assert_eq!(
            fs::read_to_string(root.join("src/settings.txt")).unwrap(),
            "TOKEN=placeholder\n"
        );
        assert!(matches!(
            registry.write_file(&id, ".env", "x"),
            Err(ToolError::Sensitive)
        ));
        assert!(matches!(
            registry.delete_file(&id, ".env"),
            Err(ToolError::Sensitive)
        ));
    }

    #[test]
    fn enforces_write_size_boundaries_and_cleans_up_failed_atomic_replace() {
        let limit = 4096usize;
        let (temp, registry, id) = fixture_with_limits(manacode_core::ResourceLimits {
            max_file_write_bytes: limit as u32,
            ..manacode_core::ResourceLimits::default()
        });
        let root = temp.path().join("project");
        let exact = "x".repeat(limit);
        let written = registry.write_file(&id, "src/exact.txt", &exact).unwrap();
        assert_eq!(written.bytes, limit);
        let oversized = "x".repeat(limit + 1);
        assert!(matches!(
            registry.write_file(&id, "src/exact.txt", &oversized),
            Err(ToolError::TooLarge { limit: 4096 })
        ));
        assert_eq!(
            fs::read_to_string(root.join("src/exact.txt")).unwrap(),
            exact
        );
        assert!(matches!(
            registry.edit_file(&id, "src/exact.txt", &exact, &format!("{exact}yy"), false),
            Err(ToolError::TooLarge { limit: 4096 })
        ));
        assert_eq!(
            fs::read_to_string(root.join("src/exact.txt")).unwrap(),
            exact
        );

        let parent_fd =
            open_directory(registry.pinned_root(&id).unwrap().0, &["src".to_owned()]).unwrap();
        let direct_error = atomic_replace(parent_fd.0, "nested", b"x", 0o600);
        assert!(matches!(direct_error, Err(ToolError::Io)));
        assert!(root.join("src/nested").is_dir());
        assert_eq!(
            fs::read_to_string(root.join("src/nested/old.txt")).unwrap(),
            "old text\n"
        );
        let parent_leftover: Vec<_> = fs::read_dir(root.join("src"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".manacode-tmp-"))
            .collect();
        assert!(parent_leftover.is_empty());
    }

    #[test]
    fn preserves_existing_file_mode_from_opened_inode() {
        let (temp, registry, id) = fixture();
        let root = temp.path().join("project");
        let path = root.join("src/lib.rs");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        let before = fs::metadata(&path).unwrap();
        registry
            .edit_file(&id, "src/lib.rs", "hello", "world", false)
            .unwrap();
        let after = fs::metadata(&path).unwrap();
        assert_eq!(after.permissions().mode() & 0o777, 0o640);
        assert_eq!(fs::read_to_string(&path).unwrap(), "pub fn world() {}\n");
        assert_ne!(before.ino(), after.ino());
    }
}
