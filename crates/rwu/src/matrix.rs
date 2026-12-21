use crate::config::MatrixConfig;

/// Whether Matrix answers two device queries in a row for `slot`.
pub async fn is_ready(_config: &MatrixConfig, _slot: &str) -> bool {
    todo!()
}
