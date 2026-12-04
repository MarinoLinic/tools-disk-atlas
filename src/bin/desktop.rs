#![cfg_attr(windows, windows_subsystem = "windows")]

fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            rfd::MessageDialog::new()
                .set_title("Disk Atlas")
                .set_level(rfd::MessageLevel::Error)
                .set_description(format!("{error:#}"))
                .show();
            std::process::ExitCode::FAILURE
        }
    }
}

fn run() -> anyhow::Result<()> {
    use anyhow::Context;
    use disk_atlas::{desktop, workspace::Workspace};
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let workspace = Workspace::local()?;
    let Some(command) = args.first() else {
        return desktop::open_workbench(workspace, false, false);
    };
    #[cfg(windows)]
    if disk_atlas::history_windows::dispatch(
        command,
        &args[1..],
        &workspace,
        Some(&std::env::current_exe()?),
    )? {
        return Ok(());
    }
    match command.to_str() {
        Some("--history") if args.len() == 1 => desktop::open_workbench(workspace, false, true),
        Some("--review") => {
            let root = match &args[1..] {
                [] => workspace,
                [flag, path] if flag == "--review-data" => {
                    Workspace::new(std::path::PathBuf::from(path))?
                }
                _ => anyhow::bail!("Use --review --review-data DIRECTORY"),
            };
            desktop::open_workbench(root, true, false)
        }
        _ => Err(anyhow::anyhow!("Unsupported Disk Atlas desktop argument"))
            .context("Open Disk Atlas"),
    }
}
