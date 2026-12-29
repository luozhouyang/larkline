use std::time::Duration;

use crate::config::{ProfileConfig, SecretInput, TenantBrand};

pub(crate) const COMMAND_TIMEOUT: Duration = Duration::from_secs(10 * 60);
pub(crate) const OUTPUT_LIMIT: usize = 6000;
pub(crate) const DIFF_LIMIT: usize = 5000;

pub(crate) fn truncate_output(value: &str, limit: usize) -> (String, bool) {
    let mut chars = value.chars();
    let collected: String = chars.by_ref().take(limit).collect();
    (collected, chars.next().is_some())
}

pub fn secret_status(profile: &ProfileConfig) -> &'static str {
    let Some(app) = profile.app() else {
        return "app secret: missing";
    };
    if !app.secret.is_set() {
        return "app secret: missing";
    }
    match &app.secret {
        SecretInput::Plain(_) => "app secret: configured (plaintext)",
        SecretInput::Reference(_) => "app secret: configured (keystore reference)",
    }
}
pub fn tenant_label(tenant: TenantBrand) -> &'static str {
    match tenant {
        TenantBrand::Feishu => "feishu",
        TenantBrand::Lark => "lark",
    }
}
