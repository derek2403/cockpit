//! Speech for the prompt box. A small program beside the daemon (`deploy/speech.swift`) asks
//! macOS for the text, which no Rust crate can. The recording goes from the request to that
//! program through memory, never to the disk, and neither it nor the text is ever logged.

use std::{
    io,
    process::Stdio,
    sync,
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    body::Body,
    extract::{
        Query, State,
        rejection::{JsonRejection, QueryRejection},
    },
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use protocol::{
    HostKind, LoadVoiceLanguage, MAX_VOICE_BYTES, MAX_VOICE_SECONDS, VOICE_RATE, VoiceInfo,
    VoiceLanguage, VoiceText,
};
use serde::{Deserialize, de::DeserializeOwned};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    sync::{Mutex, Semaphore},
    time::timeout,
};

use crate::{
    config::{host_text, scrubbed_env},
    routes::{ApiFailure, Reply, internal},
    state::{AppState, Shared, lock},
    uploads,
};

/// macOS can drop a model or get one without cockpit.
const KEEP: Duration = Duration::from_secs(600);
/// After this a helper that gave no list, or none this time, is asked again.
const KEEP_NOTHING: Duration = Duration::from_secs(30);
const LIST_LIMIT: Duration = Duration::from_secs(10);
/// A model has some hundred megabytes.
const LOAD_LIMIT: Duration = Duration::from_secs(30 * 60);
const MAX_OUTPUT: u64 = 1 << 20;
const MAX_ERROR: u64 = 16 << 10;
/// How many recordings are held in memory, and how many of them are turned into text.
const MAX_HELD: usize = 4;
const MAX_TURNS: usize = 2;

pub(crate) struct Voice {
    known: Mutex<Known>,
    /// The language that macOS is loading, and how many wait for it.
    loading: sync::Mutex<Option<(VoiceLanguage, usize)>>,
    /// Who waits tries it in turn. After the first success there is nothing left to do.
    turn_to_load: Mutex<()>,
    held: Semaphore,
    turns: Semaphore,
}

/// What macOS can.
#[derive(Default)]
struct Known {
    /// So long it is believed.
    until: Option<Instant>,
    /// `None` if the helper has never given a list.
    languages: Option<Vec<VoiceLanguage>>,
}

impl Default for Voice {
    fn default() -> Self {
        Self {
            known: Mutex::default(),
            loading: sync::Mutex::default(),
            turn_to_load: Mutex::default(),
            held: Semaphore::new(MAX_HELD),
            turns: Semaphore::new(MAX_TURNS),
        }
    }
}

impl Voice {
    /// What the user would lose if the daemon ended now.
    pub(crate) fn at_work(&self) -> Vec<String> {
        let mut found = Vec::new();
        if self.held.available_permits() < MAX_HELD {
            found.push("A dictation".into());
        }
        if let Some((language, _)) = &*lock(&self.loading) {
            found.push(format!("Loading {} for Dictate", language.name));
        }
        found
    }

    /// Has the helper asked anew, as a model may have come or gone.
    async fn doubt(&self) {
        self.known.lock().await.until = None;
    }
}

/// Somebody who waits for a language.
struct Load(Shared);

impl Load {
    /// Refused at once while macOS is busy with another one, which can take half an hour.
    fn of(state: &Shared, language: &VoiceLanguage) -> Result<Self, ApiFailure> {
        let mut loading = lock(&state.voice.loading);
        match &mut *loading {
            Some((other, waiting)) if other.id == language.id => *waiting += 1,
            Some((other, _)) => {
                return Err(ApiFailure(
                    StatusCode::TOO_MANY_REQUESTS,
                    format!(
                        "macOS is still loading {}. Try again when that is done.",
                        other.name
                    ),
                ));
            }
            None => *loading = Some((language.clone(), 1)),
        }
        drop(loading);
        Ok(Self(state.clone()))
    }
}

impl Drop for Load {
    fn drop(&mut self) {
        let mut loading = lock(&self.0.voice.loading);
        *loading = loading
            .take()
            .filter(|(_, waiting)| *waiting > 1)
            .map(|(language, waiting)| (language, waiting - 1));
    }
}

