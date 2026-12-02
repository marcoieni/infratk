use crate::command::cd_cmd;

pub fn login_to_legacy_aws_account() {
    cd_cmd::login_and_export_profile("legacy");
}
