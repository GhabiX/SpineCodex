//! Invocation-specific features stay in the embedded server.

use super::focus_palette::PtyCodex;
use super::focus_palette::write_test_config;
use anyhow::Result;
use anyhow::ensure;
use pretty_assertions::assert_eq;

#[test]
fn explicit_features_do_not_connect_to_an_implicit_daemon() -> Result<()> {
    for enabled in [false, true] {
        let cwd = codex_utils_cargo_bin::repo_root()?;
        let home = tempfile::tempdir()?;
        write_test_config(home.path(), &cwd)?;
        let socket = codex_app_server_client::app_server_control_socket_path(home.path())?;
        std::fs::create_dir_all(socket.parent().unwrap())?;
        let listener = std::os::unix::net::UnixListener::bind(socket.as_path())?;
        listener.set_nonblocking(true)?;
        let flag = format!("features.api_key_model_discovery={enabled}");
        let mut terminal = PtyCodex::start(&cwd, home, &["-c", &flag])?;
        terminal.wait_for_startup()?;
        terminal.write_input(b"/status")?;
        terminal.wait_for_screen("show current session configuration")?;
        terminal.read_output(std::time::Duration::from_millis(200))?;
        terminal.write_input(b"\r")?;
        terminal.wait_for_screen("Model:")?;
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_preset_is_scoped_to_the_initial_thread() -> Result<()> {
    let workspace = tempfile::tempdir()?;
    let cwd = workspace.path().canonicalize()?;
    for (args, shared) in [
        (&["--approve-for-me"][..], true),
        (
            &[
                "-s",
                "read-only",
                "-a",
                "never",
                "fork",
                "--last",
                "--all",
                "--not-so-yolo",
            ][..],
            true,
        ),
        (
            &["--approve-for-me", "-c", "approval_policy='never'"][..],
            false,
        ),
    ] {
        let home = tempfile::tempdir_in("/tmp")?;
        super::focus_palette::write_test_config_with_bundled_models(home.path(), &cwd)?;
        let path = home.path().join("config.toml");
        let config = std::fs::read_to_string(&path)?;
        std::fs::write(
            path,
            format!(
                "sandbox_mode = 'read-only'\napproval_policy = 'never'\ntui.status_line = ['permissions', 'approval-mode', 'thread-id']\n{config}\n[projects.'/']\ntrust_level = 'trusted'\n"
            ),
        )?;
        app_test_support::create_fake_rollout(
            home.path(),
            "2025-01-02T10-00-00",
            "2025-01-02T10:00:00Z",
            "Fork source",
            Some("openai"),
            /*git_info*/ None,
        )?;
        let (mut daemon, _) = super::unix_daemon::start(home.path(), &[]).await?;
        let mut terminal = PtyCodex::start_cli(&cwd, home, args)?;
        // The trailing separator appears once the initial thread is attached.
        terminal.wait_for_screen("Approve for me ·")?;
        terminal.write_input(b"\x1b[200~/status\x1b[201~\r")?;
        terminal.wait_for_screen("Session status")?;
        // A PTY read can end mid-row. Wait for the row after Server or Permissions.
        terminal.wait_for_screen("Model:")?;
        let status = terminal.screen_contents();
        ensure!(
            status.contains("Local background server") == shared,
            "{args:?}: {status}"
        );
        // Ctrl+L moves one tab without an Escape prefix that could dismiss the panel.
        terminal.write_input(b"\x0c")?;
        terminal.wait_for_screen("Agents.md:")?;
        let status = terminal.screen_contents();
        // Managed network access and additional writable roots can change the label.
        ensure!(
            status
                .lines()
                .any(|line| line.contains("Permissions:")
                    && line.to_lowercase().contains("workspace")),
            "{args:?}: {status}"
        );
        terminal.write_input(b"\x1b")?;
        terminal.wait_for_screen("· Approve for me")?;
        terminal.write_input(b"\x1b[200~/new\x1b[201~\r")?;
        terminal.wait_for_screen("Read Only · never")?;
        drop(terminal);
        daemon.kill().await?;
    }
    Ok(())
}
