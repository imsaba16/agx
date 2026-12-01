use agx::codex::{
    CodexDb, CodexExportOptions, CodexExporter, CodexPaths, CodexRestoreOptions, CodexRestorer,
    CodexThread,
};
use anyhow::Result;
use rusqlite::Connection;
use std::fs;
use std::path::Path;

fn setup_mock_codex_home(base_dir: &Path) -> Result<PathBuf> {
    fs::create_dir_all(base_dir.join("sessions"))?;
    fs::create_dir_all(base_dir.join("skills"))?;

    let db_path = base_dir.join("state_5.sqlite");
    let conn = Connection::open(&db_path)?;
    conn.execute_batch(
        "CREATE TABLE threads (
            id TEXT PRIMARY KEY,
            rollout_path TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            source TEXT NOT NULL,
            model_provider TEXT NOT NULL,
            cwd TEXT NOT NULL,
            title TEXT NOT NULL,
            sandbox_policy TEXT NOT NULL,
            approval_mode TEXT NOT NULL,
            tokens_used INTEGER NOT NULL DEFAULT 0,
            has_user_event INTEGER NOT NULL DEFAULT 0,
            archived INTEGER NOT NULL DEFAULT 0,
            archived_at INTEGER,
            git_sha TEXT,
            git_branch TEXT,
            git_origin_url TEXT,
            cli_version TEXT NOT NULL DEFAULT '',
            first_user_message TEXT NOT NULL DEFAULT '',
            agent_nickname TEXT,
            agent_role TEXT,
            memory_mode TEXT NOT NULL DEFAULT 'enabled',
            model TEXT,
            reasoning_effort TEXT,
            agent_path TEXT,
            created_at_ms INTEGER,
            updated_at_ms INTEGER,
            thread_source TEXT,
            preview TEXT NOT NULL DEFAULT '',
            recency_at INTEGER NOT NULL DEFAULT 0,
            recency_at_ms INTEGER NOT NULL DEFAULT 0,
            history_mode TEXT NOT NULL DEFAULT 'legacy',
            name TEXT,
            is_pinned INTEGER NOT NULL DEFAULT 0
        );"
    )?;

    Ok(db_path)
}

use std::path::PathBuf;

#[test]
fn test_codex_export_and_restore_native() -> Result<()> {
    let source_dir = tempfile::tempdir()?;
    let target_dir = tempfile::tempdir()?;

    let _src_db = setup_mock_codex_home(source_dir.path())?;
    let _dst_db = setup_mock_codex_home(target_dir.path())?;

    let src_paths = CodexPaths {
        base_dir: source_dir.path().to_path_buf(),
    };
    let dst_paths = CodexPaths {
        base_dir: target_dir.path().to_path_buf(),
    };

    // 1. Create a dummy rollout file
    let rollout_dir = source_dir.path().join("sessions").join("2026").join("10").join("21");
    fs::create_dir_all(&rollout_dir)?;
    let rollout_file = rollout_dir.join("rollout-test-001.jsonl");
    let rollout_sample = r#"{"timestamp":"2026-10-21T12:00:00Z","ordinal":0,"type":"session_meta","payload":{"id":"01test-thread-uuid-1234","cwd":"/Users/dummy/myproject"}}
{"timestamp":"2026-10-21T12:00:01Z","ordinal":1,"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Implement feature X"}]}}
"#;
    fs::write(&rollout_file, rollout_sample)?;

    let thread = CodexThread {
        id: "01test-thread-uuid-1234".to_string(),
        rollout_path: rollout_file.to_string_lossy().to_string(),
        created_at: 1792500000,
        updated_at: 1792501000,
        source: "cli".to_string(),
        model_provider: "openai".to_string(),
        cwd: "/Users/dummy/myproject".to_string(),
        title: "Implement feature X".to_string(),
        preview: "Implement feature X".to_string(),
        tokens_used: 4200,
        archived: false,
        git_sha: None,
        git_branch: None,
        model: Some("gpt-6-luna".to_string()),
        reasoning_effort: Some("medium".to_string()),
        first_user_message: "Implement feature X".to_string(),
    };

    let src_db = CodexDb::new(&src_paths.state_db().unwrap());
    src_db.upsert_thread(&thread)?;

    // 2. Export thread to bundle
    let bundle_file = source_dir.path().join("thread_backup.agbundle");
    let export_opts = CodexExportOptions {
        thread_id: Some(thread.id.clone()),
        project: false,
        all: false,
        output_path: Some(bundle_file.clone()),
        sanitize: true,
        workspace_root: Some(PathBuf::from("/Users/dummy/myproject")),
    };

    let (exported_path, manifest) = CodexExporter::export_thread(&src_paths, &thread, &export_opts)?;
    assert_eq!(exported_path, bundle_file);
    assert!(exported_path.is_file());
    assert_eq!(manifest.conversation.title, "Implement feature X");

    // Verify inspect_bundle recognizes it
    let inspected = agx::bundler::Bundler::inspect_bundle(&bundle_file)?;
    assert_eq!(inspected.conversation.conversation_id, "01test-thread-uuid-1234");

    // 3. Restore bundle into target Codex installation
    let restore_target_workspace = PathBuf::from("/Users/otheruser/target_project");
    let restore_opts = CodexRestoreOptions {
        bundle_path: bundle_file,
        target_workspace: Some(restore_target_workspace.clone()),
        overwrite: false,
        dry_run: false,
        open_app: false,
    };

    let report = CodexRestorer::restore_bundle(&dst_paths, &restore_opts)?;
    assert_eq!(report.thread_id, "01test-thread-uuid-1234");
    assert!(!report.is_antigravity_conversion);
    assert_eq!(report.target_workspace, restore_target_workspace);
    assert!(report.rollout_path.is_file());

    // Verify content of restored rollout file has path remapped
    let restored_rollout_content = fs::read_to_string(&report.rollout_path)?;
    assert!(restored_rollout_content.contains("/Users/otheruser/target_project"));
    assert!(!restored_rollout_content.contains("/Users/dummy/myproject"));

    // Verify database record in target Codex DB
    let dst_db = CodexDb::new(&dst_paths.state_db().unwrap());
    let loaded_thread = dst_db.get_thread("01test-thread-uuid-1234")?.expect("Thread must exist");
    assert_eq!(loaded_thread.title, "Implement feature X");
    assert_eq!(loaded_thread.cwd, "/Users/otheruser/target_project");

    // Verify session_index.jsonl was updated
    let index_file = dst_paths.session_index_file();
    assert!(index_file.is_file());
    let index_content = fs::read_to_string(index_file)?;
    assert!(index_content.contains("01test-thread-uuid-1234"));

    Ok(())
}

