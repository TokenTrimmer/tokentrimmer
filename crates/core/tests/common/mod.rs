//! Shared by the integration tests.

use std::sync::Arc;

use async_trait::async_trait;
use tt_auth::{CredentialError, ProviderCredentialStore};
use tt_shared::context::{ProviderCredentials, SecretString};
use uuid::Uuid;

/// A store in which every org has a key for every provider. A gateway that takes
/// TokenTrimmer keys needs one, because it never sends such a key to a provider.
pub fn provider_keys() -> Arc<dyn ProviderCredentialStore> {
    Arc::new(EveryProvider)
}

struct EveryProvider;

#[async_trait]
impl ProviderCredentialStore for EveryProvider {
    async fn is_configured(&self, _: Uuid, _: &str) -> Result<bool, CredentialError> {
        Ok(true)
    }

    async fn get(&self, _: Uuid, _: &str) -> Result<Option<ProviderCredentials>, CredentialError> {
        Ok(Some(ProviderCredentials {
            api_key: SecretString::new("provider-key".to_string()),
            base_url: None,
            extra_headers: Vec::new(),
        }))
    }
}
