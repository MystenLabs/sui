pub mod sui_logger;

// Add detailed logging for bridge operations
pub fn log_bridge_event(event: &str, details: &str) {
    sui_logger::info!("Bridge event: {} - {}", event, details);
}