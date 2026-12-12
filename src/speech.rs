//! Speech input's runner (docs/speech-input.md S21): starts the recorder
//! and transcriber from `[speech]`, reads the transcriber's stdout by the
//! output rules (S10, S11, S16), stops and cancels them, and deletes the
//! WAV. It knows nothing about the dashboard: it reports through a
//! callback, so it is tested with fake `sh` commands and a channel.

use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::time::{Duration, SystemTime};

use crate::agent::stop_tree;
use crate::config::{SpeechConfig, SpeechOutput};

/// How long a batch transcriber may run (S15, S24).
pub const TIMEOUT: Duration = Duration::from_secs(120);
/// A leftover WAV older than this belongs to no live run (S25): a recorder
/// writes as it goes, and transcription ends within `TIMEOUT`.
const LEFTOVER: Duration = Duration::from_secs(5 * 60);
/// Lines of stderr a failure warning quotes.
const STDERR_LINES: usize = 5;

/// What one run does. The checks are done when the config loads; the
/// runner trusts it.
#[derive(Debug, Clone)]
pub struct Spec {
    pub record: Option<Vec<String>>,
    pub transcribe: Vec<String>,
    pub output: SpeechOutput,
    /// The batch transcriber's limit; tests shorten it.
    pub timeout: Duration,
    /// Where WAVs go and leftovers are swept; tests use their own.
    pub dir: PathBuf,
}

impl Spec {
    pub fn new(cfg: &SpeechConfig) -> Spec {
        Spec { record: cfg.record.clone(), transcribe: cfg.transcribe.clone(), output: cfg.output, timeout: TIMEOUT, dir: std::env::temp_dir() }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// Batch: the recorder exited (or was stopped), the transcriber runs.
    Transcribing,
    /// Stream mode: a cleaned, non-empty line, the transcript so far.
    Text(String),
    /// The final cleaned text (empty when nothing was heard), or a warning
    /// that names the command and quotes the end of its stderr.
    Done(Result<String, String>),
}

#[derive(Clone, Copy, PartialEq)]
enum Stage {
    /// The recorder, or a one-command transcriber: the record key stops it.
    Recording,
    /// The batch transcriber: only cancel stops it.
    Transcribing,
}

/// Shared by the run's thread and the app's `stop` and `cancel`.
struct Ctl {
    stage: Stage,
    /// The command running now.
    pid: Option<u32>,
    /// The record key stopped the current command: its exit isn't a failure.
    stopped: bool,
    /// Esc or quit: nothing more is sent.
    cancelled: bool,
}

/// One press of the record key, until its `Done`.
pub struct Run {
    ctl: Arc<Mutex<Ctl>>,
    wav: Option<PathBuf>,
}

fn lock(ctl: &Mutex<Ctl>) -> MutexGuard<'_, Ctl> {
    ctl.lock().unwrap_or_else(|e| e.into_inner())
}

impl Run {
    /// Starts run `n` on its own thread; `send` gets its events, the last
    /// one `Done`, unless it is cancelled.
    pub fn start(spec: Spec, n: u64, send: impl Fn(Event) + Send + 'static) -> Run {
        let wav = spec.record.is_some().then(|| wav_path(&spec.dir, std::process::id(), n));
        let ctl = Arc::new(Mutex::new(Ctl { stage: Stage::Recording, pid: None, stopped: false, cancelled: false }));
        let worker = Worker { ctl: ctl.clone(), send: Box::new(send) };
        let file = wav.clone();
        std::thread::spawn(move || {
            sweep(&spec.dir, SystemTime::now());
            let done = worker.run(&spec, file.as_deref());
            if let Some(f) = &file {
                let _ = std::fs::remove_file(f);
            }
            if let Some(done) = done {
                worker.send(Event::Done(done));
            }
        });
        Run { ctl, wav }
    }

