use anyhow::{Context, Result};
use flate2::write::GzEncoder;
use flate2::Compression;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use tar::{Builder, Header};

use super::db::CodexThread;
use super::paths::CodexPaths;
use crate::models::BundleManifest;
use crate::sanitizer::SecretSanitizer;

#[derive(Debug, Clone)]
pub struct CodexExportOptions {
    pub thread_id: Option<String>,
    pub project: bool,
    pub all: bool,
    pub output_path: Option<PathBuf>,
    pub sanitize: bool,
    pub workspace_root: Option<PathBuf>,
}

fn whoami() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "unknown".to_string())
}

fn compute_sha256(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    format!("{:x}", hasher.finalize())
}

pub struct CodexExporter;

impl CodexExporter {
    pub fn locate_rollout_file(codex_paths: &CodexPaths, thread: &CodexThread) -> Result<PathBuf> {
        let direct_path = PathBuf::from(&thread.rollout_path);
        if direct_path.is_file() {
            return Ok(direct_path);
        }

        // Try searching inside codex_paths.sessions_dir()
        let sessions_dir = codex_paths.sessions_dir();
        if sessions_dir.is_dir() {
            let id_prefix = if thread.id.len() >= 8 {
                &thread.id[..8]
            } else {
                &thread.id
            };
            for entry in walkdir::WalkDir::new(&sessions_dir)
                .into_iter()
                .filter_map(|e| e.ok())
            {
                if entry.file_type().is_file() {
                    let name = entry.file_name().to_string_lossy();
                    if name.contains(&thread.id) || name.contains(id_prefix) {
                        return Ok(entry.path().to_path_buf());
                    }
                }
            }
        }

        anyhow::bail!(
            "Could not locate rollout file for thread '{}' (tried {:?})",
            thread.id,
            direct_path
        )
    }

    pub fn export_thread(
        codex_paths: &CodexPaths,
        thread: &CodexThread,
        options: &CodexExportOptions,
    ) -> Result<(PathBuf, BundleManifest)> {
        let rollout_file_path = Self::locate_rollout_file(codex_paths, thread)?;
        let raw_rollout_bytes = std::fs::read(&rollout_file_path).with_context(|| {
            format!("Failed to read rollout file at {:?}", rollout_file_path)
        })?;

        let mut rollout_text = String::from_utf8_lossy(&raw_rollout_bytes).to_string();

        // 1. Remap workspace paths if workspace_root is provided
        if let Some(ref ws_root) = options.workspace_root {
            let ws_root_str = ws_root.to_string_lossy().replace('\\', "/");
            rollout_text = rollout_text.replace(&ws_root_str, "{{WORKSPACE_ROOT}}");
        }

        // 2. Sanitize if requested
        if options.sanitize {
            let sanitizer = SecretSanitizer::new();
            rollout_text = sanitizer.sanitize(&rollout_text);
        }

        let rollout_bytes = rollout_text.into_bytes();

        // 3. Serialize thread metadata
        let mut thread_meta = thread.clone();
        if let Some(ref ws_root) = options.workspace_root {
            let ws_root_str = ws_root.to_string_lossy().replace('\\', "/");
            thread_meta.cwd = thread_meta.cwd.replace(&ws_root_str, "{{WORKSPACE_ROOT}}");
        }
        let thread_json = serde_json::to_vec_pretty(&thread_meta)?;

        // 4. Build manifest
        let mut conv_summary = thread.to_conversation_summary(&codex_paths.base_dir);
        if let Some(ref ws_root) = options.workspace_root {
            let ws_root_str = ws_root.to_string_lossy().replace('\\', "/");
            conv_summary.workspace_uris = conv_summary
                .workspace_uris
                .replace(&ws_root_str, "{{WORKSPACE_ROOT}}");
            conv_summary.project_id = conv_summary
                .project_id
                .replace(&ws_root_str, "{{WORKSPACE_ROOT}}");
        }

        let mut checksums = HashMap::new();
        checksums.insert("codex_thread.json".to_string(), compute_sha256(&thread_json));
        checksums.insert("rollout.jsonl".to_string(), compute_sha256(&rollout_bytes));

        let manifest = BundleManifest {
            version: "1.0".to_string(),
            created_at: chrono::Utc::now().to_rfc3339(),
            source_os: std::env::consts::OS.to_string(),
            source_username: whoami(),
            conversation: conv_summary,
            sanitized: options.sanitize,
            compact: false,
            original_workspace_paths: vec![thread.cwd.clone()],
            artifacts_count: 1,
            ignored_count: 0,
            has_db: true,
            checksums,
        };

        let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;

        // 5. Determine output file
        let output_path = if let Some(ref out) = options.output_path {
            out.clone()
        } else {
            let prefix = if thread.id.len() >= 8 {
                &thread.id[..8]
            } else {
                &thread.id
            };
            PathBuf::from(format!("codex_export_{}.agbundle", prefix))
        };

        if let Some(parent) = output_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }

        let file = File::create(&output_path).with_context(|| {
            format!("Failed to create export bundle file at {:?}", output_path)
        })?;
        let enc = GzEncoder::new(file, Compression::default());
        let mut builder = Builder::new(enc);

        // Helper to append byte buffer
        let mut append_bytes = |name: &str, data: &[u8]| -> Result<()> {
            let mut header = Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, name, data)
                .with_context(|| format!("Failed to append {} to tar archive", name))?;
            Ok(())
        };

        append_bytes("manifest.json", &manifest_bytes)?;
        append_bytes("codex_thread.json", &thread_json)?;
        append_bytes("rollout.jsonl", &rollout_bytes)?;

        let mut enc = builder.into_inner()?;
        enc.flush()?;
        enc.finish()?;

        Ok((output_path, manifest))
    }
}
