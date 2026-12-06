pub mod catalog {
    use serde_json::Value;

    pub fn catalog_summary() -> Vec<Value> {
        Vec::new()
    }

    pub fn picker_keys() -> &'static [&'static str] {
        &[]
    }

    pub fn default_catalog_id() -> Option<&'static str> {
        None
    }

    pub fn catalog_model_for_provider(_key: &str, _provider: &str) -> Option<&'static str> {
        None
    }
}

pub mod coordinator {
    use std::{future::Future, pin::Pin, sync::Arc};

    use gobby_core::{embedding_generation::SwitchJournal, postgres_pool::Pool};
    use gobby_runtime::secrets::SecretStore;

    #[derive(Debug, Eq, PartialEq)]
    pub struct SwitchOperationStatus {
        pub run_id: Option<String>,
        pub status: String,
        pub message: String,
    }

    #[derive(Debug, Eq, PartialEq)]
    pub enum CoordinatorError {
        Unavailable,
        Active(String),
    }

    #[derive(Clone)]
    pub struct SwitchControl;

    impl SwitchControl {
        pub fn mark_flipping_started(&self) {}

        pub async fn abort_requested(&self) {
            std::future::pending::<()>().await;
        }
    }

    pub type SwitchRun<'a> = Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>>;

    pub trait SwitchRunner: Send + Sync {
        fn run(&self, journal: SwitchJournal, control: SwitchControl) -> SwitchRun<'_>;
    }

    pub struct EmbeddingSwitchCoordinator {
        _runner: Arc<dyn SwitchRunner>,
    }

    impl EmbeddingSwitchCoordinator {
        pub fn new(
            _pool: Arc<Pool>,
            _secrets: Arc<SecretStore>,
            runner: Arc<dyn SwitchRunner>,
        ) -> Self {
            Self { _runner: runner }
        }

        pub async fn start(
            &self,
            _journal: SwitchJournal,
        ) -> Result<SwitchOperationStatus, CoordinatorError> {
            Err(CoordinatorError::Unavailable)
        }

        pub async fn resume(&self) -> Result<SwitchOperationStatus, CoordinatorError> {
            Err(CoordinatorError::Unavailable)
        }

        pub async fn abort(&self) -> Result<SwitchOperationStatus, CoordinatorError> {
            Err(CoordinatorError::Unavailable)
        }

        pub async fn status(&self) -> Result<SwitchOperationStatus, CoordinatorError> {
            Err(CoordinatorError::Unavailable)
        }
    }
}
