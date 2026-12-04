mod claude;
mod error;
mod github;
mod notes;
mod projects;
mod shell;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    linux_webview_env();

    tauri::Builder::default()
        .plugin(tauri_plugin_window_state::Builder::new().build())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_store::Builder::default().build())
        .manage(github::GitHub::default())
        .manage(claude::ClaudeState::default())
        .invoke_handler(tauri::generate_handler![
            github::auth_status,
            github::forget_token,
            github::inbox,
            github::recent_repos,
            github::owners,
            github::pr_detail,
            github::pr_files,
            github::file_diff,
            github::file_content,
            github::viewed_states,
            github::set_viewed,
            github::review_comment,
            github::review_reply,
            github::review_edit_comment,
            github::review_delete_comment,
            github::review_save_body,
            github::review_submit,
            github::review_discard,
            github::thread_resolve,
            github::runs,
            github::run_jobs,
            github::job_log,
            github::run_action,
            projects::projects_list,
            projects::project_load,
            projects::project_apply,
            projects::issue_detail,
            projects::repo_meta,
            projects::issue_update,
            projects::issue_set_type,
            projects::issue_labels,
            projects::issue_assignees,
            projects::issue_comment,
            projects::issue_create,
            notes::note_load,
            notes::note_save,
            notes::notes_location,
            notes::notes_set_location,
            claude::claude_locate,
            claude::claude_review,
            claude::claude_cancel,
        ])
        .run(tauri::generate_context!())
        .expect("error while running GHBuddy");
}

/// WebKitGTK's DMA-BUF renderer shows a blank window on many X11 setups
/// (NVIDIA drivers, VMs, remote X). Turn it off unless the user chose otherwise.
fn linux_webview_env() {
    #[cfg(target_os = "linux")]
    if std::env::var_os("WEBKIT_DISABLE_DMABUF_RENDERER").is_none() {
        // SAFETY: called first thing in `run`, before any other thread starts.
        unsafe { std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1") };
    }
}
