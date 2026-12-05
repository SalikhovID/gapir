//! Speech-to-text worker. One thread owns the model and processes chunks in order, so audio
//! simply waits in the queue while the model loads. An idle model is released to free memory.

use flate2::read::GzDecoder;
use gapir_core::engine::Input;
use gapir_core::model_store::{self, ModelSpec};
use gapir_core::settings::LANGUAGES;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};
use tinyasr::{Files, Models, Transcription};

/// tinyasr's Uzbek model, straight from its repository at a fixed commit.
pub const MODEL: ModelSpec = ModelSpec {
    url: "https://raw.githubusercontent.com/dkaraush/tinyasr/074a32767c4e9a1088355399156372b38ee09354/models/uz.tzf.gz",
    file_name: "tinyasr-uz-074a327.tzf.gz",
    size: 34_192_850,
    sha256: "525696fb30a35ca5adb5615faec55553f451b9c2aa5401b33fa15bec2ae833b6",
};

/// Files of models Gapir used before; deleted at start to give the disk space back.
pub const OLD_MODELS: [&str; 2] = [
    "rubaistt-v2-medium-Q5_K_M.gguf",
    "rubaistt-v2-medium-Q5_K_M.gguf.part",
];

/// Silero VAD, which tinyasr uses to cut a chunk into sentences.
const VAD: &[u8] = include_bytes!("../silero_vad.onnx");

const IDLE_UNLOAD: Duration = Duration::from_secs(10 * 60);

enum Job {
    Prepare,
    Transcribe {
        session: u64,
        audio: Vec<f32>,
        language: &'static str,
    },
}

pub struct Stt {
    jobs: Sender<Job>,
    models_dir: PathBuf,
    last_session: u64,
    /// Sessions up to this number were cancelled; their queued jobs are skipped.
    cancelled_through: Arc<AtomicU64>,
}

impl Stt {
    /// `on_broken` runs when the model file cannot be loaded.
    pub fn new(
        models_dir: PathBuf,
        results: Sender<Input>,
        on_broken: impl Fn() + Send + 'static,
    ) -> Self {
        let (jobs, receiver) = mpsc::channel();
        let cancelled_through = Arc::new(AtomicU64::new(0));
        let worker = Worker {
            path: model_store::model_path(&models_dir, &MODEL),
            models: None,
            results,
            cancelled_through: cancelled_through.clone(),
            on_broken: Box::new(on_broken),
        };
        std::thread::Builder::new()
            .name("stt".into())
            .spawn(move || worker.run(receiver))
            .expect("failed to start the transcription thread");
        Self {
            jobs,
            models_dir,
            last_session: 0,
            cancelled_through,
        }
    }

    pub fn prepare(&mut self) -> bool {
        if !model_store::is_present(&self.models_dir, &MODEL) {
            return false;
        }
        let _ = self.jobs.send(Job::Prepare);
        true
    }

    /// `language`: one of [`LANGUAGES`]; anything else falls back to the first.
    pub fn transcribe(&mut self, session: u64, audio: Vec<f32>, language: &str) {
        self.last_session = session;
        let language = LANGUAGES
            .into_iter()
            .find(|known| *known == language)
            .unwrap_or(LANGUAGES[0]);
        let _ = self.jobs.send(Job::Transcribe {
            session,
            audio,
            language,
        });
    }

    pub fn clear(&mut self) {
        self.cancelled_through
            .store(self.last_session, Ordering::SeqCst);
    }
}

/// Reads the gzipped model as downloaded; unpacking 34 MB takes a fraction of a second.
fn load(path: &Path) -> Result<Models, String> {
    let mut asr = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| GzDecoder::new(BufReader::new(file)).read_to_end(&mut asr))
        .map_err(|error| error.to_string())?;
    let mut models = Models::load(Files {
        asr: &asr,
        vad: VAD,
    })?;
    let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    models.set_threads(cores.min(4));
    Ok(models)
}

/// The words of `audio`, joined as the model writes them; None once `cancelled`.
fn transcript(
    models: &Models,
    audio: &[f32],
    language: &str,
    cancelled: impl Fn() -> bool,
) -> Option<String> {
    let mut text = String::new();
    for words in Transcription::new(models, audio, &[language], tinyasr::DEFAULT_BEAM) {
        if cancelled() {
            return None;
        }
        for word in words {
            if !text.is_empty() && !word.join {
                text.push(' ');
            }
            text.push_str(&word.text);
        }
    }
    Some(text)
}

struct Worker {
    path: PathBuf,
    models: Option<Models>,
    results: Sender<Input>,
    cancelled_through: Arc<AtomicU64>,
    on_broken: Box<dyn Fn() + Send>,
}

impl Worker {
    fn run(mut self, jobs: mpsc::Receiver<Job>) {
        loop {
            match jobs.recv_timeout(IDLE_UNLOAD) {
                Ok(Job::Prepare) => {
                    self.ensure_loaded();
                }
                Ok(Job::Transcribe {
                    session,
                    audio,
                    language,
                }) => {
                    if session > self.cancelled_through.load(Ordering::SeqCst) {
                        self.transcribe(session, &audio, language);
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    if self.models.take().is_some() {
                        log::info!("model released after being idle");
                    }
                }
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    fn ensure_loaded(&mut self) {
        if self.models.is_some() {
            return;
        }
        let started = Instant::now();
        match load(&self.path) {
            Ok(models) => {
                log::info!("model loaded in {} ms", started.elapsed().as_millis());
                self.models = Some(models);
            }
            Err(error) => {
                log::error!("model failed to load: {error}");
                (self.on_broken)();
            }
        }
    }

    fn transcribe(&mut self, session: u64, audio: &[f32], language: &str) {
        self.ensure_loaded();
        let started = Instant::now();
        let cancelled = || session <= self.cancelled_through.load(Ordering::SeqCst);
        let text = self
            .models
            .as_ref()
            .and_then(|models| transcript(models, audio, language, cancelled));
        let input = match text {
            Some(text) => {
                log::info!(
                    "chunk of {:.1} s transcribed in {} ms",
                    audio.len() as f32 / tinyasr::SAMPLE_RATE as f32,
                    started.elapsed().as_millis()
                );
                Input::Transcribed { session, text }
            }
            None => Input::TranscribeFailed { session },
        };
        let _ = self.results.send(input);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs the model and 16 kHz 16-bit mono speech:
    /// `GAPIR_MODEL=<uz.tzf.gz> GAPIR_WAV=<wav> cargo test -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn transcribes_real_speech() {
        let models = load(Path::new(&std::env::var("GAPIR_MODEL").unwrap())).unwrap();
        let bytes = std::fs::read(std::env::var("GAPIR_WAV").unwrap()).unwrap();
        let samples: Vec<f32> = bytes[44..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| i16::from_le_bytes(*pair) as f32 / 32768.0)
            .collect();
        for language in LANGUAGES {
            let started = Instant::now();
            let text = transcript(&models, &samples, language, || false).unwrap();
            println!("{language} {} ms: {text}", started.elapsed().as_millis());
            assert!(!text.trim().is_empty());
        }
    }
}
