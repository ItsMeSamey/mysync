use std::path::PathBuf;

/// A new generation is required whenever the account or Provider runtime changes.
/// Feature shutdown completes before the shell retires that Provider runtime.
#[derive(Clone, Debug)]
pub struct Context {
    pub account_id: String,
    pub generation: u64,
    pub endpoint: centeral_sdk::Endpoint,
    pub config_dir: PathBuf,
}

impl PartialEq for Context {
    fn eq(&self, other: &Self) -> bool {
        self.account_id == other.account_id
            && self.generation == other.generation
            && self.endpoint.port == other.endpoint.port
            && self.endpoint.token == other.endpoint.token
            && self.config_dir == other.config_dir
    }
}

impl Eq for Context {}
