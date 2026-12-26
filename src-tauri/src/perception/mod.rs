//! Records meetings and spoken requests, and turns them into text on this computer.
//!
//! Audio is kept only until it is text. A meeting that was not transcribed, because the
//! app closed or something failed, stays in `recordings/` until the user deals with it.

pub mod audio_capture;
pub mod os_observer;
pub mod permissions;
pub mod stt_whisper;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use tokio::sync::{Mutex, watch};
use tokio_util::sync::CancellationToken;

use crate::memory::db::{Db, now_ms};
use crate::memory::{self, MemoryError, NamespaceId};
use crate::models::{ModelStore, SPEECH_LARGE, SPEECH_SMALL};
use crate::security::permission_gate::{Action, Permit};
use crate::security::redactor::redact;
use audio_capture::{AudioError, AudioSources, Recording, SAMPLE_RATE, TRACKS};
use stt_whisper::{Line, SttError};

/// Stops a spoken request whose button was never released.
const MAX_VOICE: Duration = Duration::from_secs(120);
const VOICE_DIR: &str = "voice";

#[derive(Debug, thiserror::Error)]
pub enum RecorderError {
    #[error("download a speech model first")]
    NoModel,
    #[error("a recording is already in progress")]
    Busy,
    #[error("nothing is being recorded")]
    NotRecording,
    #[error("this recording no longer exists")]
    Unknown,
    #[error("this permission is for a different action")]
    WrongPermit,
    #[error("a background task stopped unexpectedly")]
    TaskFailed,
    #[error("could not use the recordings folder: {0}")]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Audio(#[from] AudioError),
    #[error(transparent)]
    Speech(#[from] SttError),
    #[error(transparent)]
    Memory(#[from] MemoryError),
}

/// What the recorder is doing, shown wherever the user is in the app.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(
    tag = "state",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum RecorderState {
    #[default]
    Idle,
    Recording {
        /// `None`: a spoken request.
        namespace_id: Option<NamespaceId>,
        started_at: i64,
        sources: AudioSources,
        /// Loudness of the microphone and of the computer, from 0 to 1.
        levels: [f32; 2],
        problem: Option<String>,
    },
    Transcribing {
        namespace_id: Option<NamespaceId>,
        percent: u8,
    },
}

impl RecorderState {
    pub fn uses(&self, ns: NamespaceId) -> bool {
        match self {
            Self::Idle => false,
            Self::Recording { namespace_id, .. } | Self::Transcribing { namespace_id, .. } => {
                *namespace_id == Some(ns)
            }
        }
    }
}

/// A recording that has not become text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LeftRecording {
    /// When it started, which also identifies it.
    pub id: i64,
    pub seconds: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Transcribed {
    pub log_id: i64,
    /// Secrets masked before it was stored.
    pub masked: usize,
}

struct Active {
    recording: Recording,
    dir: PathBuf,
    /// The namespace and start time. `None`: a spoken request.
    meeting: Option<(NamespaceId, i64)>,
}

pub struct Recorder {
    db: Db,
    models: ModelStore,
    dir: PathBuf,
    state: watch::Sender<RecorderState>,
    active: Mutex<Option<Active>>,
    /// Stops the transcription in progress.
    cancel: std::sync::Mutex<CancellationToken>,
}

impl Recorder {
    pub fn new(db: Db, models: ModelStore, data_dir: &Path) -> Self {
        let dir = data_dir.join("recordings");
        // Left only if the app closed while someone was speaking. Nothing asks for it again.
        let _ = std::fs::remove_dir_all(dir.join(VOICE_DIR));
        Self {
            db,
            models,
            dir,
            state: watch::Sender::default(),
            active: Mutex::default(),
            cancel: Default::default(),
        }
    }

    pub fn state(&self) -> watch::Receiver<RecorderState> {
        self.state.subscribe()
    }

    /// Records until [`Self::stop_meeting`].
    pub async fn start_meeting(
        self: &Arc<Self>,
        ns: NamespaceId,
        sources: AudioSources,
    ) -> Result<(), RecorderError> {
        let started_at = now_ms();
        let dir = self.meeting_dir(ns, started_at);
        self.start(dir, sources, None, Some((ns, started_at))).await
    }

    /// Records the microphone until [`Self::stop_voice`].
    pub async fn start_voice(self: &Arc<Self>) -> Result<(), RecorderError> {
        // One that was cut off, by a reload for example, gives way to the new one.
        self.discard_voice().await;
        let sources = AudioSources {
            microphone: true,
            computer: false,
        };
        self.start(self.dir.join(VOICE_DIR), sources, Some(MAX_VOICE), None)
            .await
    }

    async fn start(
        self: &Arc<Self>,
        dir: PathBuf,
        sources: AudioSources,
        limit: Option<Duration>,
        meeting: Option<(NamespaceId, i64)>,
    ) -> Result<(), RecorderError> {
        // Asked for before recording, so nobody finds out after an hour-long meeting.
        self.speech_model(meeting.is_some())?;
        let mut active = self.active.lock().await;
        if active.is_some() || *self.state.borrow() != RecorderState::Idle {
            return Err(RecorderError::Busy);
        }
        let recording = blocking({
            let dir = dir.clone();
            move || {
                std::fs::create_dir_all(&dir)?;
                audio_capture::start(&dir, sources, limit).inspect_err(|_| {
                    let _ = std::fs::remove_dir_all(&dir);
                })
            }
        })
        .await??;
        *active = Some(Active {
            recording,
            dir,
            meeting,
        });
        self.state.send_replace(RecorderState::Recording {
            namespace_id: meeting.map(|(ns, _)| ns),
            started_at: meeting.map_or_else(now_ms, |(_, at)| at),
            sources,
            levels: [0.0; 2],
            problem: None,
        });
        tokio::spawn(Arc::clone(self).watch_levels());
        Ok(())
    }

    /// Reports loudness while something is being recorded, so the user can see it works.
    async fn watch_levels(self: Arc<Self>) {
        loop {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let active = self.active.lock().await;
            let Some(active) = active.as_ref() else {
                return;
            };
            let (now, trouble) = (active.recording.levels(), active.recording.problem());
            self.state.send_modify(|state| {
                if let RecorderState::Recording {
                    levels, problem, ..
                } = state
                {
                    (*levels, *problem) = (now, trouble);
                }
            });
        }
    }

    /// Stops recording, turns the meeting into text and adds it to its namespace. If that
    /// fails, the audio is kept for [`Self::transcribe_left`].
    pub async fn stop_meeting(&self) -> Result<Transcribed, RecorderError> {
        let (dir, meeting) = self.stop(true).await?;
        let (ns, started_at) = meeting.ok_or(RecorderError::NotRecording)?;
        self.save_meeting(dir, ns, started_at).await
    }

    /// Stops recording and returns what was said.
    pub async fn stop_voice(&self) -> Result<String, RecorderError> {
        let (dir, _) = self.stop(false).await?;
        let lines = self.transcribe(&dir, None).await;
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let text: Vec<_> = lines?.into_iter().map(|line| line.text).collect();
        Ok(text.join(" "))
    }

    async fn stop(
        &self,
        meeting: bool,
    ) -> Result<(PathBuf, Option<(NamespaceId, i64)>), RecorderError> {
        let mut active = self.active.lock().await;
        let stopped = active
            .take_if(|active| active.meeting.is_some() == meeting)
            .ok_or(RecorderError::NotRecording)?;
        // While `active` is still locked, so nothing else can start in between.
        self.show_transcribing(stopped.meeting.map(|(ns, _)| ns));
        let recording = stopped.recording;
        let _ = blocking(move || recording.finish()).await;
        Ok((stopped.dir, stopped.meeting))
    }

    async fn discard_voice(&self) {
        if let Ok((dir, _)) = self.stop(false).await {
            let _ = tokio::fs::remove_dir_all(dir).await;
            self.state.send_replace(RecorderState::Idle);
        }
    }

    /// Tries again with a recording from [`Self::left`].
    pub async fn transcribe_left(
        &self,
        ns: NamespaceId,
        id: i64,
    ) -> Result<Transcribed, RecorderError> {
        let dir = self.left_dir(ns, id)?;
        {
            let active = self.active.lock().await;
            if active.is_some() || *self.state.borrow() != RecorderState::Idle {
                return Err(RecorderError::Busy);
            }
            self.show_transcribing(Some(ns));
        }
        self.save_meeting(dir, ns, id).await
    }

    /// The user can cancel from here on, even before the work itself starts.
    fn show_transcribing(&self, namespace_id: Option<NamespaceId>) {
        *lock(&self.cancel) = CancellationToken::new();
        self.state.send_replace(RecorderState::Transcribing {
            namespace_id,
            percent: 0,
        });
    }

    /// Stops turning a meeting into text. Its audio is kept.
    pub fn cancel_transcription(&self) {
        lock(&self.cancel).cancel();
    }

    async fn save_meeting(
        &self,
        dir: PathBuf,
        ns: NamespaceId,
        started_at: i64,
    ) -> Result<Transcribed, RecorderError> {
        let lines = self.transcribe(&dir, Some(ns)).await?;
        let minutes = seconds_in(&dir).div_ceil(60);
        let redaction = redact(&transcript(minutes, &lines));
        let log_id = memory::log_meeting(&self.db, ns, redaction.text, started_at).await?;
        tokio::fs::remove_dir_all(&dir).await?;
        Ok(Transcribed {
            log_id,
            masked: redaction.findings.iter().map(|f| f.count).sum(),
        })
    }

    /// Leaves the recorder idle, whatever happens.
    async fn transcribe(
        &self,
        dir: &Path,
        ns: Option<NamespaceId>,
    ) -> Result<Vec<Line>, RecorderError> {
        let cancel = lock(&self.cancel).clone();
        let result = async {
            let model = self.speech_model(ns.is_some())?;
            let (dir, state) = (dir.to_owned(), self.state.clone());
            blocking(move || {
                stt_whisper::transcribe(&dir, &model, &cancel, |percent| {
                    state.send_replace(RecorderState::Transcribing {
                        namespace_id: ns,
                        percent,
                    });
                })
            })
            .await?
            .map_err(RecorderError::from)
        }
        .await;
        self.state.send_replace(RecorderState::Idle);
        result
    }

    /// The large model hears better, which matters for a meeting. The small one answers
    /// sooner, which matters while someone waits. Either will do.
    fn speech_model(&self, meeting: bool) -> Result<PathBuf, RecorderError> {
        let order = if meeting {
            [&SPEECH_LARGE, &SPEECH_SMALL]
        } else {
            [&SPEECH_SMALL, &SPEECH_LARGE]
        };
        order
            .into_iter()
            .find_map(|model| self.models.files(model)?.into_iter().next())
            .ok_or(RecorderError::NoModel)
    }

    /// Recordings in this namespace that are not text yet, newest first.
    pub fn left(&self, ns: NamespaceId) -> Result<Vec<LeftRecording>, RecorderError> {
        let state = self.state.borrow().clone();
        let entries = match std::fs::read_dir(&self.dir) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            entries => entries?,
        };
        let mut left: Vec<_> = entries
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                let (owner, id) = name.split_once('-')?;
                let id = id.parse().ok()?;
                (owner.parse() == Ok(ns.0)).then(|| LeftRecording {
                    id,
                    seconds: seconds_in(&entry.path()),
                })
            })
            .filter(|left| {
                !matches!(state, RecorderState::Recording { started_at, .. } if started_at == left.id)
            })
            .collect();
        left.sort_by_key(|left| std::cmp::Reverse(left.id));
        Ok(left)
    }

    /// The folder to ask permission for before deleting a recording.
    pub fn left_dir(&self, ns: NamespaceId, id: i64) -> Result<PathBuf, RecorderError> {
        let dir = self.meeting_dir(ns, id);
        if dir.is_dir() {
            Ok(dir)
        } else {
            Err(RecorderError::Unknown)
        }
    }

    /// Deletes the recording the permit names.
    pub async fn delete_left(&self, permit: Permit) -> Result<(), RecorderError> {
        let root = dunce::canonicalize(&self.dir)?;
        let (Action::Delete { path }, _) = permit.into_parts() else {
            return Err(RecorderError::WrongPermit);
        };
        if path.parent() != Some(&root) {
            return Err(RecorderError::WrongPermit);
        }
        if *self.state.borrow() != RecorderState::Idle {
            return Err(RecorderError::Busy);
        }
        Ok(tokio::fs::remove_dir_all(path).await?)
    }

    /// Call after deleting a namespace. SQLite may give its ID to a new one, which must not
    /// inherit these.
    pub async fn forget(&self, ns: NamespaceId) -> Result<(), RecorderError> {
        for left in self.left(ns)? {
            tokio::fs::remove_dir_all(self.meeting_dir(ns, left.id)).await?;
        }
        Ok(())
    }

    fn meeting_dir(&self, ns: NamespaceId, started_at: i64) -> PathBuf {
        self.dir.join(format!("{}-{started_at}", ns.0))
    }
}