pub fn router() -> Router<Shared> {
    Router::new()
        .route("/api/voice", get(info).post(transcribe))
        .route("/api/voice/language", post(load))
}

async fn info(State(state): State<Shared>) -> Reply<VoiceInfo> {
    describe(&state).await.map(Json)
}

async fn describe(state: &AppState) -> Result<VoiceInfo, ApiFailure> {
    let languages = languages(state).await?;
    Ok(VoiceInfo {
        available: !languages.is_empty(),
        languages,
    })
}

#[derive(Deserialize)]
struct Spoken {
    language: String,
}

async fn transcribe(
    State(state): State<Shared>,
    query: Result<Query<Spoken>, QueryRejection>,
    headers: HeaderMap,
    body: Body,
) -> Reply<VoiceText> {
    let _held = state.voice.held.acquire().await.map_err(|_| internal())?;
    // Before any refusal: a browser that is still sending would not see it.
    let too_long = format!(
        "a recording can take at most {} minutes",
        MAX_VOICE_SECONDS / 60
    );
    let recording = uploads::receive(&headers, body, MAX_VOICE_BYTES, &too_long).await?;
    let Query(Spoken { language }) =
        query.map_err(|e| ApiFailure(StatusCode::BAD_REQUEST, e.body_text()))?;
    let language = known(&state, &language).await?;
    if !language.installed {
        return Err(ApiFailure(
            StatusCode::CONFLICT,
            "The model of this language is not on the Mac yet.".into(),
        ));
    }
    let samples = samples(&recording).ok_or_else(|| {
        ApiFailure(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "only a WAV recording with one channel, 16 kHz and 16 bits can be turned into text"
                .into(),
        )
    })?;
    if samples.is_empty() {
        return Ok(Json(VoiceText {
            text: String::new(),
        }));
    }
    let _turn = state.voice.turns.try_acquire().map_err(|_| {
        ApiFailure(
            StatusCode::TOO_MANY_REQUESTS,
            "The Mac is still busy with other recordings. Try again in a moment.".into(),
        )
    })?;
    let limit = state.config.speech_limit;
    match ask(&state, &["transcribe", &language.id], samples, limit).await {
        Ok(text) => Ok(Json(text)),
        Err(failure) => {
            state.voice.doubt().await;
            Err(failure.told("The Mac could not turn this recording into text"))
        }
    }
}

async fn load(
    State(state): State<Shared>,
    body: Result<Json<LoadVoiceLanguage>, JsonRejection>,
) -> Reply<VoiceInfo> {
    let Json(wanted) = body.map_err(|e| ApiFailure(e.status(), e.body_text()))?;
    let language = known(&state, &wanted.id).await?;
    if language.installed {
        return describe(&state).await.map(Json);
    }
    let load = Load::of(&state, &language)?;
    // It goes on without the page, which an iPhone suspends. Whoever asks again waits for it.
    let work = state.tasks.spawn(async move {
        let Load(shared) = &load;
        tokio::select! {
            () = shared.shutdown.cancelled() => Err(internal()),
            loaded = load_model(shared, &language.id) => loaded,
        }
    });
    work.await.map_err(|_| internal())?.map(Json)
}

async fn load_model(state: &AppState, id: &str) -> Result<VoiceInfo, ApiFailure> {
    const FAILED: &str = "macOS could not load this language";
    let _turn = state.voice.turn_to_load.lock().await;
    if !known(state, id).await?.installed {
        let done = run(state, &["load", id], &[], LOAD_LIMIT).await;
        // Also after a failure: the list may be old.
        state.voice.doubt().await;
        done.map_err(|failure| failure.told(FAILED))?;
        if !known(state, id).await?.installed {
            return Err(Failure::Silent.told(FAILED));
        }
    }
    describe(state).await
}

/// The language with this id. Nothing else ever reaches the helper.
async fn known(state: &AppState, id: &str) -> Result<VoiceLanguage, ApiFailure> {
    let languages = languages(state).await?;
    if languages.is_empty() {
        return Err(ApiFailure(
            StatusCode::NOT_IMPLEMENTED,
            host_text(state.config.host, "The Mac cannot turn speech into text."),
        ));
    }
    let found = languages.into_iter().find(|language| language.id == id);
    found.ok_or_else(|| {
        ApiFailure(
            StatusCode::BAD_REQUEST,
            "macOS cannot turn this language into text.".into(),
        )
    })
}

