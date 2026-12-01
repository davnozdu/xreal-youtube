//! From Stream Tube src/downloads.rs (only what the api module uses).
pub const YTDLP_IOS: &str = "youtube:player_client=ios,android;formats=missing_pot";

/// Whether a failed yt-dlp run is worth retrying through the iOS client.
pub fn retry_with_ios(err: &str) -> bool {
    let e = err.to_lowercase();
    !e.contains("cancelled") && (e.contains("not available") || e.contains("unavailable") || e.contains("requested format") || e.contains("reloaded"))
}
