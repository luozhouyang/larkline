//! Display-language resolution for one scope.
//!
//! The effective locale is deliberately resolved at request/render boundaries
//! rather than inside individual text helpers. Scope settings are held in an
//! in-memory repository, so resolving once per boundary always sees the latest
//! `/lang` or profile setting while avoiding repeated reads during a render.

use std::sync::Arc;

use larkline_contract::ports::repositories::ScopeSettingsRepository;
use larkline_i18n::{DisplayLocale, Localizer};

/// Where the effective locale came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocaleSource {
    /// The scope has an explicit `/lang` override.
    Scope,
    /// Falling back to the live profile default.
    Profile,
}

/// Resolved localizer plus the context used by the language inspector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocaleResolution {
    pub localizer: Localizer,
    pub profile_default: Localizer,
    pub source: LocaleSource,
}

/// Resolves the latest effective display language for a scope.
#[derive(Clone)]
pub struct LocaleService {
    scope_settings: Arc<dyn ScopeSettingsRepository>,
}

impl LocaleService {
    pub fn new(scope_settings: Arc<dyn ScopeSettingsRepository>) -> Self {
        Self { scope_settings }
    }

    /// Resolve the effective locale for `scope`.
    ///
    /// Scope override wins over the profile default; repository failures fall
    /// back to the profile default instead of blocking the user's run.
    pub async fn resolve(&self, scope: &str, profile_default: DisplayLocale) -> LocaleResolution {
        let profile_default = Localizer::new(profile_default);
        match self.scope_settings.get(scope).await {
            Ok(Some(settings)) => match settings.display_locale {
                Some(locale) => LocaleResolution {
                    localizer: Localizer::new(locale),
                    profile_default,
                    source: LocaleSource::Scope,
                },
                None => LocaleResolution {
                    localizer: profile_default,
                    profile_default,
                    source: LocaleSource::Profile,
                },
            },
            Ok(None) => LocaleResolution {
                localizer: profile_default,
                profile_default,
                source: LocaleSource::Profile,
            },
            Err(error) => {
                tracing::warn!(%error, scope, "cannot load display locale; using profile default");
                LocaleResolution {
                    localizer: profile_default,
                    profile_default,
                    source: LocaleSource::Profile,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use larkline_contract::model::scope_settings::ScopeSettings;
    use larkline_contract::ports::repositories::RepositoryError;

    struct MemoryScopeSettings(std::sync::Mutex<Option<ScopeSettings>>);

    #[async_trait::async_trait]
    impl ScopeSettingsRepository for MemoryScopeSettings {
        async fn get(&self, _scope: &str) -> Result<Option<ScopeSettings>, RepositoryError> {
            Ok(self.0.lock().unwrap().clone())
        }

        async fn entries(
            &self,
        ) -> Result<std::collections::BTreeMap<String, ScopeSettings>, RepositoryError> {
            Ok(Default::default())
        }

        async fn set(&self, _scope: &str, settings: ScopeSettings) -> Result<(), RepositoryError> {
            *self.0.lock().unwrap() = Some(settings);
            Ok(())
        }

        async fn remove(&self, _scope: &str) -> Result<bool, RepositoryError> {
            Ok(self.0.lock().unwrap().take().is_some())
        }

        async fn save(&self) -> Result<(), RepositoryError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn scope_override_is_resolved_latest_then_falls_back_to_profile() {
        let store = Arc::new(MemoryScopeSettings(std::sync::Mutex::new(None)));
        let service = LocaleService::new(store.clone());

        let initial = service.resolve("oc_1", DisplayLocale::Zh).await;
        assert_eq!(initial.source, LocaleSource::Profile);
        assert_eq!(initial.localizer, Localizer::zh());

        store
            .set(
                "oc_1",
                ScopeSettings {
                    display_locale: Some(DisplayLocale::En),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let switched = service.resolve("oc_1", DisplayLocale::Zh).await;
        assert_eq!(switched.source, LocaleSource::Scope);
        assert_eq!(switched.localizer, Localizer::en());

        store.set("oc_1", ScopeSettings::default()).await.unwrap();
        let reset = service.resolve("oc_1", DisplayLocale::En).await;
        assert_eq!(reset.source, LocaleSource::Profile);
        assert_eq!(reset.localizer, Localizer::en());
    }
}