/// By name. None without a helper, with an older macOS and on a server. If the helper fails,
/// as on a Mac that is too busy, what it said before most likely still holds.
async fn languages(state: &AppState) -> Result<Vec<VoiceLanguage>, ApiFailure> {
    let helper = state.config.speech_bin.as_ref();
    if state.config.host != HostKind::Mac || !helper.is_some_and(|bin| bin.is_file()) {
        return Ok(Vec::new());
    }
    let mut known = state.voice.known.lock().await;
    if known.until.is_none_or(|until| Instant::now() >= until) {
        let listed = ask::<Vec<VoiceLanguage>>(state, &["languages"], &[], LIST_LIMIT).await;
        let keep = match &listed {
            Ok(languages) if !languages.is_empty() => KEEP,
            _ => KEEP_NOTHING,
        };
        known.until = Some(Instant::now() + keep);
        if let Ok(mut languages) = listed {
            languages.sort_by(|a, b| a.name.cmp(&b.name));
            known.languages = Some(languages);
        }
    }
    known.languages.clone().ok_or_else(|| {
        ApiFailure(
            StatusCode::INTERNAL_SERVER_ERROR,
            "The Mac could not say which languages it can turn into text. Try again in a moment."
                .into(),
        )
    })
}

// ---------------------------------------------------------------- The helper

enum Failure {
    TooSlow,
    /// A sentence of the helper.
    Said(String),
    Silent,
}

impl Failure {
    fn told(self, what: &str) -> ApiFailure {
        let failed = StatusCode::INTERNAL_SERVER_ERROR;
        match self {
            Self::TooSlow => ApiFailure(
                StatusCode::GATEWAY_TIMEOUT,
                format!("{what}: it took too long."),
            ),
            Self::Said(why) => ApiFailure(failed, format!("{what}: {why}")),
            Self::Silent => ApiFailure(failed, format!("{what}.")),
        }
    }
}

async fn ask<T: DeserializeOwned>(
    state: &AppState,
    args: &[&str],
    input: &[u8],
    limit: Duration,
) -> Result<T, Failure> {
    let output = run(state, args, input, limit).await?;
    serde_json::from_slice(&output).map_err(|_| {
        tracing::warn!("the speech helper gave no proper answer");
        Failure::Silent
    })
}

/// Runs the helper to its end. It is killed when that takes too long or nobody waits any more.
async fn run(
    state: &AppState,
    args: &[&str],
    input: &[u8],
    limit: Duration,
) -> Result<Vec<u8>, Failure> {
    let helper = state.config.speech_bin.as_ref().ok_or(Failure::Silent)?;
    let mut command = Command::new(helper);
    for key in scrubbed_env() {
        command.env_remove(key);
    }
    command.args(args).current_dir("/").kill_on_drop(true);
    let work = async {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let missing = || io::Error::from(io::ErrorKind::BrokenPipe);
        let mut stdin = child.stdin.take().ok_or_else(missing)?;
        let stdout = child.stdout.take().ok_or_else(missing)?;
        let stderr = child.stderr.take().ok_or_else(missing)?;
        let (mut output, mut errors) = (Vec::new(), Vec::new());
        let (mut stdout, mut stderr) = (stdout.take(MAX_OUTPUT), stderr.take(MAX_ERROR));
        let write = async move {
            // One that refuses does not read it all. What it says then counts.
            let _ = stdin.write_all(input).await;
        };
        let ((), read, complained) = tokio::join!(
            write,
            stdout.read_to_end(&mut output),
            stderr.read_to_end(&mut errors)
        );
        read?;
        complained?;
        // One that still has something to say must not wait for a reader.
        drop((stdout, stderr));
        Ok::<_, io::Error>((child.wait().await?, output, errors))
    };
    let what = args.first().copied().unwrap_or_default();
    match timeout(limit, work).await {
        Err(_) => {
            tracing::warn!("the speech helper took too long ({what})");
            Err(Failure::TooSlow)
        }
        Ok(Err(e)) => {
            tracing::warn!("the speech helper cannot be used ({what}): {e}");
            Err(Failure::Silent)
        }
        Ok(Ok((status, output, _))) if status.success() => Ok(output),
        Ok(Ok((status, _, errors))) => {
            // Not what it said, as nobody knows what macOS puts there.
            tracing::warn!("the speech helper failed ({what}): {status}");
            let errors = String::from_utf8_lossy(&errors);
            // Its own sentence is the last one; macOS may write lines before it.
            let said = errors.lines().map(str::trim).rfind(|line| !line.is_empty());
            Err(said.map_or(Failure::Silent, |said| {
                Failure::Said(said.chars().take(300).collect())
            }))
        }
    }
}

