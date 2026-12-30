//! Silence the PC's own speakers while the box plays the sound.
//!
//! WASAPI loopback taps the stream before the endpoint volume/mute, so
//! muting the default output keeps the captured audio intact.

/// Mutes the default output device until dropped, then restores its old state.
pub struct SpeakerMute {
    #[cfg(windows)]
    inner: Option<(windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume, bool)>,
}

impl SpeakerMute {
    pub fn engage() -> Self {
        #[cfg(windows)]
        {
            let inner = unsafe { win::mute() }
                .map_err(|e| tracing::warn!("could not mute the PC speakers: {e}"))
                .ok();
            Self { inner }
        }
        #[cfg(not(windows))]
        {
            tracing::info!("muting the PC while streaming is only implemented on Windows");
            Self {}
        }
    }
}

impl Drop for SpeakerMute {
    fn drop(&mut self) {
        #[cfg(windows)]
        if let Some((vol, was_muted)) = self.inner.take() {
            let _ = unsafe { vol.SetMute(was_muted, std::ptr::null()) };
        }
    }
}

#[cfg(windows)]
mod win {
    use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
    use windows::Win32::Media::Audio::{IMMDeviceEnumerator, MMDeviceEnumerator, eConsole, eRender};
    use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};

    pub unsafe fn mute() -> windows::core::Result<(IAudioEndpointVolume, bool)> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let dev = en.GetDefaultAudioEndpoint(eRender, eConsole)?;
            let vol: IAudioEndpointVolume = dev.Activate(CLSCTX_ALL, None)?;
            let was_muted = vol.GetMute()?.as_bool();
            vol.SetMute(true, std::ptr::null())?;
            tracing::info!("PC speakers muted while streaming");
            Ok((vol, was_muted))
        }
    }
}
