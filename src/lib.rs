//! Zed extension that starts the `alembic-lsp` language server for Python files.
//! The server only does anything for Alembic migrations (files with module-level
//! `revision` and `down_revision`).
//!
//! Where the server comes from, in order:
//! 1. `lsp.alembic-lsp.binary.path` in Zed's settings,
//! 2. an `alembic-lsp` already on your PATH,
//! 3. the latest GitHub release, downloaded once and reused.

use std::fs;

use zed_extension_api::{self as zed, LanguageServerId, Result, settings::LspSettings};

const SERVER: &str = "alembic-lsp";
const REPO: &str = "aharshit123456/alembic-lsp";

struct AlembicExtension {
    cached_binary: Option<String>,
}

impl AlembicExtension {
    fn binary_path(&mut self, id: &LanguageServerId, worktree: &zed::Worktree) -> Result<String> {
        if let Some(path) = LspSettings::for_worktree(SERVER, worktree)
            .ok()
            .and_then(|s| s.binary)
            .and_then(|b| b.path)
        {
            return Ok(path);
        }
        if let Some(path) = worktree.which(SERVER) {
            return Ok(path);
        }
        if let Some(path) = &self.cached_binary
            && fs::metadata(path).is_ok_and(|m| m.is_file())
        {
            return Ok(path.clone());
        }

        zed::set_language_server_installation_status(id, &zed::LanguageServerInstallationStatus::CheckingForUpdate);
        let release = zed::latest_github_release(
            REPO,
            zed::GithubReleaseOptions { require_assets: true, pre_release: false },
        )?;
        let (os, arch) = zed::current_platform();
        let arch = match arch {
            zed::Architecture::Aarch64 => "aarch64",
            zed::Architecture::X8664 => "x86_64",
            zed::Architecture::X86 => return Err("32-bit x86 isn't supported".into()),
        };
        let (target, file_type, exe) = match os {
            zed::Os::Mac => ("apple-darwin.tar.gz", zed::DownloadedFileType::GzipTar, SERVER.to_string()),
            zed::Os::Linux => ("unknown-linux-gnu.tar.gz", zed::DownloadedFileType::GzipTar, SERVER.to_string()),
            zed::Os::Windows => ("pc-windows-msvc.zip", zed::DownloadedFileType::Zip, format!("{SERVER}.exe")),
        };
        let asset_name = format!("{SERVER}-{arch}-{target}");
        let asset = release
            .assets
            .iter()
            .find(|a| a.name == asset_name)
            .ok_or_else(|| format!("release {} has no {asset_name}", release.version))?;

        let version_dir = format!("{SERVER}-{}", release.version);
        let binary = format!("{version_dir}/{exe}");
        if !fs::metadata(&binary).is_ok_and(|m| m.is_file()) {
            zed::set_language_server_installation_status(id, &zed::LanguageServerInstallationStatus::Downloading);
            zed::download_file(&asset.download_url, &version_dir, file_type)
                .map_err(|e| format!("failed to download {asset_name}: {e}"))?;
            zed::make_file_executable(&binary)?;
            // Remove older downloaded versions.
            for entry in fs::read_dir(".").map_err(|e| e.to_string())?.flatten() {
                if entry.file_name().to_str() != Some(&version_dir) {
                    fs::remove_dir_all(entry.path()).ok();
                }
            }
        }
        self.cached_binary = Some(binary.clone());
        Ok(binary)
    }
}

impl zed::Extension for AlembicExtension {
    fn new() -> Self {
        AlembicExtension { cached_binary: None }
    }

    fn language_server_command(&mut self, id: &LanguageServerId, worktree: &zed::Worktree) -> Result<zed::Command> {
        let binary = LspSettings::for_worktree(SERVER, worktree).ok().and_then(|s| s.binary);
        Ok(zed::Command {
            command: self.binary_path(id, worktree)?,
            args: binary.as_ref().and_then(|b| b.arguments.clone()).unwrap_or_default(),
            env: binary.and_then(|b| b.env).map(|e| e.into_iter().collect()).unwrap_or_default(),
        })
    }
}

zed::register_extension!(AlembicExtension);
