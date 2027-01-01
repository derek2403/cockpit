//! Speech for the prompt box: the page records, the Mac turns it into text by itself.

use serde::{Deserialize, Serialize};

/// Samples a second of a recording. It is a WAV file with one channel of 16 bits.
pub const VOICE_RATE: u32 = 16_000;
/// A page ends a recording by itself after this.
pub const MAX_VOICE_SECONDS: u32 = 600;
/// The most that `POST /api/voice` takes: such a recording, its header and a little to spare.
pub const MAX_VOICE_BYTES: usize = (MAX_VOICE_SECONDS as usize + 5) * VOICE_RATE as usize * 2;

/// `GET /api/voice`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceInfo {
    /// Whether this host can turn speech into text. Without it the page shows no microphone.
    pub available: bool,
    /// By name. Those whose model is not on the Mac yet are there too.
    #[serde(default)]
    pub languages: Vec<VoiceLanguage>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceLanguage {
    /// A BCP 47 tag, such as `en-US`.
    pub id: String,
    /// In English, such as `English (United States)`.
    pub name: String,
    /// The model is on the Mac. Otherwise `POST /api/voice/language` has macOS load it.
    pub installed: bool,
}

/// Body of `POST /api/voice/language`. The answer, a [`VoiceInfo`], comes once it is loaded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoadVoiceLanguage {
    pub id: String,
}

/// Answer to `POST /api/voice?language=en-US`, whose body is the recording as `audio/wav`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceText {
    /// Empty if nobody spoke.
    pub text: String,
}
