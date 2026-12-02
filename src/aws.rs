use crate::cmd::Cmd;

/// Environment variables with static credentials, like the ones that logging
/// into the legacy account exported before it supported SSO. They take
/// precedence over `AWS_PROFILE`, so they must be unset for it to take effect.
pub const STATIC_CREDENTIALS_ENV_VARS: [&str; 3] = [
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
];

fn sso_login_cmd(account_dir: &str) -> Cmd {
    let profile = sso_profile(account_dir);
    Cmd::new("aws", ["sso", "login", "--profile", &profile])
}

fn sso_logout_cmd() -> Cmd {
    Cmd::new("aws", ["sso", "logout"])
}

pub fn sso_login(account_dir: &str) {
    let output = sso_login_cmd(account_dir).run();
    assert!(output.status().success());
}

/// Reuse valid cached SSO credentials, opening the browser login only when the
/// selected profile can no longer call AWS.
pub fn ensure_sso_login(account_dir: &str) {
    let profile = sso_profile(account_dir);
    let output = Cmd::new("aws", ["sts", "get-caller-identity", "--profile", &profile])
        .hide_command()
        .hide_stdout()
        .hide_stderr()
        .run();

    if !output.status().success() {
        sso_login(account_dir);
    }
}

pub fn sso_login_quiet(account_dir: &str) {
    let mut cmd = sso_login_cmd(account_dir);
    cmd.hide_command().hide_stdout();
    let output = cmd.run();
    assert!(output.status().success());
}

pub fn sso_logout() {
    let output = sso_logout_cmd().run();
    assert!(output.status().success());
}

pub fn sso_profile(account_dir: &str) -> String {
    let account = match account_dir {
        "root" => "rust-root",
        account_dir => account_dir,
    };
    account.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sso_profile_is_named_like_the_account() {
        assert_eq!(sso_profile("bors-prod"), "bors-prod");
        assert_eq!(sso_profile("legacy"), "legacy");
    }

    #[test]
    fn sso_profile_of_root_account_is_rust_root() {
        assert_eq!(sso_profile("root"), "rust-root");
    }
}
