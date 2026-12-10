use backend::services::auth_service::validate_password_strength;

/// The environment variable an operator sets to choose the seed password.
pub const SEED_PASSWORD_ENV_VAR: &str = "SEED_ADMIN_PASSWORD";

/// The password every seed user holds in the current run.
///
/// The seeder is a development tool: it refuses to run at all in a
/// production-like environment. `SEED_ADMIN_PASSWORD` is required and must
/// satisfy the same strength policy the runtime enforces on registration.
pub fn resolve_seed_admin_password(
    configured: Option<&str>,
    is_production_like: bool,
) -> Result<String, String> {
    if is_production_like {
        return Err(
            "the seeder is a development tool: refuse to seed a production-like \
             environment"
                .to_string(),
        );
    }

    let password = configured
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("{SEED_PASSWORD_ENV_VAR} is required"))?;

    validate_password_strength(password, "en")
        .map(|()| password.to_string())
        .map_err(|error| format!("the {SEED_PASSWORD_ENV_VAR} value is rejected: {error}"))
}

/// How the seeder learns the environment it is running in.
///
/// The guard must work before `AppConfig` can be built: loading the whole
/// config would demand every production secret before refusing to run, which
/// tells an operator nothing about the mistake. Only `ENVIRONMENT` is read.
pub fn seed_environment_is_production_like() -> bool {
    let configured = std::env::var("ENVIRONMENT").unwrap_or_default();
    let normalized = configured.trim().to_ascii_lowercase();

    !matches!(normalized.as_str(), "development" | "test")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_every_password_in_a_production_like_environment() {
        assert!(resolve_seed_admin_password(None, true).is_err());
        assert!(resolve_seed_admin_password(Some("Str0ng-P@ssw0rd!"), true).is_err());
    }

    #[test]
    fn uses_the_configured_password_when_it_satisfies_the_policy() {
        let resolved = resolve_seed_admin_password(Some("Str0ng-P@ssw0rd!"), false);
        assert_eq!(resolved.unwrap(), "Str0ng-P@ssw0rd!");
    }

    #[test]
    fn rejects_unset_admin_password_without_public_fallback() {
        let error = resolve_seed_admin_password(None, false).unwrap_err();
        assert!(
            error.contains(SEED_PASSWORD_ENV_VAR),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn rejects_a_blank_value() {
        let error = resolve_seed_admin_password(Some("   "), false).unwrap_err();
        assert!(
            error.contains(SEED_PASSWORD_ENV_VAR),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn rejects_a_configured_password_that_fails_the_policy() {
        let error = resolve_seed_admin_password(Some("short"), false).unwrap_err();
        assert!(error.contains("rejected"), "unexpected error: {error}");
    }
}