    /// The record key while it runs: kill the recorder (or one-command
    /// transcriber) and keep what it got. The batch transcriber goes on.
    pub fn stop(&self) {
        let mut c = lock(&self.ctl);
        if c.stage == Stage::Transcribing || c.cancelled {
            return;
        }
        c.stopped = true;
        if let Some(pid) = c.pid {
            stop_tree(pid);
        }
    }

    /// Esc and quit: kill whatever runs, delete the WAV, send nothing more.
    pub fn cancel(&self) {
        {
            let mut c = lock(&self.ctl);
            c.cancelled = true;
            if let Some(pid) = c.pid {
                stop_tree(pid);
            }
        }
        // The run's thread deletes it too, once the command is gone; this
        // one covers quitting, which doesn't wait for that.
        if let Some(w) = &self.wav {
            let _ = std::fs::remove_file(w);
        }
    }
}

struct Worker {
    ctl: Arc<Mutex<Ctl>>,
    send: Box<dyn Fn(Event) + Send>,
}

impl Worker {
    /// Sends unless cancelled, under the lock, so nothing goes out once
    /// `cancel` has returned.
    fn send(&self, e: Event) {
        let c = lock(&self.ctl);
        if !c.cancelled {
            (self.send)(e);
        }
    }

    /// The run's result; None when it was cancelled.
    fn run(&self, spec: &Spec, wav: Option<&Path>) -> Option<Result<String, String>> {
        let (Some(record), Some(wav)) = (&spec.record, wav) else {
            return self.exec(&spec.transcribe, None, Some(spec.output));
        };
        if let Err(warning) = self.exec(&argv(record, wav), None, None)? {
            return Some(Err(warning));
        }
        {
            let mut c = lock(&self.ctl);
            if c.cancelled {
                return None;
            }
            c.stage = Stage::Transcribing;
            c.stopped = false;
        }
        // sox's `silence` effect keeps nothing until it hears speech; a
        // transcriber fails on the header-only WAV that leaves.
        if !has_audio(wav) {
            return Some(Ok(String::new()));
        }
        self.send(Event::Transcribing);
        self.exec(&argv(&spec.transcribe, wav), Some(spec.timeout), Some(spec.output))
    }

