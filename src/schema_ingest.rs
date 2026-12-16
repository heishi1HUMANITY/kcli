use crate::code_intel;
use crate::config::CompiledConfig;
use crate::store::Store;

/// Placeholder module for Issue #5 (RDB schema & SQL DDL adapter).
pub fn is_ready(cfg: &CompiledConfig, store: &Store) -> bool {
    code_intel::is_ready(cfg, store)
}
