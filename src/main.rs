mod args;
mod aws;
mod clipboard;
mod cmd;
mod cmd_runner;
mod command;
mod config;
mod dir;
mod git;
mod graph;
mod grouped_dirs;
mod log;
mod pretty_format;
mod provider;
mod select;

use std::process::ExitCode;

use args::CliArgs;
use clap::Parser as _;

const LOCKFILE: &str = ".terraform.lock.hcl";

#[tokio::main]
async fn main() -> ExitCode {
    log::init(true);
    let args = CliArgs::parse();
    match args.command {
        args::Command::Apply => return command::apply::apply(),
        args::Command::Plan(args) => command::plan::plan(&args),
        args::Command::Upgrade(args) => command::upgrade::upgrade(&args),
        args::Command::PlanPr(args) => command::plan_pr::plan_pr(&args),
        args::Command::UpgradeProvider => {
            command::upgrade_provider::upgrade_provider().await;
        }
        args::Command::Config => command::config_cmd::create_default_config(),
        args::Command::LegacyLogin => command::legacy_login::login_to_legacy_aws_account(),
        args::Command::Cd => command::cd_cmd::cd(),
        args::Command::Graph(args) => command::graph_cmd::print_graph(args).await,
    }
    ExitCode::SUCCESS
}