#[test]
fn test_antigravity_bundle_restore_into_codex() -> Result<()> {
    use agx::config::AntigravityPaths;
    use agx::models::{ConversationSummary, ExportOptions};

    let ag_temp = tempfile::tempdir()?;
    let cdx_temp = tempfile::tempdir()?;

    let _cdx_db = setup_mock_codex_home(cdx_temp.path())?;
    let cdx_paths = CodexPaths {
        base_dir: cdx_temp.path().to_path_buf(),
    };

    let ag_paths = AntigravityPaths {
        base_dir: ag_temp.path().to_path_buf(),
    };

    let conv_id = "ag-session-uuid-9999";
    let brain_dir = ag_paths.conversation_brain(conv_id);
    fs::create_dir_all(&brain_dir)?;

    fs::write(
        brain_dir.join("plan.md"),
        "# Plan: Migrate to Multi-Agent Engine\n1. Add codex export\n2. Add codex restore",
    )?;
    fs::write(
        brain_dir.join("task.md"),
        "Task: Implement native Codex restore capabilities",
    )?;

    let summary = ConversationSummary {
        conversation_id: conv_id.to_string(),
        title: "Migrate to Multi-Agent Engine".to_string(),
        preview: "1. Add codex export".to_string(),
        step_count: 5,
        last_modified_time: "2026-10-21T12:00:00Z".to_string(),
        workspace_uris: "[\"file:///Users/dummy/myproject\"]".to_string(),
        status: "IDLE".to_string(),
        source: "antigravity".to_string(),
        project_id: "/Users/dummy/myproject".to_string(),
        agent_name: "gemini-2.5-pro".to_string(),
        parent_conversation_id: String::new(),
        nesting_depth: 0,
        battle_id: String::new(),
        winning_conversation_id: String::new(),
        not_fully_idle: false,
        killed: false,
        last_user_input_time: "2026-10-21T12:00:00Z".to_string(),
        last_user_input_step_index: 0,
        app_data_dir: ag_paths.base_dir.to_string_lossy().to_string(),
        raw_summary: None,
        group_id: String::new(),
    };

    let bundle_file = ag_temp.path().join("ag_export.agbundle");
    let export_opts = ExportOptions {
        conversation_id: conv_id.to_string(),
        output_path: bundle_file.clone(),
        sanitize: false,
        compact: false,
        workspace_root: Some(PathBuf::from("/Users/dummy/myproject")),
        custom_ignore_file: None,
    };

    agx::bundler::Bundler::export_bundle(&ag_paths, summary, &export_opts)?;

    // Now restore Antigravity bundle into Codex
    let target_ws = PathBuf::from("/Users/target/workspace");
    let restore_opts = CodexRestoreOptions {
        bundle_path: bundle_file,
        target_workspace: Some(target_ws.clone()),
        overwrite: false,
        dry_run: false,
        open_app: false,
    };

    let report = CodexRestorer::restore_bundle(&cdx_paths, &restore_opts)?;
    assert_eq!(report.thread_id, conv_id);
    assert!(report.is_antigravity_conversion);
    assert_eq!(report.target_workspace, target_ws);
    assert!(report.rollout_path.is_file());

    let rollout_text = fs::read_to_string(&report.rollout_path)?;
    assert!(rollout_text.contains("Migrate to Multi-Agent Engine"));
    assert!(rollout_text.contains("1. Add codex export"));
    assert!(rollout_text.contains("2. Add codex restore"));

    let cdx_db = CodexDb::new(&cdx_paths.state_db().unwrap());
    let thread = cdx_db.get_thread(conv_id)?.expect("Converted thread must exist in Codex DB");
    assert_eq!(thread.title, "Migrate to Multi-Agent Engine");
    assert_eq!(thread.cwd, "/Users/target/workspace");
    assert_eq!(thread.source, "antigravity");

    let index_content = fs::read_to_string(cdx_paths.session_index_file())?;
    assert!(index_content.contains(conv_id));

    Ok(())
}