/// The samples of a WAV file, if it is of the one kind that the page makes.
fn samples(wav: &[u8]) -> Option<&[u8]> {
    let (riff, mut rest) = wav.split_at_checked(12)?;
    if &riff[..4] != b"RIFF" || &riff[8..] != b"WAVE" {
        return None;
    }
    let mut is_right = false;
    loop {
        let (head, after) = rest.split_at_checked(8)?;
        let length = u32::from_le_bytes(head[4..].try_into().ok()?) as usize;
        let (content, _) = after.split_at_checked(length)?;
        match &head[..4] {
            b"fmt " => {
                let short = |at| Some(u16::from_le_bytes(*content.get(at..)?.first_chunk()?));
                let rate = u32::from_le_bytes(*content.get(4..)?.first_chunk()?);
                // Plain samples, one channel.
                is_right = (short(0)?, short(2)?, rate, short(14)?) == (1, 1, VOICE_RATE, 16);
            }
            b"data" => return is_right.then(|| &content[..length & !1]),
            _ => {}
        }
        // Parts begin at even places.
        rest = after.get(length + length % 2..)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part(name: &[u8; 4], content: &[u8]) -> Vec<u8> {
        let length = (content.len() as u32).to_le_bytes();
        let mut part = [name, &length[..], content].concat();
        part.resize(part.len().next_multiple_of(2), 0);
        part
    }

    fn format(kind: u16, channels: u16, rate: u32, bits: u16) -> Vec<u8> {
        let frame = channels * bits / 8;
        let mut format = [kind.to_le_bytes(), channels.to_le_bytes()].concat();
        format.extend(rate.to_le_bytes());
        format.extend((rate * u32::from(frame)).to_le_bytes());
        format.extend(frame.to_le_bytes());
        format.extend(bits.to_le_bytes());
        part(b"fmt ", &format)
    }

    fn wav(parts: &[Vec<u8>]) -> Vec<u8> {
        part(b"RIFF", &[b"WAVE".to_vec(), parts.concat()].concat())
    }

    #[test]
    fn only_recordings_of_the_page_have_samples() {
        let right = format(1, 1, 16_000, 16);
        let data = part(b"data", &[1, 2, 3, 4]);
        let file = wav(&[right.clone(), data.clone()]);
        assert_eq!(samples(&file), Some(&[1, 2, 3, 4][..]));
        // Other parts are skipped, and half a sample is left out.
        let odd = [
            part(b"LIST", b"abc"),
            right.clone(),
            part(b"data", &[1, 2, 3]),
        ];
        assert_eq!(samples(&wav(&odd)), Some(&[1, 2][..]));
        assert_eq!(
            samples(&wav(&[right.clone(), part(b"data", &[])])),
            Some(&[][..])
        );
        for end in 0..file.len() {
            assert_eq!(samples(&file[..end]), None, "{end}");
        }
        for wrong in [
            vec![format(3, 1, 16_000, 16), data.clone()],
            vec![format(1, 2, 16_000, 16), data.clone()],
            vec![format(1, 1, 48_000, 16), data.clone()],
            vec![format(1, 1, 16_000, 8), data.clone()],
            vec![part(b"fmt ", &[1, 0]), data.clone()],
            vec![data, right.clone()],
            vec![right],
        ] {
            assert_eq!(samples(&wav(&wrong)), None);
        }
        assert_eq!(samples(b"ID3 and the rest of some music"), None);
    }
}
