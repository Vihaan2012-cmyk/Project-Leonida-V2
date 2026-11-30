/// Leonida's own heap, apart from the process heap the title's C runtime uses.
#[cfg(windows)]
#[global_allocator]
static ALLOCATOR: shims::heap::PrivateHeap = shims::heap::PrivateHeap;

mod cli;
mod cmd_assets;
mod cmd_census;
mod cmd_check;
mod cmd_config;
mod cmd_content;
mod cmd_exe;
mod cmd_mods;
mod cmd_package;
mod cmd_pipelines;
mod cmd_report;
mod cmd_run;
mod cmd_shaders;
mod cmd_systems;
mod cmd_triage;
mod cmd_verify;
mod game;
mod game_env;
mod pipeline_work;
mod runtime;
mod triage_signature;

use std::process::ExitCode;

use anyhow::anyhow;
use clap::Parser;

use cli::{Cli, Command, ContentCommand, ShadersCommand};

/// Where the NVIDIA driver keeps its own shader cache for this program, unless `__GL_SHADER_DISK_CACHE_PATH`
/// already names a place: beside the pipeline cache in `Output` rather than under the user's profile on the
/// system drive, which twenty parallel builds kept busy.
#[allow(unsafe_code)]
fn place_driver_cache() {
    const VARIABLE: &str = "__GL_SHADER_DISK_CACHE_PATH";
    if std::env::var_os(VARIABLE).is_some() {
        return;
    }
    let Ok(here) = std::env::current_dir() else {
        return;
    };
    let folder = here.join("Output").join("driver-cache");
    if std::fs::create_dir_all(&folder).is_ok() {
        // SAFETY: set before any other thread starts; nothing reads the environment concurrently.
        unsafe { std::env::set_var(VARIABLE, &folder) };
    }
}

fn main() -> ExitCode {
    place_driver_cache();
    let cli = Cli::parse();
    let result = match &cli.command {
        None | Some(Command::Ui) => leonida_ui::run()
            .map(|()| ExitCode::SUCCESS)
            .map_err(|error| anyhow!("could not open the window: {error}")),
        Some(Command::Shaders(shaders)) => match &shaders.command {
            ShadersCommand::Scan(args) => cmd_shaders::scan_command(args),
            ShadersCommand::Disasm(args) => cmd_shaders::disasm_command(args),
            ShadersCommand::Report(args) => cmd_shaders::report_command(args),
            ShadersCommand::Census(args) => cmd_census::census_command(args),
            ShadersCommand::Verify(args) => cmd_verify::verify_command(args),
            ShadersCommand::Translate(args) => cmd_verify::translate_command(args),
        },
        Some(Command::Exe(exe)) => cmd_exe::exe_command(exe),
        Some(Command::Check(args)) => cmd_check::check_command(args),
        Some(Command::Config(args)) => cmd_config::config_command(args),
        Some(Command::Run(args)) => cmd_run::run_command(args),
        Some(Command::Triage(args)) => cmd_package::triage_command(args),
        Some(Command::Report(args)) => cmd_report::report_command(args),
        Some(Command::Systems(systems)) => cmd_systems::systems_command(systems),
        Some(Command::Pipelines(args)) => cmd_pipelines::pipelines_command(args),
        Some(Command::Content(content)) => match &content.command {
            ContentCommand::Scan(args) => cmd_content::scan_command(args),
        },
        Some(Command::Mods(args)) => cmd_mods::mods_command(args),
        Some(Command::Assets(assets)) => cmd_assets::assets_command(assets),
    };
    result.unwrap_or_else(|error| {
        eprintln!("error: {error:#}");
        ExitCode::from(2)
    })
}