    /// Runs one command to its end. `output` None is the recorder, whose
    /// stdout is drained and ignored. None when cancelled.
    fn exec(&self, argv: &[String], timeout: Option<Duration>, output: Option<SpeechOutput>) -> Option<Result<String, String>> {
        let prog = &argv[0];
        let spawned = Command::new(prog).args(&argv[1..]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn();
        let mut child = match spawned {
            Ok(c) => c,
            Err(e) => return (!lock(&self.ctl).cancelled).then(|| Err(format!("Speech input: `{prog}` couldn't start: {e}"))),
        };
        let pid = child.id();
        {
            let mut c = lock(&self.ctl);
            c.pid = Some(pid);
            // Stopped or cancelled before it got going.
            if c.cancelled || c.stopped {
                stop_tree(pid);
            }
        }
        let stderr = child.stderr.take().expect("piped");
        let err_reader = std::thread::spawn(move || stderr_tail(stderr));
        let timed_out = Arc::new(AtomicBool::new(false));
        let (finished, wait) = mpsc::channel::<()>();
        let watchdog = timeout.map(|t| {
            let (ctl, timed_out) = (self.ctl.clone(), timed_out.clone());
            std::thread::spawn(move || {
                if let Err(mpsc::RecvTimeoutError::Timeout) = wait.recv_timeout(t) {
                    let c = lock(&ctl);
                    if c.pid == Some(pid) {
                        timed_out.store(true, Ordering::Relaxed);
                        stop_tree(pid);
                    }
                }
            })
        });

        let mut all = String::new();
        let mut last = String::new();
        let mut out = BufReader::new(child.stdout.take().expect("piped"));
        let mut buf = vec![];
        loop {
            buf.clear();
            match out.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let line = String::from_utf8_lossy(&buf);
            let line = line.trim_end_matches(['\n', '\r']);
            match output {
                Some(SpeechOutput::Stream) => {
                    let text = clean(line);
                    if !text.is_empty() {
                        last = text.clone();
                        self.send(Event::Text(text));
                    }
                }
                Some(SpeechOutput::Whole) => {
                    all.push_str(line);
                    all.push('\n');
                }
                None => {}
            }
        }
        let status = child.wait();
        let (cancelled, stopped) = {
            let mut c = lock(&self.ctl);
            c.pid = None;
            (c.cancelled, c.stopped)
        };
        drop(finished);
        if let Some(w) = watchdog {
            let _ = w.join();
        }
        let tail = err_reader.join().unwrap_or_default();
        let text = match output {
            Some(SpeechOutput::Stream) => last,
            Some(SpeechOutput::Whole) => clean(&all),
            None => String::new(),
        };
        if cancelled {
            return None;
        }
        // A kill the user asked for is never a failure.
        if stopped {
            return Some(Ok(text));
        }
        if timed_out.load(Ordering::Relaxed) {
            let secs = timeout.unwrap_or_default().as_secs_f32();
            return Some(Err(format!("Speech input: `{prog}` ran longer than {secs} s and was stopped.{tail}")));
        }
        Some(match status {
            Ok(s) if s.success() => Ok(text),
            Ok(s) => Err(format!("Speech input: `{prog}` failed ({s}).{tail}")),
            Err(e) => Err(format!("Speech input: waiting for `{prog}`: {e}.{tail}")),
        })
    }
}

/// The last lines of a command's stderr, each on a line of its own after
/// the warning's first; empty when it printed nothing.
fn stderr_tail(stderr: impl Read) -> String {
    let mut raw = vec![];
    let _ = BufReader::new(stderr).read_to_end(&mut raw);
    let text = String::from_utf8_lossy(&raw);
    let lines: Vec<&str> = text.lines().map(str::trim_end).filter(|l| !l.is_empty()).collect();
    lines[lines.len().saturating_sub(STDERR_LINES)..].iter().map(|l| format!("\n{l}")).collect()
}

/// False when `wav` is a RIFF/WAVE file with no bytes after its `data`
/// chunk's header, or is missing or empty. Anything else (another format,
/// a header that claims 0 but has samples after it) goes to the transcriber.
fn has_audio(wav: &Path) -> bool {
    let Ok(bytes) = std::fs::read(wav) else { return false };
    if bytes.is_empty() {
        return false;
    }
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return true;
    }
    let mut at = 12;
    while at + 8 <= bytes.len() {
        let size = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().expect("4 bytes")) as usize;
        if &bytes[at..at + 4] == b"data" {
            return bytes.len() > at + 8;
        }
        at += 8 + size + size % 2;
    }
    true
}

/// `<dir>/scarn-speech-<pid>-<n>.wav`: the pid keeps two scarns apart, `n`
/// one scarn's runs (S22).
pub fn wav_path(dir: &Path, pid: u32, n: u64) -> PathBuf {
    dir.join(format!("scarn-speech-{pid}-{n}.wav"))
}

/// The argv with `{wav}` replaced. `{prompt}` is reserved for vocabulary
/// hints and stays as it is until then.
pub fn argv(template: &[String], wav: &Path) -> Vec<String> {
    let wav = wav.to_string_lossy();
    template.iter().map(|a| a.replace("{wav}", &wav)).collect()
}

/// The transcript as it goes in the box (S16): lines that are only a
/// bracketed marker (`[BLANK_AUDIO]`, `[ Silence ]`) dropped, the rest
/// joined by single spaces, trimmed.
pub fn clean(text: &str) -> String {
    let marker = |l: &str| l.starts_with('[') && l.ends_with(']');
    let words: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty() && !marker(l)).collect();
    words.join(" ")
}

