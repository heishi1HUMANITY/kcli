use crate::code_intel;
use crate::config::CompiledConfig;
use crate::store::Store;

/// Placeholder module for Issue #4 (rebase-safe Git & ticket indexer).
pub fn is_ready(cfg: &CompiledConfig, store: &Store) -> bool {
    code_intel::is_ready(cfg, store)
}
