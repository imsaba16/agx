use anyhow::{Context, Result};
use std::collections::VecDeque;
use std::io::Read;
use std::path::{Path, PathBuf};

use super::db::{CodexDb, CodexThread};
use super::paths::CodexPaths;
use crate::models::BundleManifest;
use crate::remapper::PathRemapper;

#[derive(Debug, Clone)]
pub struct CodexRestoreOptions {
    pub bundle_path: PathBuf,
    pub target_workspace: Option<PathBuf>,
    pub overwrite: bool,
    pub dry_run: bool,
    pub open_app: bool,
}

#[derive(Debug, Clone)]
pub struct CodexRestoreReport {
    pub thread_id: String,
    pub title: String,
    pub rollout_path: PathBuf,
    pub is_antigravity_conversion: bool,
    pub target_workspace: PathBuf,
    pub tokens_used: i64,
}

pub struct CodexRestorer;

impl CodexRestorer {
    pub fn restore_bundle(
        codex_paths: &CodexPaths,
        options: &CodexRestoreOptions,
    ) -> Result<CodexRestoreReport> {
        if !options.bundle_path.exists() {
            anyhow::bail!("Bundle file not found at {:?}", options.bundle_path);
        }

        let target_ws = options
            .target_workspace
            .clone()
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

        let mut archive = crate::bundler::open_archive(&options.bundle_path)?;

        let mut manifest_content: Option<String> = None;
        let mut codex_thread_content: Option<String> = None;
        let mut rollout_content: Option<String> = None;
        let mut task_content: Option<String> = None;
        let mut plan_content: Option<String> = None;
        let mut transcript_lines = VecDeque::with_capacity(15);

        for entry_res in archive.entries()? {
            let mut entry = entry_res?;
            let path_buf = entry.path()?.to_path_buf();
            let path_str = path_buf.to_string_lossy().replace('\\', "/");

            if path_str == "manifest.json" {
                let mut s = String::new();
                entry.read_to_string(&mut s)?;
                manifest_content = Some(s);
            } else if path_str == "codex_thread.json" {
                let mut s = String::new();
                entry.read_to_string(&mut s)?;
                codex_thread_content = Some(s);
            } else if path_str == "rollout.jsonl" {
                let mut s = String::new();
                entry.read_to_string(&mut s)?;
                rollout_content = Some(s);
            } else if path_str.ends_with("task.md") {
                let mut s = String::new();
                entry.read_to_string(&mut s)?;
                task_content = Some(s);
            } else if path_str.ends_with("plan.md") || path_str.ends_with("implementation_plan.md")
            {
                if plan_content.is_none() {
                    let mut s = String::new();
                    entry.read_to_string(&mut s)?;
                    plan_content = Some(s);
                }
            } else if path_str.ends_with("transcript.jsonl") {
                use std::io::{BufRead, BufReader};
                for line in BufReader::new(entry).lines() {
                    let l = line?;
                    if transcript_lines.len() == 15 {
                        transcript_lines.pop_front();
                    }
                    transcript_lines.push_back(l);
                }
            }
        }

        let manifest_str = manifest_content.context("Archive missing manifest.json")?;
        let manifest: BundleManifest = serde_json::from_str(&manifest_str)
            .context("Failed to deserialize manifest.json from bundle")?;

        let db_path = codex_paths.state_db().context("Codex state database not found")?;
        let db = CodexDb::new(&db_path);

        let now = chrono::Utc::now();
        let year = now.format("%Y").to_string();
        let month = now.format("%m").to_string();
        let day = now.format("%d").to_string();
        let ts_str = now.format("%Y-%m-%dT%H-%M-%S").to_string();

        let is_native_codex = codex_thread_content.is_some() || rollout_content.is_some();

        let report = if is_native_codex {
            // Case 1: Native Codex Bundle
            let mut thread: CodexThread = if let Some(t_str) = codex_thread_content {
                serde_json::from_str(&t_str)
                    .context("Failed to parse codex_thread.json from bundle")?
            } else {
                let c = &manifest.conversation;
                CodexThread {
                    id: c.conversation_id.clone(),
                    rollout_path: String::new(),
                    created_at: now.timestamp(),
                    updated_at: now.timestamp(),
                    source: "bundle_import".to_string(),
                    model_provider: "openai".to_string(),
                    cwd: target_ws.to_string_lossy().to_string(),
                    title: c.title.clone(),
                    preview: c.preview.clone(),
                    tokens_used: 1000,
                    archived: false,
                    git_sha: None,
                    git_branch: None,
                    model: Some(c.agent_name.clone()),
                    reasoning_effort: Some("medium".to_string()),
                    first_user_message: c.title.clone(),
                }
            };

            let original_id = thread.id.clone();
            let mut final_id = original_id.clone();

            // Collision check
            if db.get_thread(&original_id)?.is_some() && !options.overwrite {
                final_id = uuid::Uuid::new_v4().to_string();
                thread.title = format!("{} (Restored)", thread.title);
            }
            thread.id = final_id.clone();

            // Remap paths in rollout and thread
            let mut rollout_text = rollout_content.unwrap_or_default();
            rollout_text = PathRemapper::remap_import(&rollout_text, &target_ws);
            thread.cwd = PathRemapper::remap_import(&thread.cwd, &target_ws);

            // If the thread ID was changed (e.g. safe-fork on collision), remap the session ID in the rollout JSONL
            if final_id != original_id {
                rollout_text = rollout_text.replace(&original_id, &final_id);
            }

            let rollout_filename = format!("rollout-{}-{}.jsonl", ts_str, final_id);
            let target_rollout_path = codex_paths
                .sessions_dir()
                .join(&year)
                .join(&month)
                .join(&day)
                .join(rollout_filename);

            thread.rollout_path = target_rollout_path.to_string_lossy().to_string();
            thread.updated_at = now.timestamp();

            if !options.dry_run {
                if let Some(parent) = target_rollout_path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(&target_rollout_path, rollout_text)?;
                db.upsert_thread(&thread)?;
                update_session_index(&codex_paths.session_index_file(), &final_id, &thread.title)?;
            }

            CodexRestoreReport {
                thread_id: final_id,
                title: thread.title,
                rollout_path: target_rollout_path,
                is_antigravity_conversion: false,
                target_workspace: target_ws,
                tokens_used: thread.tokens_used,
            }
        } else {
            // Case 2: Antigravity Session converted into native Codex session
            let original_id = manifest.conversation.conversation_id.clone();
            let mut final_id = original_id.clone();

            if db.get_thread(&original_id)?.is_some() && !options.overwrite {
                final_id = uuid::Uuid::new_v4().to_string();
            }

            let title = manifest.conversation.title.clone();
            let preview = manifest.conversation.preview.clone();

            // Build synthesized prompt from Antigravity session
            let mut prompt_sections = Vec::new();
            prompt_sections.push(format!(
                "# Context Handoff from Archived Antigravity Session `{}`: {}\n",
                original_id, title
            ));
            prompt_sections.push(format!("Workspace root: `{}`\n", target_ws.display()));

            if let Some(task) = task_content {
                prompt_sections.push("## Current Task & Objectives\n".to_string());
                prompt_sections.push(PathRemapper::remap_import(&task, &target_ws));
                prompt_sections.push("\n".to_string());
            }

            if let Some(plan) = plan_content {
                prompt_sections.push("## Active Implementation Plan\n".to_string());
                prompt_sections.push(PathRemapper::remap_import(&plan, &target_ws));
                prompt_sections.push("\n".to_string());
            }

            if !transcript_lines.is_empty() {
                let mut recent_context = Vec::new();
                for l in &transcript_lines {
                    if let Ok(val) = serde_json::from_str::<serde_json::Value>(l) {
                        let step_type = val.get("type").and_then(|t| t.as_str()).unwrap_or("");
                        let content_txt = val.get("content").and_then(|c| c.as_str()).unwrap_or("");
                        if !content_txt.is_empty()
                            && (step_type == "USER_INPUT" || step_type == "PLANNER_RESPONSE")
                        {
                            let remapped = PathRemapper::remap_import(content_txt, &target_ws);
                            recent_context.push(format!(
                                "- [{}] {}",
                                step_type,
                                remapped.chars().take(200).collect::<String>()
                            ));
                        }
                    }
                }
                if !recent_context.is_empty() {
                    prompt_sections.push("## Recent Context Turns\n".to_string());
                    prompt_sections.push(recent_context.join("\n"));
                    prompt_sections.push("\n".to_string());
                }
            }

            prompt_sections.push(
                "\nPlease inspect the current repository state and continue implementing the plan from where Antigravity left off.".to_string(),
            );

            let full_prompt = prompt_sections.join("\n");

            let rollout_filename = format!("rollout-{}-{}.jsonl", ts_str, final_id);
            let target_rollout_path = codex_paths
                .sessions_dir()
                .join(&year)
                .join(&month)
                .join(&day)
                .join(rollout_filename);

            // Synthesize minimal valid Codex rollout JSONL lines
            let turn_id = format!("turn_{}", final_id);
            let msg_user_id = format!("msg_u_{}", final_id);
            let msg_assistant_id = format!("msg_a_{}", final_id);

            let line0 = serde_json::json!({
                "timestamp": now.to_rfc3339(),
                "ordinal": 0,
                "type": "session_meta",
                "payload": {
                    "session_id": final_id,
                    "id": final_id,
                    "timestamp": now.to_rfc3339(),
                    "cwd": target_ws.to_string_lossy(),
                    "originator": "agx-import",
                    "cli_version": "0.163.0",
                    "source": "antigravity_bundle",
                    "model_provider": "openai",
                    "model": "gpt-6-luna",
                    "title": title
                }
            });

            let line1 = serde_json::json!({
                "timestamp": now.to_rfc3339(),
                "ordinal": 1,
                "type": "event_msg",
                "payload": {
                    "type": "thread_settings_applied",
                    "thread_id": final_id,
                    "thread_settings": {
                        "model": "gpt-6-luna",
                        "model_provider_id": "openai",
                        "approval_policy": "on-request",
                        "cwd": target_ws.to_string_lossy(),
                        "reasoning_effort": "medium"
                    }
                }
            });

            let line2 = serde_json::json!({
                "timestamp": now.to_rfc3339(),
                "ordinal": 2,
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "id": msg_user_id,
                    "role": "user",
                    "content": [{"type": "input_text", "text": full_prompt}],
                    "internal_chat_message_metadata_passthrough": {
                        "turn_id": turn_id,
                        "create_time": now.timestamp() as f64
                    }
                }
            });

            let line3 = serde_json::json!({
                "timestamp": now.to_rfc3339(),
                "ordinal": 3,
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "id": msg_assistant_id,
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "Restored Antigravity session context and active implementation plan into Codex. Ready to proceed."}],
                    "internal_chat_message_metadata_passthrough": {
                        "turn_id": turn_id,
                        "create_time": (now.timestamp() + 1) as f64
                    }
                }
            });

            let synthesized_rollout = format!(
                "{}\n{}\n{}\n{}\n",
                serde_json::to_string(&line0)?,
                serde_json::to_string(&line1)?,
                serde_json::to_string(&line2)?,
                serde_json::to_string(&line3)?
            );

            let new_thread = CodexThread {
                id: final_id.clone(),
                rollout_path: target_rollout_path.to_string_lossy().to_string(),
                created_at: now.timestamp(),
                updated_at: now.timestamp(),
                source: "antigravity".to_string(),
                model_provider: "openai".to_string(),
                cwd: target_ws.to_string_lossy().to_string(),
                title: title.clone(),
                preview: preview.clone(),
                tokens_used: 1500,
                archived: false,
                git_sha: None,
                git_branch: None,
                model: Some("gpt-6-luna".to_string()),
                reasoning_effort: Some("medium".to_string()),
                first_user_message: title.clone(),
            };

            if !options.dry_run {
                if let Some(parent) = target_rollout_path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(&target_rollout_path, synthesized_rollout)?;
                db.upsert_thread(&new_thread)?;
                update_session_index(&codex_paths.session_index_file(), &final_id, &title)?;
            }

            CodexRestoreReport {
                thread_id: final_id,
                title,
                rollout_path: target_rollout_path,
                is_antigravity_conversion: true,
                target_workspace: target_ws,
                tokens_used: 1500,
            }
        };

        if !options.dry_run && options.open_app {
            if cfg!(target_os = "macos") {
                let _ = std::process::Command::new("open")
                    .arg("-a")
                    .arg("ChatGPT")
                    .spawn();
            }
        }

        Ok(report)
    }
}

fn update_session_index(index_path: &Path, id: &str, title: &str) -> Result<()> {
    let now = chrono::Utc::now().to_rfc3339();
    let new_entry = serde_json::json!({
        "id": id,
        "thread_name": title,
        "updated_at": now
    });
    let new_line = serde_json::to_string(&new_entry)?;

    let mut lines = Vec::new();
    if index_path.exists() {
        if let Ok(content) = std::fs::read_to_string(index_path) {
            for line in content.lines() {
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(line) {
                    if val.get("id").and_then(|v| v.as_str()) == Some(id) {
                        continue;
                    }
                }
                lines.push(line.to_string());
            }
        }
    }

    lines.push(new_line);

    if let Some(parent) = index_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(index_path, lines.join("\n") + "\n")?;
    Ok(())
}
