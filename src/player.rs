//! Stand-ins for Stream Tube's player modules (the desktop player is not part of this
//! service; the glasses play the stream themselves).
pub mod proxy {
    use std::sync::Arc;
    pub(crate) fn remember_vod_playlist(_url: &str, _text: Arc<str>) {}
    pub fn local_url(url: &str, _len: Option<u64>, _mime: &str) -> String {
        url.to_string()
    }
    /// the desktop picks an agent per IP family; the service uses the default one
    #[allow(dead_code)]
    pub fn agent(_url: &str) -> ureq::Agent {
        ureq::Agent::new_with_defaults()
    }
}
pub mod shorts_preload {
    pub fn remember_master<A: ?Sized, B: ?Sized, C: ?Sized>(_video: &A, _master: &B, _text: &C) {}
}