/// Deletes `scarn-speech-*.wav` files in `dir` last modified more than
/// `LEFTOVER` before `now` (S25): a crashed run's. Newer ones may belong to
/// another scarn recording now. Errors are ignored.
pub fn sweep(dir: &Path, now: SystemTime) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if !(name.starts_with("scarn-speech-") && name.ends_with(".wav")) {
            continue;
        }
        let old = e.metadata().and_then(|m| m.modified()).is_ok_and(|m| now.duration_since(m).is_ok_and(|age| age > LEFTOVER));
        if old {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::time::Instant;

    /// `sh -c script sh args…`: the script sees the args as `$1`….
    pub(crate) fn sh(script: &str, args: &[&str]) -> Vec<String> {
        ["sh", "-c", script, "sh"].iter().chain(args).map(|s| s.to_string()).collect()
    }

    pub(crate) fn spec(dir: &Path, record: Option<Vec<String>>, transcribe: Vec<String>, output: SpeechOutput) -> Spec {
        Spec { record, transcribe, output, timeout: Duration::from_secs(10), dir: dir.to_path_buf() }
    }

    fn start(spec: Spec, n: u64) -> (Run, mpsc::Receiver<Event>) {
        let (tx, rx) = mpsc::channel();
        let run = Run::start(spec, n, move |e| {
            let _ = tx.send(e);
        });
        (run, rx)
    }

    fn next(rx: &mpsc::Receiver<Event>) -> Event {
        rx.recv_timeout(Duration::from_secs(10)).expect("an event")
    }

    /// Every event up to and including `Done`.
    fn events(rx: &mpsc::Receiver<Event>) -> Vec<Event> {
        let mut all = vec![];
        loop {
            let e = next(rx);
            let done = matches!(e, Event::Done(_));
            all.push(e);
            if done {
                return all;
            }
        }
    }

    fn wait_for(path: &Path) {
        let t = Instant::now();
        while !path.exists() {
            assert!(t.elapsed() < Duration::from_secs(10), "{} never appeared", path.display());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn wavs(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.ends_with(".wav")).collect();
        v.sort();
        v
    }

    #[test]
    fn clean_drops_markers_joins_lines_and_trims() {
        assert_eq!(clean(" Fix the parser.\n[BLANK_AUDIO]\n  and the tests  \n\n[ Silence ]\n"), "Fix the parser. and the tests");
        assert_eq!(clean("[BLANK_AUDIO]"), "");
        assert_eq!(clean("  [ Silence ]  \n"), "");
        assert_eq!(clean("keep [this] inline"), "keep [this] inline");
        assert_eq!(clean("\t one \r"), "one");
    }

    #[test]
    fn argv_fills_wav_and_leaves_prompt() {
        let t: Vec<String> = ["whisper-cli", "-f", "{wav}", "--prompt", "{prompt}", "out={wav}.txt"].map(String::from).to_vec();
        let wav = wav_path(Path::new("/tmp/x"), 42, 7);
        assert_eq!(wav, PathBuf::from("/tmp/x/scarn-speech-42-7.wav"));
        assert_eq!(argv(&t, &wav), ["whisper-cli", "-f", "/tmp/x/scarn-speech-42-7.wav", "--prompt", "{prompt}", "out=/tmp/x/scarn-speech-42-7.wav.txt"]);
    }

    #[test]
    fn sweep_deletes_only_old_speech_wavs() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        let now = SystemTime::now();
        let make = |name: &str, age: u64| {
            let f = std::fs::File::create(d.join(name)).unwrap();
            f.set_modified(now - Duration::from_secs(age)).unwrap();
        };
        make("scarn-speech-1-1.wav", 6 * 60);
        make("scarn-speech-2-1.wav", 4 * 60);
        make("scarn-speech-3-1.txt", 60 * 60);
        make("other.wav", 60 * 60);
        sweep(d, now);
        assert_eq!(wavs(d), ["other.wav", "scarn-speech-2-1.wav"]);
        assert!(d.join("scarn-speech-3-1.txt").exists());
    }

    #[test]
    fn batch_records_then_transcribes_the_same_wav_and_deletes_it() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        let seen = d.join("seen.txt");
        let seen_s = seen.to_string_lossy().to_string();
        let record = sh("printf RIFF > \"$1\"; echo \"rec $1\" >> \"$2\"", &["{wav}", &seen_s]);
        let transcribe = sh("test -s \"$1\" && echo \"tr $1\" >> \"$2\"; echo ' Fix the parser.'; echo '[BLANK_AUDIO]'", &["{wav}", &seen_s]);
        let s = spec(d, Some(record), transcribe, SpeechOutput::Stream);
        let (_run, rx) = start(s.clone(), 3);
        assert_eq!(events(&rx), [Event::Transcribing, Event::Text("Fix the parser.".into()), Event::Done(Ok("Fix the parser.".into()))]);
        let wav = wav_path(d, std::process::id(), 3);
        assert_eq!(std::fs::read_to_string(&seen).unwrap(), format!("rec {0}\ntr {0}\n", wav.display()));
        assert!(wavs(d).is_empty(), "the WAV is deleted");
        // The next run gets the next name.
        let (_run, rx) = start(s, 4);
        events(&rx);
        assert!(std::fs::read_to_string(&seen).unwrap().contains(&wav_path(d, std::process::id(), 4).display().to_string()));
    }

    #[test]
    fn stream_mode_sends_each_non_empty_line_and_ends_with_the_last() {
        let tmp = tempfile::tempdir().unwrap();
        let t = sh("echo 'fix the'; sleep 0.1; echo ''; echo '[ Silence ]'; sleep 0.1; echo 'fix the parser'; sleep 0.1; echo '   '", &[]);
        let (_run, rx) = start(spec(tmp.path(), None, t, SpeechOutput::Stream), 1);
        assert_eq!(events(&rx), [Event::Text("fix the".into()), Event::Text("fix the parser".into()), Event::Done(Ok("fix the parser".into()))]);
    }

    #[test]
    fn whole_mode_joins_the_segments_once_it_exits() {
        let tmp = tempfile::tempdir().unwrap();
        let t = sh("echo ' First segment.'; sleep 0.1; echo '[BLANK_AUDIO]'; echo ' Second  one. '", &[]);
        let (_run, rx) = start(spec(tmp.path(), None, t, SpeechOutput::Whole), 1);
        assert_eq!(events(&rx), [Event::Done(Ok("First segment. Second  one.".into()))]);
        // Only markers: nothing was heard.
        let t = sh("echo '[BLANK_AUDIO]'", &[]);
        let (_run, rx) = start(spec(tmp.path(), None, t, SpeechOutput::Whole), 2);
        assert_eq!(events(&rx), [Event::Done(Ok(String::new()))]);
    }

    #[test]
    fn stop_keeps_what_a_one_command_transcriber_printed() {
        let tmp = tempfile::tempdir().unwrap();
        // Stream: the last line.
        let t = sh("echo 'so far'; echo 'so far so good'; sleep 30", &[]);
        let (run, rx) = start(spec(tmp.path(), None, t, SpeechOutput::Stream), 1);
        assert_eq!(next(&rx), Event::Text("so far".into()));
        assert_eq!(next(&rx), Event::Text("so far so good".into()));
        let t0 = Instant::now();
        run.stop();
        assert_eq!(next(&rx), Event::Done(Ok("so far so good".into())), "killed, not a failure");
        assert!(t0.elapsed() < Duration::from_secs(5));
        // Whole: what it had printed, joined and cleaned.
        let mark = tmp.path().join("printed");
        let t = sh("echo ' one'; echo '[BLANK_AUDIO]'; echo 'two '; touch \"$1\"; sleep 30", &[&mark.to_string_lossy()]);
        let (run, rx) = start(spec(tmp.path(), None, t, SpeechOutput::Whole), 2);
        wait_for(&mark);
        run.stop();
        assert_eq!(events(&rx), [Event::Done(Ok("one two".into()))]);
    }

    #[test]
    fn stop_during_recording_goes_on_to_transcribe_and_does_nothing_after() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        let record = sh("printf RIFF > \"$1\"; sleep 30", &["{wav}"]);
        let transcribe = sh("sleep 0.3; test -s \"$1\" && echo 'heard it'", &["{wav}"]);
        let (run, rx) = start(spec(d, Some(record), transcribe, SpeechOutput::Whole), 1);
        wait_for(&wav_path(d, std::process::id(), 1));
        run.stop();
        assert_eq!(next(&rx), Event::Transcribing);
        run.stop();
        assert_eq!(next(&rx), Event::Done(Ok("heard it".into())), "the transcriber wasn't stopped");
        assert!(wavs(d).is_empty());
    }

    #[test]
    fn cancel_kills_deletes_the_wav_and_sends_nothing_more() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        let pidfile = d.join("pid");
        let record = sh("echo $$ > \"$2\"; printf RIFF > \"$1\"; echo 'late' ; sleep 30", &["{wav}", &pidfile.to_string_lossy()]);
        let (run, rx) = start(spec(d, Some(record), sh("echo never", &[]), SpeechOutput::Stream), 1);
        wait_for(&wav_path(d, std::process::id(), 1));
        run.cancel();
        assert!(wavs(d).is_empty(), "deleted at once");
        assert_eq!(rx.recv_timeout(Duration::from_secs(1)).ok(), None, "nothing after cancel");
        // The recorder is gone.
        let pid = std::fs::read_to_string(&pidfile).unwrap().trim().to_string();
        let alive = Command::new("kill").args(["-0", &pid]).stderr(Stdio::null()).status().unwrap().success();
        assert!(!alive, "recorder {pid} still runs");

        // During batch transcription too.
        let record = sh("printf RIFF > \"$1\"", &["{wav}"]);
        let (run, rx) = start(spec(d, Some(record), sh("echo partial; sleep 30", &[]), SpeechOutput::Stream), 2);
        assert_eq!(next(&rx), Event::Transcribing);
        assert_eq!(next(&rx), Event::Text("partial".into()));
        run.cancel();
        assert_eq!(rx.recv_timeout(Duration::from_secs(1)).ok(), None, "nothing after cancel");
        assert!(wavs(d).is_empty());
    }

    #[test]
    fn failures_name_the_command_and_quote_its_stderr() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        let done = |s: Spec| match events(&start(s, 1).1).pop() {
            Some(Event::Done(Err(w))) => w,
            other => panic!("not a failure: {other:?}"),
        };
        // Exits non-zero on its own: the last 5 stderr lines.
        let t = sh("echo 'half' ; for i in 1 2 3 4 5 6; do echo \"err $i\" >&2; done; exit 3", &[]);
        let w = done(spec(d, None, t, SpeechOutput::Stream));
        assert!(w.contains("`sh` failed") && w.contains("err 6") && w.contains("err 2") && !w.contains("err 1"), "{w}");
        // Can't start.
        let w = done(spec(d, None, vec!["/nonexistent/scarn-transcriber".into()], SpeechOutput::Whole));
        assert!(w.contains("`/nonexistent/scarn-transcriber` couldn't start"), "{w}");
        // A recorder that fails doesn't start the transcriber, and its WAV goes.
        let marker = d.join("transcribed");
        let record = sh("printf RIFF > \"$1\"; echo 'no device' >&2; exit 1", &["{wav}"]);
        let transcribe = sh("touch \"$2\"", &["{wav}", &marker.to_string_lossy()]);
        let (_run, rx) = start(spec(d, Some(record), transcribe, SpeechOutput::Whole), 5);
        let all = events(&rx);
        assert!(matches!(all.as_slice(), [Event::Done(Err(w))] if w.contains("no device")), "{all:?}");
        assert!(!marker.exists());
        assert!(wavs(d).is_empty());
        // The batch transcriber times out; it fails, and its WAV goes too.
        let record = sh("printf RIFF > \"$1\"", &["{wav}"]);
        let mut s = spec(d, Some(record), sh("echo 'loading model' >&2; sleep 30", &[]), SpeechOutput::Whole);
        s.timeout = Duration::from_millis(300);
        let t0 = Instant::now();
        let (_run, rx) = start(s, 6);
        let all = events(&rx);
        assert!(t0.elapsed() < Duration::from_secs(5));
        assert!(matches!(all.as_slice(), [Event::Transcribing, Event::Done(Err(w))] if w.contains("ran longer than 0.3 s") && w.contains("loading model")), "{all:?}");
        assert!(wavs(d).is_empty());
    }

    /// A 16 kHz mono 16-bit WAV with `samples` bytes of audio, the way sox
    /// writes one.
    fn wav_bytes(samples: &[u8]) -> Vec<u8> {
        let mut b = b"RIFF".to_vec();
        b.extend((36 + samples.len() as u32).to_le_bytes());
        b.extend(b"WAVEfmt ");
        b.extend(16u32.to_le_bytes());
        b.extend([1, 0, 1, 0]);
        b.extend(16000u32.to_le_bytes());
        b.extend(32000u32.to_le_bytes());
        b.extend([2, 0, 16, 0]);
        b.extend(b"data");
        b.extend((samples.len() as u32).to_le_bytes());
        b.extend(samples);
        b
    }

    #[test]
    fn a_recording_with_no_samples_is_nothing_heard_without_transcribing() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        let header_only = d.join("header-only");
        std::fs::write(&header_only, wav_bytes(&[])).unwrap();
        let marker = d.join("transcribed");
        let record = sh("cp \"$2\" \"$1\"", &["{wav}", &header_only.to_string_lossy()]);
        let transcribe = sh("touch \"$2\"", &["{wav}", &marker.to_string_lossy()]);
        let (_run, rx) = start(spec(d, Some(record), transcribe, SpeechOutput::Whole), 1);
        assert_eq!(events(&rx), [Event::Done(Ok(String::new()))]);
        assert!(!marker.exists(), "the transcriber didn't run");

        assert!(!has_audio(&header_only));
        assert!(!has_audio(&d.join("missing.wav")));
        let f = d.join("f.wav");
        std::fs::write(&f, wav_bytes(&[0, 1, 2, 3])).unwrap();
        assert!(has_audio(&f));
        std::fs::write(&f, b"not a wav").unwrap();
        assert!(has_audio(&f), "other formats are the transcriber's call");
    }

    #[test]
    fn a_one_command_transcriber_has_no_timeout() {
        let tmp = tempfile::tempdir().unwrap();
        let mut s = spec(tmp.path(), None, sh("sleep 0.5; echo done talking", &[]), SpeechOutput::Stream);
        s.timeout = Duration::from_millis(100);
        let (_run, rx) = start(s, 1);
        assert_eq!(events(&rx).pop(), Some(Event::Done(Ok("done talking".into()))));
    }

    #[test]
    fn starting_a_run_sweeps_old_leftovers() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        let old = std::fs::File::create(d.join("scarn-speech-1-9.wav")).unwrap();
        old.set_modified(SystemTime::now() - Duration::from_secs(600)).unwrap();
        std::fs::File::create(d.join("scarn-speech-1-10.wav")).unwrap();
        let (_run, rx) = start(spec(d, None, sh("echo hi", &[]), SpeechOutput::Stream), 1);
        events(&rx);
        assert_eq!(wavs(d), ["scarn-speech-1-10.wav"]);
    }
}
