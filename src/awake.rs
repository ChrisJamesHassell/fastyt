//! mpv makes the sound, so macOS treats a hidden fast.yt as idle and naps it, which stalls autoplay.

#[cfg(target_os = "macos")]
use objc2::{rc::Retained, runtime::ProtocolObject};
#[cfg(target_os = "macos")]
use objc2_foundation::{NSActivityOptions, NSObjectProtocol, NSProcessInfo, NSString};

#[cfg(target_os = "macos")]
pub struct Awake(Retained<ProtocolObject<dyn NSObjectProtocol>>);

#[cfg(target_os = "macos")]
impl Awake {
    pub fn new() -> Self {
        // "Allowing idle system sleep": a paused song shouldn't keep the Mac awake.
        let options = NSActivityOptions::UserInitiatedAllowingIdleSystemSleep;
        let reason = NSString::from_str("Playing music");
        Self(NSProcessInfo::processInfo().beginActivityWithOptions_reason(options, &reason))
    }
}

#[cfg(target_os = "macos")]
impl Drop for Awake {
    fn drop(&mut self) {
        // SAFETY: the token is the one `beginActivityWithOptions_reason` returned.
        unsafe { NSProcessInfo::processInfo().endActivity(&self.0) };
    }
}

#[cfg(not(target_os = "macos"))]
pub struct Awake;

#[cfg(not(target_os = "macos"))]
impl Awake {
    pub fn new() -> Self {
        Self
    }
}
