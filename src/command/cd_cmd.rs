use std::fmt::Write as _;

use camino::{Utf8Component, Utf8Path, Utf8PathBuf};
use inquire::Select;

use crate::{
    aws,
    dir::{self, current_dir_is_simpleinfra},
    graph,
};

pub fn cd() {
    assert!(current_dir_is_simpleinfra());
    let modules = graph::get_all_modules(&dir::current_dir());
    let module = select_module(modules);
    login_and_export_profile(module_account(&module));
    println!("cd {}", shell_quote(module.as_str()));
}

/// Log into `account` with SSO and print shell commands to use its profile.
pub fn login_and_export_profile(account: &str) {
    aws::sso_login_quiet(account);
    print!("{}", export_profile_script(account));
}

/// Shell commands that make the shell use the SSO profile of `account`,
/// unsetting the static credentials that would take precedence over it.
fn export_profile_script(account: &str) -> String {
    let mut script = String::new();
    for key in aws::STATIC_CREDENTIALS_ENV_VARS {
        writeln!(script, "unset {key}").unwrap();
    }
    let profile = aws::sso_profile(account);
    writeln!(script, "export AWS_PROFILE={}", shell_quote(&profile)).unwrap();
    script
}

fn select_module(modules: Vec<Utf8PathBuf>) -> Utf8PathBuf {
    Select::new("Select a module:", modules)
        .prompt()
        .unwrap_or_else(|e| panic!("failed to select module: {e:?}"))
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// The AWS account that `module` belongs to.
fn module_account(module: &Utf8Path) -> &str {
    let mut components = module.components();
    match components.next() {
        Some(Utf8Component::Normal("terraform")) => "legacy",
        Some(Utf8Component::Normal("terragrunt")) => {
            let accounts = components.next();
            assert_eq!(
                accounts,
                Some(Utf8Component::Normal("accounts")),
                "invalid terragrunt module: {module}"
            );
            components
                .next()
                .expect("missing account in terragrunt path")
                .as_str()
        }
        _ => panic!("module is not under terraform/ or terragrunt/accounts/: {module}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_profile_script_unsets_static_credentials_and_exports_the_profile() {
        // The shell may still hold static credentials from the legacy account's
        // old login, and they would take precedence over `AWS_PROFILE`.
        assert_eq!(
            export_profile_script("legacy"),
            "\
unset AWS_ACCESS_KEY_ID
unset AWS_SECRET_ACCESS_KEY
unset AWS_SESSION_TOKEN
export AWS_PROFILE='legacy'
"
        );
    }

    #[test]
    fn export_profile_script_of_root_account_exports_rust_root() {
        // The root account's directory is `root`, but its SSO profile isn't.
        assert_eq!(
            export_profile_script("root"),
            "\
unset AWS_ACCESS_KEY_ID
unset AWS_SECRET_ACCESS_KEY
unset AWS_SESSION_TOKEN
export AWS_PROFILE='rust-root'
"
        );
    }

    #[test]
    fn shell_quote_escapes_single_quotes() {
        assert_eq!(shell_quote("abc'def"), "'abc'\\''def'");
    }

    #[test]
    fn module_account_uses_legacy_for_terraform() {
        assert_eq!(module_account(Utf8Path::new("terraform/foo/bar")), "legacy");
    }

    #[test]
    fn module_account_uses_account_directory_for_terragrunt() {
        assert_eq!(
            module_account(Utf8Path::new("terragrunt/accounts/legacy/prod")),
            "legacy"
        );
        assert_eq!(
            module_account(Utf8Path::new("terragrunt/accounts/prod-eastus/app")),
            "prod-eastus"
        );
    }
}