fn seconds_in(dir: &Path) -> usize {
    TRACKS
        .iter()
        .filter_map(|track| dir.join(track).metadata().ok())
        .map(|meta| meta.len() as usize / 2 / SAMPLE_RATE)
        .max()
        .unwrap_or_default()
}

/// The first line is a title, as in every log.
fn transcript(minutes: usize, lines: &[Line]) -> String {
    let mut text = format!("Meeting ({minutes} min)\n");
    for line in lines {
        let (minutes, seconds) = (line.at_seconds / 60, line.at_seconds % 60);
        text += &format!("\n[{minutes:02}:{seconds:02}] {}", line.text);
    }
    text
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, RecorderError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| RecorderError::TaskFailed)
}

fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::{NamespaceKind, create_namespace};
    use crate::security::permission_gate::{GateEvent, PermissionGate};

    struct Fixture {
        recorder: Arc<Recorder>,
        data: tempfile::TempDir,
        ns: NamespaceId,
        other: NamespaceId,
    }

    async fn fixture() -> Fixture {
        let data = tempfile::tempdir().unwrap();
        let db = Db::in_memory().unwrap();
        let mut ids = Vec::new();
        for name in ["A", "B"] {
            let created = create_namespace(&db, name, NamespaceKind::Project).await;
            ids.push(created.unwrap().id);
        }
        let models = ModelStore::new(data.path());
        Fixture {
            recorder: Arc::new(Recorder::new(db, models, data.path())),
            ns: ids[0],
            other: ids[1],
            data,
        }
    }

    impl Fixture {
        fn leave(&self, name: &str, seconds: usize) -> PathBuf {
            let dir = self.data.path().join("recordings").join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(TRACKS[0]), vec![0; seconds * SAMPLE_RATE * 2]).unwrap();
            dir
        }
    }

    #[tokio::test]
    async fn recordings_left_behind_stay_in_their_namespace() {
        let f = fixture().await;
        assert_eq!(f.recorder.left(f.ns).unwrap(), []);
        f.leave(&format!("{}-1000", f.ns.0), 3);
        f.leave(&format!("{}-2000", f.ns.0), 5);
        let theirs = f.leave(&format!("{}-3000", f.other.0), 1);
        f.leave("voice", 1);
        let expected = [(2000, 5), (1000, 3)].map(|(id, seconds)| LeftRecording { id, seconds });
        assert_eq!(f.recorder.left(f.ns).unwrap(), expected);
        assert!(f.recorder.left_dir(f.ns, 3000).is_err());

        f.recorder.forget(f.ns).await.unwrap();
        assert_eq!(f.recorder.left(f.ns).unwrap(), []);
        assert!(theirs.exists());
    }

    #[tokio::test]
    async fn nothing_is_recorded_without_a_model_to_read_it() {
        let f = fixture().await;
        let sources = AudioSources {
            microphone: true,
            computer: true,
        };
        let meeting = f.recorder.start_meeting(f.ns, sources).await;
        assert!(matches!(meeting, Err(RecorderError::NoModel)));
        let voice = f.recorder.start_voice().await;
        assert!(matches!(voice, Err(RecorderError::NoModel)));
        assert!(!f.data.path().join("recordings").exists());
        assert!(matches!(
            f.recorder.stop_meeting().await,
            Err(RecorderError::NotRecording)
        ));
    }

    #[tokio::test]
    async fn a_failed_transcription_keeps_the_audio() {
        let f = fixture().await;
        let dir = f.leave(&format!("{}-1000", f.ns.0), 3);
        let result = f.recorder.transcribe_left(f.ns, 1000).await;
        assert!(matches!(result, Err(RecorderError::NoModel)));
        assert!(dir.exists());
        assert_eq!(*f.recorder.state().borrow(), RecorderState::Idle);
    }

    #[tokio::test]
    async fn a_permit_deletes_only_a_recording() {
        let f = fixture().await;
        let dir = f.leave(&format!("{}-1000", f.ns.0), 3);
        let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
        let db = Db::in_memory().unwrap();
        let gate = PermissionGate::new(db, f.data.path(), Duration::from_secs(5), tx);
        let gate = Arc::new(gate.await.unwrap());
        let approver = Arc::clone(&gate);
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                if let GateEvent::Requested(request) = event {
                    approver.resolve(&request.request_id, true).unwrap();
                }
            }
        });
        for path in [f.data.path().to_owned(), dir.join(TRACKS[0])] {
            let permit = gate.authorize("user", Action::Delete { path }).await;
            let result = f.recorder.delete_left(permit.unwrap()).await;
            assert!(matches!(result, Err(RecorderError::WrongPermit)));
        }
        assert!(dir.exists());
        let action = Action::Delete { path: dir.clone() };
        let permit = gate.authorize("user", action).await.unwrap();
        f.recorder.delete_left(permit).await.unwrap();
        assert!(!dir.exists());
    }

    #[test]
    fn transcripts_show_when_each_line_was_said() {
        let line = |at_seconds, text: &str| Line {
            at_seconds,
            text: text.into(),
        };
        assert_eq!(
            transcript(62, &[line(5, "Chào mọi người."), line(3_671, "Bye.")]),
            "Meeting (62 min)\n\n[00:05] Chào mọi người.\n[61:11] Bye."
        );
    }
}
