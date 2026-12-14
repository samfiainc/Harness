use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use crate::{CompletionRequest, ProviderError, ProviderStream};

#[async_trait]
pub trait ModelProvider: Send + Sync + 'static {
    fn id(&self) -> &str;

    async fn complete(
        &self,
        request: CompletionRequest,
        cancellation: CancellationToken,
    ) -> Result<ProviderStream, ProviderError>;
}
