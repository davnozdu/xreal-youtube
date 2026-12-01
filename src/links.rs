//! From Stream Tube src/links.rs (only what the api module uses; Linux part).
pub(crate) fn process_alive(pid: u32) -> bool {
    std::path::Path::new(&format!("/proc/{pid}")).exists() || !std::path::Path::new("/proc/self").exists()
}

/// The service runs alone in its container.
pub(crate) fn other_instance_running() -> bool {
    false
}
