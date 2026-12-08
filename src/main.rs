use anyhow::{anyhow, Context, Result};
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Mutex;

#[cfg(target_os = "linux")]
use std::process::Stdio;
#[cfg(target_os = "linux")]
use std::time::{SystemTime, UNIX_EPOCH};
#[cfg(target_os = "linux")]
use tokio::process::{Child, Command};

use transcribe_rs::onnx::parakeet::{ParakeetModel, ParakeetParams};
use transcribe_rs::onnx::Quantization;

mod config;
use config::Config;
mod dictionary;
use dictionary::{Dictionary, DictionaryStore};
mod input_check;

#[cfg(target_os = "macos")]
mod macos;

#[cfg(target_os = "macos")]
mod macos_ui;

#[cfg(target_os = "macos")]
mod macos_onboarding;

#[derive(Parser)]
#[command(
    name = "utter",
    version = concat!(env!("CARGO_PKG_VERSION"), "+", env!("UTTER_GIT_SHA")),
    about = "Local push-to-talk voice dictation"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the long-lived daemon (loads Parakeet, binds socket).
    Daemon {
        /// Override model directory (default: $XDG_DATA_HOME/utter/models/parakeet-tdt-0.6b-v3-int8)
        #[arg(long)]
        model: Option<PathBuf>,
    },
    /// Begin recording.
    Start,
    /// Stop recording, transcribe, write to the primary selection, and
    /// auto-paste via Shift+Insert (unless `auto_paste = false` in config).
    Stop,
    /// Start if idle, stop if recording.
    Toggle,
    /// Shut the daemon down.
    Quit,
    /// Print the socket path.
    SocketPath,
    /// Watch /dev/input for hold-to-talk: start on key down, stop on key up.
    /// Requires the running user to be in the `input` group.
    Watch {
        /// Key to watch. Either a named alias (rightmeta, leftmeta, rightctrl,
        /// capslock, f1..f20, Apple aliases rightcmd/leftcmd/rightoption/etc.)
        /// or a raw evdev keycode as digits (e.g. `--key 70` for scroll lock,
        /// `--key 194` for f24). If omitted, the watcher reads `key` from
        /// `~/.config/utter/config.toml` (default `rightmeta`). `utter
        /// set-key` writes the config for you.
        #[arg(long)]
        key: Option<String>,
    },
    /// Interactively pick the push-to-talk key. Stops the watcher, listens
    /// for a press + release on any keyboard, then (unless --dry-run)
    /// writes the chosen key to ~/.config/utter/config.toml and
    /// restarts the watcher.
    SetKey {
        /// Just report the detected key — don't save or restart the watcher.
        #[arg(long)]
        dry_run: bool,
        /// Seconds to wait for a key press before giving up.
        #[arg(long, default_value = "20")]
        timeout: u64,
    },
    /// Manage custom dictionary corrections.
    Dictionary {
        #[command(subcommand)]
        cmd: DictionaryCmd,
    },
}

#[derive(Subcommand)]
enum DictionaryCmd {
    /// Add a desired output term and heard-as replacement phrases.
    #[command(
        override_usage = "utter dictionary add TERM --replace HEARD_AS [--replace HEARD_AS ...]",
        override_help = "Add a dictionary correction.\n\nUsage:\n  utter dictionary add TERM --replace HEARD_AS [--replace HEARD_AS ...]\n\nArguments:\n  TERM       Exact text Utter should paste.\n  HEARD_AS   Phrase Utter currently transcribes. Repeat --replace for a list.\n\nExamples:\n  utter dictionary add LUFS --replace luffs\n  utter dictionary add Chikin --replace Chicken --replace \"check in\"\n\nOptions:\n  -h, --help  Print help"
    )]
    Add {
        /// Desired output text, with exact casing/punctuation to paste.
        #[arg(value_name = "TERM")]
        term: String,
        /// Misheard phrase Utter should rewrite to TERM. Repeat for multiple triggers.
        #[arg(long = "replace", value_name = "HEARD_AS")]
        replacements: Vec<String>,
    },
    /// Remove a dictionary term and all of its replacement phrases.
    Remove {
        /// Desired output term to remove.
        term: String,
    },
    /// List dictionary terms and replacement phrases.
    List,
    /// Print the dictionary file path.
    Path,
}

#[cfg(target_os = "linux")]
fn socket_path() -> Result<PathBuf> {
    let runtime = std::env::var("XDG_RUNTIME_DIR")
        .context("XDG_RUNTIME_DIR not set (need an active systemd user session)")?;
    Ok(PathBuf::from(runtime).join("utter.sock"))
}

#[cfg(target_os = "macos")]
fn socket_path() -> Result<PathBuf> {
    macos::socket_path()
}

fn default_model_dir() -> Result<PathBuf> {
    let data = dirs::data_dir().ok_or_else(|| anyhow!("no data dir"))?;
    Ok(data.join("utter/models/parakeet-tdt-0.6b-v3-int8"))
}

#[cfg(target_os = "linux")]
fn fresh_wav_path() -> PathBuf {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    std::env::temp_dir().join(format!("utter-{ts}.wav"))
}

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let cli = Cli::parse();

    // On macOS, combined mode (no subcommand, used by `open utter.app`)
    // runs the tokio runtime on a worker thread so NSApplication can own
    // the main thread for the menu bar item. All other paths use a
    // standard tokio runtime on the calling thread.
    #[cfg(target_os = "macos")]
    if cli.cmd.is_none() {
        return run_combined_with_menu_bar();
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(dispatch(cli))
}

async fn dispatch(cli: Cli) -> Result<()> {
    match cli.cmd {
        None => run_combined().await,
        Some(Cmd::Daemon { model }) => run_daemon(model).await,
        Some(Cmd::Start) => send_command("start").await,
        Some(Cmd::Stop) => send_command("stop").await,
        Some(Cmd::Toggle) => send_command("toggle").await,
        Some(Cmd::Quit) => send_command("quit").await,
        Some(Cmd::SocketPath) => {
            println!("{}", socket_path()?.display());
            Ok(())
        }
        Some(Cmd::Watch { key }) => run_watcher(key.as_deref()).await,
        Some(Cmd::SetKey { dry_run, timeout }) => run_set_key(dry_run, timeout).await,
        Some(Cmd::Dictionary { cmd }) => run_dictionary(cmd),
    }
}

fn run_dictionary(cmd: DictionaryCmd) -> Result<()> {
    let path = Dictionary::default_path()?;
    match cmd {
        DictionaryCmd::Add { term, replacements } => {
            if replacements.is_empty() {
                return Err(anyhow!(
                    "dictionary add needs at least one --replace phrase.\n\nTERM is the exact text to paste. --replace is what Utter currently transcribes.\nExample: utter dictionary add LUFS --replace luffs\nMultiple phrases: utter dictionary add AcmeCloud --replace \"acme cloud\" --replace \"acme clout\""
                ));
            }
            let mut dictionary = Dictionary::load_from(&path)?;
            dictionary.add_term(&term)?;
            let mut added_replacements = 0usize;
            for replacement in replacements {
                if dictionary.add_replacement(&term, &replacement)? {
                    added_replacements += 1;
                }
            }
            dictionary.normalize();
            dictionary.save_atomic(&path)?;

            if added_replacements == 0 {
                println!("No changes; `{term}` already has those replacements.");
            } else {
                println!(
                    "Saved `{term}` with {added_replacements} replacement{} to {}.",
                    if added_replacements == 1 { "" } else { "s" },
                    path.display()
                );
            }
            Ok(())
        }
        DictionaryCmd::Remove { term } => {
            let mut dictionary = Dictionary::load_from(&path)?;
            if !dictionary.remove_term(&term) {
                return Err(anyhow!("dictionary term not found: {term}"));
            }
            dictionary.save_atomic(&path)?;
            println!("Removed `{term}` from {}.", path.display());
            Ok(())
        }
        DictionaryCmd::List => {
            let dictionary = Dictionary::load_from(&path)?;
            if dictionary.entries.is_empty() {
                println!("Dictionary is empty ({})", path.display());
                return Ok(());
            }
            for entry in dictionary.entries {
                if entry.replace.is_empty() {
                    println!("{}  (no replacements)", entry.term);
                } else {
                    println!("{}  <-  {}", entry.term, entry.replace.join(" | "));
                }
            }
            Ok(())
        }
        DictionaryCmd::Path => {
            println!("{}", path.display());
            Ok(())
        }
    }
}

#[cfg(target_os = "macos")]
fn run_combined_with_menu_bar() -> Result<()> {
    // Read the current PTT key + config path on the main thread before
    // handing off to the runtime — the menu bar item is built once and
    // the initial labels need to be populated before NSApplication::run
    // takes over.
    let config_path = Config::default_path()?;
    let cfg = Config::load_or_migrate(&config_path, &config::utter_env_snapshot())?;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    // The runtime thread waits on this channel before spawning the daemon.
    // The main thread sends on it either immediately (all perms already
    // granted) or after the user finishes onboarding.
    let (start_tx, start_rx) = std::sync::mpsc::channel::<()>();

    // Park the runtime on its own thread so it stays alive for the
    // duration of NSApplication::run(). Dropping the runtime would stop
    // the daemon mid-dictation.
    std::thread::Builder::new()
        .name("utter-runtime".into())
        .spawn(move || {
            if start_rx.recv().is_err() {
                log::warn!("runtime thread: start signal dropped before send");
                return;
            }
            rt.block_on(async {
                if let Err(e) = run_combined().await {
                    log::error!("combined: {e:#}");
                }
            });
        })?;

    // Owns the main thread forever. `Quit utter` from the menu sends
    // `terminate:` to NSApp, which exits the process; the runtime thread
    // is torn down by the OS, and the daemon socket gets cleaned up by
    // the next process start (daemon unlinks stale sockets on bind).
    macos_ui::run_status_bar_app(&cfg, &config_path, start_tx)
}

/// Default no-subcommand entry point: spin up the daemon and the watcher
/// as two tokio tasks in a single process. Used by `utter.app` so the
/// user double-clicks once and dictation is live. The daemon's Unix-socket
/// contract is preserved — the watcher still talks to it via
/// `send_command_quiet` — so nothing about the cross-process IPC layer
/// changes.
async fn run_combined() -> Result<()> {
    let daemon = tokio::spawn(async {
        if let Err(e) = run_daemon(None).await {
            log::error!("daemon: {e:#}");
        }
    });

    // Give the daemon a head-start so the watcher's first keypress (if it
    // comes early) finds a bound socket. Model load on first run is 5-30s;
    // subsequent runs are sub-second. The watcher survives a transient
    // "daemon not running" either way — send_command_quiet just logs it —
    // so this is belt-and-suspenders, not correctness.
    wait_for_socket(std::time::Duration::from_secs(60)).await;

    let watcher = tokio::spawn(async {
        if let Err(e) = run_watcher(None).await {
            log::error!("watcher: {e:#}");
        }
    });

    let _ = tokio::join!(daemon, watcher);
    Ok(())
}

/// Poll until the daemon's socket exists or the deadline passes. Cheap
/// stat per iteration; the daemon creates the socket synchronously during
/// startup, so as soon as it's bound we stop waiting.
async fn wait_for_socket(timeout: std::time::Duration) {
    let start = std::time::Instant::now();
    let poll = std::time::Duration::from_millis(100);
    loop {
        if let Ok(path) = socket_path() {
            if path.exists() {
                return;
            }
        }
        if start.elapsed() >= timeout {
            log::warn!("daemon socket didn't appear within {timeout:?}; starting watcher anyway");
            return;
        }
        tokio::time::sleep(poll).await;
    }
}

async fn send_command(cmd: &str) -> Result<()> {
    let path = socket_path()?;
    let mut stream = UnixStream::connect(&path)
        .await
        .with_context(|| format!("daemon not running at {}", path.display()))?;
    stream.write_all(format!("{cmd}\n").as_bytes()).await?;
    stream.shutdown().await.ok();

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    while reader.read_line(&mut line).await? > 0 {
        print!("{line}");
        line.clear();
    }
    Ok(())
}

#[cfg(target_os = "linux")]
enum State {
    Idle,
    Recording { child: Child, wav_path: PathBuf },
}

#[cfg(target_os = "macos")]
enum State {
    Idle,
    Recording { capture: macos::AudioCapture },
}

struct Daemon {
    model: Arc<Mutex<ParakeetModel>>,
    state: Mutex<State>,
    config: Config,
    dictionary: Mutex<DictionaryStore>,
}

async fn run_daemon(model_override: Option<PathBuf>) -> Result<()> {
    let config_path = Config::default_path()?;
    let env = config::utter_env_snapshot();
    let cfg = Config::load_or_migrate(&config_path, &env)?;
    log::info!(
        "config loaded from {} (auto_paste={}, write_clipboard={}, restore_clipboard_after_paste={}, filter_filler_words={})",
        config_path.display(),
        cfg.auto_paste,
        cfg.write_clipboard,
        cfg.restore_clipboard_after_paste,
        cfg.filter_filler_words,
    );

    let model_dir = model_override.map(Ok).unwrap_or_else(default_model_dir)?;
    if !model_dir.exists() {
        return Err(anyhow!(
            "model directory does not exist: {}\nRun scripts/download-model.sh first.",
            model_dir.display()
        ));
    }

    log::info!("loading Parakeet from {}", model_dir.display());
    let load_start = Instant::now();
    let model = tokio::task::spawn_blocking({
        let dir = model_dir.clone();
        move || ParakeetModel::load(&dir, &Quantization::Int8)
    })
    .await??;
    log::info!("model loaded in {:?}", load_start.elapsed());

    let socket = socket_path()?;
    if socket.exists() {
        let _ = std::fs::remove_file(&socket);
    }
    let listener = UnixListener::bind(&socket)
        .with_context(|| format!("bind {}", socket.display()))?;
    log::info!("listening on {}", socket.display());

    let daemon = Arc::new(Daemon {
        model: Arc::new(Mutex::new(model)),
        state: Mutex::new(State::Idle),
        config: cfg,
        dictionary: Mutex::new(DictionaryStore::new(Dictionary::default_path()?)),
    });

    let sock_cleanup = socket.clone();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        let _ = std::fs::remove_file(&sock_cleanup);
        std::process::exit(0);
    });

    loop {
        let (stream, _) = listener.accept().await?;
        let d = daemon.clone();
        tokio::spawn(async move {
            if let Err(e) = handle_client(d, stream).await {
                log::warn!("client error: {e:#}");
            }
        });
    }
}

async fn handle_client(daemon: Arc<Daemon>, stream: UnixStream) -> Result<()> {
    let (read, mut write) = stream.into_split();
    let mut reader = BufReader::new(read);
    let mut line = String::new();
    reader.read_line(&mut line).await?;
    let cmd = line.trim();
    log::debug!("cmd: {cmd}");

    match cmd {
        "start" => match start_recording(&daemon).await {
            Ok(()) => reply(&mut write, "recording\n").await,
            Err(e) => reply(&mut write, &format!("error: {e:#}\n")).await,
        },
        "stop" => match stop_and_transcribe(&daemon).await {
            Ok(text) => reply(&mut write, &format!("{text}\n")).await,
            Err(e) => reply(&mut write, &format!("error: {e:#}\n")).await,
        },
        "toggle" => {
            let is_recording = matches!(*daemon.state.lock().await, State::Recording { .. });
            if is_recording {
                match stop_and_transcribe(&daemon).await {
                    Ok(text) => reply(&mut write, &format!("{text}\n")).await,
                    Err(e) => reply(&mut write, &format!("error: {e:#}\n")).await,
                }
            } else {
                match start_recording(&daemon).await {
                    Ok(()) => reply(&mut write, "recording\n").await,
                    Err(e) => reply(&mut write, &format!("error: {e:#}\n")).await,
                }
            }
        }
        "quit" => {
            log::info!("shutting down");
            reply(&mut write, "bye\n").await;
            let _ = std::fs::remove_file(socket_path()?);
            std::process::exit(0);
        }
        other => {
            reply(&mut write, &format!("unknown command: {other}\n")).await;
        }
    }
    Ok(())
}

/// Send a reply to a client that may have already disconnected. The watcher
/// uses `send_command_quiet` which closes the socket immediately after
/// writing the command, so every press/release produces an EPIPE here.
/// Swallow write errors at debug level rather than logging a warn.
async fn reply<W: tokio::io::AsyncWriteExt + Unpin>(write: &mut W, msg: &str) {
    if let Err(e) = write.write_all(msg.as_bytes()).await {
        log::debug!("client disconnected before reply: {e}");
    }
}

async fn start_recording(daemon: &Arc<Daemon>) -> Result<()> {
    record(daemon).await?;
    tokio::spawn(watch_input(daemon.clone()));
    Ok(())
}

async fn record(daemon: &Daemon) -> Result<()> {
    let mut state = daemon.state.lock().await;
    if matches!(*state, State::Recording { .. }) {
        return Err(anyhow!("already recording"));
    }
    #[cfg(target_os = "linux")]
    {
        let wav_path = fresh_wav_path();
        log::info!("recording to {}", wav_path.display());
        let child = Command::new("arecord")
            .args(["-q", "-f", "S16_LE", "-r", "16000", "-c", "1", "-t", "wav"])
            .arg(&wav_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .context("spawn arecord (is alsa-utils installed?)")?;
        *state = State::Recording { child, wav_path };
    }
    #[cfg(target_os = "macos")]
    {
        let capture = macos::start_audio().await.context("start cpal input stream")?;
        *state = State::Recording { capture };
    }
    Ok(())
}

/// Runs the input checks once the recording has enough audio, so a broken
/// mic is reported while the key is still held.
async fn watch_input(daemon: Arc<Daemon>) {
    let started = Instant::now();
    loop {
        tokio::time::sleep(input_check::POLL_INTERVAL).await;
        let peeked = {
            let state = daemon.state.lock().await;
            if matches!(*state, State::Idle) {
                return;
            }
            peek_samples(&state).await
        };
        let (samples, samples_per_sec) = match peeked {
            Ok(p) => p,
            Err(e) => {
                log::warn!("input check: {e:#}");
                return;
            }
        };
        if input_check::enough_audio(samples.len(), samples_per_sec) {
            if let Some(problem) = input_check::diagnose(&samples) {
                let device = input_device_name().await;
                log::warn!("input check: {problem:?} on {device:?}");
                notify(problem.title(), &problem.body(device.as_deref()));
            }
            return;
        }
        if started.elapsed() >= input_check::GIVE_UP_AFTER {
            log::warn!("input check: under {:?} of audio after {:?}, skipped", input_check::MIN_AUDIO, input_check::GIVE_UP_AFTER);
            return;
        }
    }
}

#[cfg(target_os = "linux")]
async fn peek_samples(state: &State) -> Result<(Vec<f32>, u32)> {
    let State::Recording { wav_path, .. } = state else {
        return Err(anyhow!("not recording"));
    };
    let bytes = tokio::fs::read(wav_path).await.context("read in-progress wav")?;
    Ok((partial_wav_samples(&bytes), 16_000))
}

/// Samples from a WAV that arecord (S16_LE, mono) is still writing. Its
/// header is 44 bytes; the length fields aren't final yet, so they're ignored.
#[cfg(target_os = "linux")]
fn partial_wav_samples(bytes: &[u8]) -> Vec<f32> {
    const WAV_HEADER_LEN: usize = 44;
    bytes
        .get(WAV_HEADER_LEN..)
        .unwrap_or_default()
        .chunks_exact(2)
        .map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / i16::MAX as f32)
        .collect()
}

#[cfg(target_os = "macos")]
async fn peek_samples(state: &State) -> Result<(Vec<f32>, u32)> {
    let State::Recording { capture } = state else {
        return Err(anyhow!("not recording"));
    };
    macos::peek_samples(capture)
}

#[cfg(target_os = "linux")]
async fn input_device_name() -> Option<String> {
    let out = Command::new("pactl").arg("get-default-source").output().await.ok()?;
    let name = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (out.status.success() && !name.is_empty()).then_some(name)
}

#[cfg(target_os = "macos")]
async fn input_device_name() -> Option<String> {
    macos::input_device_name()
}

#[cfg(target_os = "linux")]
fn notify(title: &str, body: &str) {
    if let Err(e) = std::process::Command::new("notify-send").args([title, body]).spawn() {
        log::warn!("notify-send: {e}");
    }
}

#[cfg(target_os = "macos")]
fn notify(title: &str, body: &str) {
    macos::notify(title, body);
}

async fn stop_and_transcribe(daemon: &Daemon) -> Result<String> {
    let prev_state = {
        let mut state = daemon.state.lock().await;
        std::mem::replace(&mut *state, State::Idle)
    };

    let samples = match obtain_samples(prev_state).await {
        Ok(s) => s,
        Err(e) => return Err(e),
    };

    if samples.is_empty() {
        return Err(anyhow!("no audio captured"));
    }

    let started = Instant::now();
    let model = daemon.model.clone();
    let text = tokio::task::spawn_blocking(move || -> Result<String> {
        let mut m = model.blocking_lock();
        let result = m
            .transcribe_with(&samples, &ParakeetParams::default())
            .map_err(|e| anyhow!("transcribe: {e}"))?;
        Ok(result.text)
    })
    .await??;
    log::info!("transcribed in {:?}: {:?}", started.elapsed(), text);

    let cleaned = if daemon.config.filter_filler_words {
        cleanup_transcription(text.trim())
    } else {
        text.trim().to_string()
    };
    let corrected = {
        let mut store = daemon.dictionary.lock().await;
        store.reload_if_changed();
        store.dictionary().apply_replacements(&cleaned)
    };

    // Append a trailing space so consecutive dictations don't smash together
    // (Parakeet ends sentences with "." but no whitespace).
    let out = if corrected.is_empty() {
        String::new()
    } else {
        format!("{corrected} ")
    };
    if !out.is_empty() {
        emit_text(&out, &daemon.config).await;
    }
    Ok(out)
}

#[cfg(target_os = "linux")]
async fn obtain_samples(state: State) -> Result<Vec<f32>> {
    let (mut child, wav_path) = match state {
        State::Recording { child, wav_path } => (child, wav_path),
        State::Idle => return Err(anyhow!("not recording")),
    };
    if let Some(pid) = child.id() {
        use nix::sys::signal::{kill, Signal};
        use nix::unistd::Pid;
        let _ = kill(Pid::from_raw(pid as i32), Signal::SIGINT);
    }
    let _ = child.wait().await;

    // Empty WAVs mean arecord opened the device but never got audio frames —
    // usually a PipeWire/ALSA "Cannot allocate memory" error on the source.
    let wav_meta = tokio::fs::metadata(&wav_path).await.ok();
    let wav_size = wav_meta.map(|m| m.len()).unwrap_or(0);
    if wav_size <= 128 {
        let _ = tokio::fs::remove_file(&wav_path).await;
        return Err(anyhow!(
            "no audio captured ({wav_size}B WAV). Check your mic with \
             `wpctl status` and `journalctl --user -n 30 | grep spa.alsa`. \
             On Asahi, the built-in mic may fail with `set_hw_params: \
             Cannot allocate memory` — plug in a USB or 3.5mm headset mic."
        ));
    }

    let samples = tokio::task::spawn_blocking({
        let p = wav_path.clone();
        move || transcribe_rs::audio::read_wav_samples(&p)
    })
    .await??;

    let _ = tokio::fs::remove_file(&wav_path).await;
    Ok(samples)
}

#[cfg(target_os = "macos")]
async fn obtain_samples(state: State) -> Result<Vec<f32>> {
    match state {
        State::Recording { capture } => macos::stop_audio(capture).await,
        State::Idle => Err(anyhow!("not recording")),
    }
}

/// Lightweight post-processing of Parakeet output.
///
/// Parakeet is trained on professionally-transcribed data and emits a very
/// verbatim transcript — every "uh", restarted word, and repeated token.
/// OpenWhispr pipes its Parakeet output through a local LLM (Qwen 2.5 7B)
/// to clean this up. We do a cheaper offline pass: drop obvious fillers,
/// collapse repeated tokens, and fold short-token stutters into the full
/// word that follows them.
///
/// Deliberately conservative — if the text doesn't clearly match a stutter
/// pattern, leave it alone. An LLM-based cleanup tier is on the roadmap for
/// users who want the OpenWhispr experience exactly.
fn cleanup_transcription(text: &str) -> String {
    const FILLERS: &[&str] = &["uh", "um", "er", "ah", "erm", "hmm", "mm", "uhh", "umm"];

    fn clean_word(s: &str) -> &str {
        s.trim_end_matches(|c: char| c.is_ascii_punctuation() && c != '\'')
    }

    let tokens: Vec<&str> = text.split_whitespace().collect();
    let mut out: Vec<String> = Vec::with_capacity(tokens.len());
    let mut i = 0;

    while i < tokens.len() {
        let tok = tokens[i];
        let clean = clean_word(tok);
        let clean_lower = clean.to_ascii_lowercase();

        // 1. Drop filler words (treat "uh," the same as "uh").
        if FILLERS.contains(&clean_lower.as_str()) {
            i += 1;
            continue;
        }

        // 2. Count consecutive tokens that equal this one (case-insensitive).
        let mut j = i + 1;
        while j < tokens.len()
            && clean_word(tokens[j]).to_ascii_lowercase() == clean_lower
        {
            j += 1;
        }
        let rep_count = j - i;

        // 3. Partial-word stutter: a short token (≤4 chars) that repeats 2+
        //    times, followed by a longer word beginning with those same
        //    letters. "wh wh wh what" → "what".
        if clean.len() <= 4 && !clean.is_empty() && rep_count >= 2 && j < tokens.len() {
            let next = tokens[j];
            let next_lower = clean_word(next).to_ascii_lowercase();
            if next_lower.starts_with(&clean_lower) && next_lower.len() > clean_lower.len() {
                out.push(next.to_string());
                i = j + 1;
                continue;
            }
        }

        // 4. Full-word repetition of 3+ tokens: "I I I think" → "I think".
        //    Keep the last occurrence so any trailing punctuation survives.
        if rep_count >= 3 {
            out.push(tokens[j - 1].to_string());
            i = j;
            continue;
        }

        out.push(tok.to_string());
        i += 1;
    }

    // Normalize punctuation spacing that may have opened up when we dropped
    // fillers or collapsed repeats.
    let mut joined = out.join(" ");
    for pair in [" ,", " .", " ?", " !", " ;", " :"] {
        joined = joined.replace(pair, &pair[1..]);
    }
    while joined.contains(",,") {
        joined = joined.replace(",,", ",");
    }
    while joined.contains("  ") {
        joined = joined.replace("  ", " ");
    }
    joined.trim().to_string()
}

#[cfg(target_os = "linux")]
async fn emit_text(text: &str, cfg: &Config) {
    let t0 = Instant::now();
    log::info!(
        "emit: start (len={}, write_clipboard={}, auto_paste={})",
        text.len(),
        cfg.write_clipboard,
        cfg.auto_paste
    );

    if let Err(e) = wl_copy(text, cfg.write_clipboard).await {
        log::warn!("wl-copy failed: {e:#}");
    }
    log::info!("emit: wl_copy returned at +{:?}", t0.elapsed());

    if cfg.auto_paste {
        let matched = verify_primary(text.trim_end(), t0).await;
        if !matched {
            log::warn!("emit: primary never matched before paste — firing anyway");
        }
        if let Err(e) = ydotool_keys(&["42:1", "110:1", "110:0", "42:0"]).await {
            log::warn!("paste failed: {e:#}");
        }
        log::info!("emit: ydotool returned at +{:?}", t0.elapsed());
    } else {
        log::info!("emit: auto_paste off, not synthesizing paste");
    }
}

#[cfg(target_os = "macos")]
async fn emit_text(text: &str, cfg: &Config) {
    let t0 = Instant::now();
    log::info!(
        "emit: start (len={}, auto_paste={}, restore_clipboard_after_paste={})",
        text.len(),
        cfg.auto_paste,
        cfg.restore_clipboard_after_paste
    );
    if let Err(e) = macos::emit_text(text, cfg).await {
        log::warn!("emit: {e:#}");
    }
    log::info!("emit: returned at +{:?}", t0.elapsed());
}

#[cfg(target_os = "linux")]
async fn verify_primary(expected: &str, t0: Instant) -> bool {
    // Budget: up to 300ms total, polling every 10ms. Real compositor
    // latency observed so far is in the <50ms range; the high bound is
    // so we don't hang if wl-paste breaks entirely.
    let deadline = std::time::Duration::from_millis(300);
    let poll = std::time::Duration::from_millis(10);
    let mut attempts = 0u32;
    loop {
        attempts += 1;
        match read_primary().await {
            Ok(got) => {
                let got_trim = got.trim_end();
                if got_trim == expected {
                    log::info!(
                        "emit: primary matched after {attempts} poll(s) at +{:?}",
                        t0.elapsed()
                    );
                    return true;
                }
                if attempts == 1 || t0.elapsed() >= deadline {
                    let preview: String =
                        got_trim.chars().take(60).collect::<String>() + if got_trim.chars().count() > 60 { "…" } else { "" };
                    log::info!(
                        "emit: primary mismatch attempt={attempts} elapsed={:?} got={:?}",
                        t0.elapsed(),
                        preview
                    );
                }
            }
            Err(e) => {
                log::info!("emit: wl-paste failed (attempt {attempts}): {e:#}");
            }
        }
        if t0.elapsed() >= deadline {
            return false;
        }
        tokio::time::sleep(poll).await;
    }
}

#[cfg(target_os = "linux")]
async fn read_primary() -> Result<String> {
    let output = Command::new("wl-paste")
        .arg("--primary")
        .arg("--no-newline")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .await
        .context("spawn wl-paste")?;
    if !output.status.success() {
        return Err(anyhow!("wl-paste exited {}", output.status));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(target_os = "linux")]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Selection {
    Primary,
    Clipboard,
}

/// Which wl-copy targets to write. `also_clipboard = false` (the default)
/// writes only the primary selection and leaves the regular clipboard
/// untouched.
#[cfg(target_os = "linux")]
fn selections_to_write(also_clipboard: bool) -> &'static [Selection] {
    if also_clipboard {
        &[Selection::Primary, Selection::Clipboard]
    } else {
        &[Selection::Primary]
    }
}

#[cfg(target_os = "linux")]
async fn wl_copy(text: &str, also_clipboard: bool) -> Result<()> {
    for selection in selections_to_write(also_clipboard) {
        let mut cmd = Command::new("wl-copy");
        if *selection == Selection::Primary {
            cmd.arg("--primary");
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("spawn wl-copy")?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(text.as_bytes()).await?;
        }
        child.wait().await?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
async fn ydotool_keys(codes: &[&str]) -> Result<()> {
    // Keep ydotool's documented 12ms default between key events. With 0,
    // modifier chords (Shift+Insert, Ctrl+V, Ctrl+Shift+V) raced: on a
    // busy compositor the main key could be interpreted before the
    // modifier state propagated, so apps saw a bare Insert / V keystroke
    // and pasted nothing. 3-5 events * 12ms = ~40-60ms total, which is
    // imperceptible.
    let output = Command::new("ydotool")
        .args(["key", "--key-delay", "12"])
        .args(codes)
        .output()
        .await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow!("ydotool key: {}", stderr.trim()));
    }
    Ok(())
}

/// Canonical short name for an evdev keycode. Used for pretty display in
/// the config file and CLI output. Anything not listed here still works —
/// it just gets stored as the raw numeric keycode instead. The set below
/// deliberately covers keys that are plausible push-to-talk choices (they
/// don't fire during normal typing); it's not a completeness statement.
#[cfg(target_os = "linux")]
fn canonical_name_for(code: evdev::KeyCode) -> Option<&'static str> {
    Some(match code {
        // Modifiers
        evdev::KeyCode::KEY_RIGHTMETA => "rightmeta",
        evdev::KeyCode::KEY_LEFTMETA => "leftmeta",
        evdev::KeyCode::KEY_RIGHTCTRL => "rightctrl",
        evdev::KeyCode::KEY_LEFTCTRL => "leftctrl",
        evdev::KeyCode::KEY_RIGHTALT => "rightalt",
        evdev::KeyCode::KEY_LEFTALT => "leftalt",
        evdev::KeyCode::KEY_RIGHTSHIFT => "rightshift",
        evdev::KeyCode::KEY_LEFTSHIFT => "leftshift",
        // Lock keys — common PTT picks because they're otherwise unused on most setups
        evdev::KeyCode::KEY_CAPSLOCK => "capslock",
        evdev::KeyCode::KEY_SCROLLLOCK => "scrolllock",
        evdev::KeyCode::KEY_NUMLOCK => "numlock",
        // Top-row utility keys
        evdev::KeyCode::KEY_PAUSE => "pause",
        evdev::KeyCode::KEY_SYSRQ => "printscreen",
        evdev::KeyCode::KEY_INSERT => "insert",
        evdev::KeyCode::KEY_COMPOSE => "menu",
        // Navigation cluster
        evdev::KeyCode::KEY_HOME => "home",
        evdev::KeyCode::KEY_END => "end",
        evdev::KeyCode::KEY_PAGEUP => "pageup",
        evdev::KeyCode::KEY_PAGEDOWN => "pagedown",
        // Function row — common QMK/keyd target for remapped layer keys
        evdev::KeyCode::KEY_F1 => "f1",
        evdev::KeyCode::KEY_F2 => "f2",
        evdev::KeyCode::KEY_F3 => "f3",
        evdev::KeyCode::KEY_F4 => "f4",
        evdev::KeyCode::KEY_F5 => "f5",
        evdev::KeyCode::KEY_F6 => "f6",
        evdev::KeyCode::KEY_F7 => "f7",
        evdev::KeyCode::KEY_F8 => "f8",
        evdev::KeyCode::KEY_F9 => "f9",
        evdev::KeyCode::KEY_F10 => "f10",
        evdev::KeyCode::KEY_F11 => "f11",
        evdev::KeyCode::KEY_F12 => "f12",
        evdev::KeyCode::KEY_F13 => "f13",
        evdev::KeyCode::KEY_F14 => "f14",
        evdev::KeyCode::KEY_F15 => "f15",
        evdev::KeyCode::KEY_F16 => "f16",
        evdev::KeyCode::KEY_F17 => "f17",
        evdev::KeyCode::KEY_F18 => "f18",
        evdev::KeyCode::KEY_F19 => "f19",
        evdev::KeyCode::KEY_F20 => "f20",
        evdev::KeyCode::KEY_F21 => "f21",
        evdev::KeyCode::KEY_F22 => "f22",
        evdev::KeyCode::KEY_F23 => "f23",
        evdev::KeyCode::KEY_F24 => "f24",
        _ => return None,
    })
}

#[cfg(target_os = "linux")]
fn parse_key_name(name: &str) -> Result<evdev::KeyCode> {
    let n = name.to_ascii_lowercase();
    let n = n.strip_prefix("key_").unwrap_or(&n);

    // Named aliases for common PTT-worthy keys. Everything not listed here
    // can still be used — see the numeric-code fallback below.
    let named = match n {
        "rightmeta" | "rightsuper" | "rightcmd" | "rightcommand" => Some(evdev::KeyCode::KEY_RIGHTMETA),
        "leftmeta" | "leftsuper" | "leftcmd" | "leftcommand" => Some(evdev::KeyCode::KEY_LEFTMETA),
        "rightctrl" | "rightcontrol" => Some(evdev::KeyCode::KEY_RIGHTCTRL),
        "leftctrl" | "leftcontrol" => Some(evdev::KeyCode::KEY_LEFTCTRL),
        "rightalt" | "rightoption" => Some(evdev::KeyCode::KEY_RIGHTALT),
        "leftalt" | "leftoption" => Some(evdev::KeyCode::KEY_LEFTALT),
        "rightshift" => Some(evdev::KeyCode::KEY_RIGHTSHIFT),
        "leftshift" => Some(evdev::KeyCode::KEY_LEFTSHIFT),
        "capslock" | "caps" => Some(evdev::KeyCode::KEY_CAPSLOCK),
        "scrolllock" | "scroll_lock" | "scroll" => Some(evdev::KeyCode::KEY_SCROLLLOCK),
        "numlock" | "num_lock" => Some(evdev::KeyCode::KEY_NUMLOCK),
        "pause" | "break" => Some(evdev::KeyCode::KEY_PAUSE),
        "printscreen" | "prtsc" | "prtscn" | "sysrq" => Some(evdev::KeyCode::KEY_SYSRQ),
        "insert" | "ins" => Some(evdev::KeyCode::KEY_INSERT),
        "menu" | "compose" | "contextmenu" | "context_menu" => Some(evdev::KeyCode::KEY_COMPOSE),
        "home" => Some(evdev::KeyCode::KEY_HOME),
        "end" => Some(evdev::KeyCode::KEY_END),
        "pageup" | "pgup" | "page_up" => Some(evdev::KeyCode::KEY_PAGEUP),
        "pagedown" | "pgdn" | "page_down" => Some(evdev::KeyCode::KEY_PAGEDOWN),
        "f1" => Some(evdev::KeyCode::KEY_F1),
        "f2" => Some(evdev::KeyCode::KEY_F2),
        "f3" => Some(evdev::KeyCode::KEY_F3),
        "f4" => Some(evdev::KeyCode::KEY_F4),
        "f5" => Some(evdev::KeyCode::KEY_F5),
        "f6" => Some(evdev::KeyCode::KEY_F6),
        "f7" => Some(evdev::KeyCode::KEY_F7),
        "f8" => Some(evdev::KeyCode::KEY_F8),
        "f9" => Some(evdev::KeyCode::KEY_F9),
        "f10" => Some(evdev::KeyCode::KEY_F10),
        "f11" => Some(evdev::KeyCode::KEY_F11),
        "f12" => Some(evdev::KeyCode::KEY_F12),
        "f13" => Some(evdev::KeyCode::KEY_F13),
        "f14" => Some(evdev::KeyCode::KEY_F14),
        "f15" => Some(evdev::KeyCode::KEY_F15),
        "f16" => Some(evdev::KeyCode::KEY_F16),
        "f17" => Some(evdev::KeyCode::KEY_F17),
        "f18" => Some(evdev::KeyCode::KEY_F18),
        "f19" => Some(evdev::KeyCode::KEY_F19),
        "f20" => Some(evdev::KeyCode::KEY_F20),
        "f21" => Some(evdev::KeyCode::KEY_F21),
        "f22" => Some(evdev::KeyCode::KEY_F22),
        "f23" => Some(evdev::KeyCode::KEY_F23),
        "f24" => Some(evdev::KeyCode::KEY_F24),
        _ => None,
    };
    if let Some(code) = named {
        return Ok(code);
    }

    // Numeric fallback — accept any raw evdev keycode as digits. Lets people
    // use keys utter doesn't have a short name for (scroll lock, pause,
    // F21-F24, media keys, remapped firmware layers, etc.) without us
    // needing to enumerate them.
    if let Ok(code) = n.parse::<u16>() {
        return Ok(evdev::KeyCode::new(code));
    }

    Err(anyhow!(
        "unknown key name: `{name}` (not a named alias and not a numeric evdev code)"
    ))
}

#[cfg(target_os = "macos")]
async fn run_watcher(key_arg: Option<&str>) -> Result<()> {
    macos::run_watcher(key_arg).await
}

#[cfg(target_os = "linux")]
async fn run_watcher(key_arg: Option<&str>) -> Result<()> {
    // --key flag wins; otherwise fall back to config.key.
    let cfg = Config::load_or_migrate(&Config::default_path()?, &config::utter_env_snapshot())?;
    let key_name = key_arg.unwrap_or(&cfg.key).to_string();
    let target = parse_key_name(&key_name)?;
    log::info!("watching for key {key_name} (code {})", target.code());

    let matching: Vec<(std::path::PathBuf, evdev::Device)> = evdev::enumerate()
        .filter(|(_, d)| {
            d.supported_keys()
                .is_some_and(|k| k.contains(target))
        })
        .collect();

    if matching.is_empty() {
        return Err(anyhow!(
            "no input device advertises key {key_name}. Is the user in the `input` group?"
        ));
    }
    for (path, device) in &matching {
        log::info!(
            "watching {} ({})",
            path.display(),
            device.name().unwrap_or("?")
        );
    }

    let mut handles = Vec::new();
    for (path, device) in matching {
        handles.push(tokio::spawn(async move {
            if let Err(e) = watch_device(device, target).await {
                log::warn!("watch {}: {e:#}", path.display());
            }
        }));
    }
    for h in handles {
        let _ = h.await;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
async fn watch_device(device: evdev::Device, target: evdev::KeyCode) -> Result<()> {
    let mut stream = device.into_event_stream()?;
    loop {
        let ev = stream.next_event().await?;
        if ev.event_type() != evdev::EventType::KEY {
            continue;
        }
        if ev.code() != target.code() {
            continue;
        }
        match ev.value() {
            1 => {
                log::debug!("key down -> start");
                if let Err(e) = send_command_quiet("start").await {
                    log::warn!("start: {e:#}");
                }
            }
            0 => {
                log::debug!("key up -> stop");
                if let Err(e) = send_command_quiet("stop").await {
                    log::warn!("stop: {e:#}");
                }
            }
            _ => {} // value 2 = autorepeat, ignore
        }
    }
}

// send_command variant that doesn't print the server reply — the watcher fires
// many times per second and we don't want stdout spam.
pub(crate) async fn send_command_quiet(cmd: &str) -> Result<()> {
    let path = socket_path()?;
    let mut stream = UnixStream::connect(&path)
        .await
        .with_context(|| format!("daemon not running at {}", path.display()))?;
    stream.write_all(format!("{cmd}\n").as_bytes()).await?;
    stream.shutdown().await.ok();
    Ok(())
}

// ---------------------------------------------------------------------------
// set-key: interactively pick the PTT key and persist it as a systemd
// override. Handles two common friction points:
//   1. "what IS my right Cmd called to evdev?" — we report the canonical
//      name and the numeric code.
//   2. "does this key actually work end-to-end?" — we confirm both press
//      AND release events landed, so the user knows hold-to-talk will work.
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
async fn run_set_key(dry_run: bool, timeout_secs: u64) -> Result<()> {
    macos::run_set_key(dry_run, timeout_secs).await
}

#[cfg(target_os = "linux")]
async fn run_set_key(dry_run: bool, timeout_secs: u64) -> Result<()> {
    // Stop the running watcher so it doesn't intercept the test key-press.
    // Remember if it was running so we can restore state on error / dry-run.
    let watcher_was_active = watcher_is_active();
    if watcher_was_active {
        let _ = run_systemctl_user(&["stop", "utter-watcher.service"]);
    }

    let result = pick_key_and_maybe_save(dry_run, timeout_secs).await;

    // Reload unit files so any override.conf we just wrote is picked up.
    let _ = run_systemctl_user(&["daemon-reload"]);

    // Decide the watcher's final state:
    //   - dry-run: restore whatever we found it in.
    //   - real run + save succeeded: always activate. The user's explicit
    //     intent with `utter set-key` is "use this key from now on," so
    //     leaving the watcher stopped would be surprising — even if the
    //     user had stopped it manually before running set-key.
    //   - real run + detection failed: restore previous state.
    let should_activate = match (dry_run, &result) {
        (true, _) => watcher_was_active,
        (false, Ok(_)) => true,
        (false, Err(_)) => watcher_was_active,
    };
    let restarted = if should_activate {
        // restart (= stop-if-running then start) covers both "watcher is
        // stopped" and "already running under the old config" in one call.
        run_systemctl_user(&["restart", "utter-watcher.service"])
            .map(|s| s.success())
            .unwrap_or(false)
    } else {
        false
    };

    // Only report on non-dry-run saves — dry-run prints its own message
    // inside pick_key_and_maybe_save, and detection errors propagate via
    // `result` to the caller.
    if !dry_run {
        if let Ok(()) = &result {
            if restarted {
                println!("Watcher restarted with the new key — hold it to dictate.");
            } else if should_activate {
                println!(
                    "Saved, but `systemctl --user restart utter-watcher` failed — \
                     start it manually once you've sorted out whatever's wrong."
                );
            } else {
                // Can happen on dry-run + was-active=false, but dry-run is handled above.
                // This branch is only reached if we chose not to activate for some other reason.
                println!("Saved. Start the watcher with `systemctl --user start utter-watcher` to use the new key.");
            }
        }
    }

    result
}

#[cfg(target_os = "linux")]
async fn pick_key_and_maybe_save(dry_run: bool, timeout_secs: u64) -> Result<()> {
    // Enumerate anything that looks like a keyboard. KEY_A is present on
    // every real keyboard and absent on mice/touchpads/joysticks, so it's
    // a good discriminator that doesn't lock us to one modifier class.
    let devices: Vec<(std::path::PathBuf, evdev::Device)> = evdev::enumerate()
        .filter(|(_, d)| {
            d.supported_keys()
                .is_some_and(|k| k.contains(evdev::KeyCode::KEY_A))
        })
        .collect();

    if devices.is_empty() {
        return Err(anyhow!(
            "no readable keyboard devices found.\n\
             \n\
             Package install: the udev uaccess rule grants read access on \
             login — if you just installed, log out + back in, or run:\n\
               sudo udevadm control --reload-rules && sudo udevadm trigger --subsystem-match=input\n\
             \n\
             From-source install: check you're in the `input` group:\n\
               id | grep input\n\
             If not: sudo usermod -aG input \"$USER\" and log out + back in."
        ));
    }

    eprintln!(
        "Listening on {} keyboard device(s).\n\
         Press and hold the key you want to use for push-to-talk, then release it.\n\
         (Ctrl+C to cancel; timeout in {}s.)",
        devices.len(),
        timeout_secs
    );

    // One task per device; first press+release pair wins.
    let (tx, mut rx) = tokio::sync::mpsc::channel::<evdev::KeyCode>(1);
    let mut handles = Vec::new();
    for (_path, device) in devices {
        let tx = tx.clone();
        handles.push(tokio::spawn(async move {
            let _ = watch_first_press_release(device, tx).await;
        }));
    }
    drop(tx);

    let recv_result =
        tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), rx.recv()).await;
    for h in handles {
        h.abort();
    }

    let code = recv_result
        .map_err(|_| anyhow!("timed out — no key press + release captured"))?
        .ok_or_else(|| anyhow!("no key detected"))?;

    // Prefer the canonical short name when we have one (rightmeta, capslock,
    // f13, ...). Fall back to the raw numeric code for keys we don't have
    // an alias for — everything works at the evdev level regardless of
    // whether utter knows a short name for it.
    let name: String = canonical_name_for(code)
        .map(String::from)
        .unwrap_or_else(|| code.code().to_string());

    println!(
        "Detected: {name} (code {}). Press + release both captured — hold-to-talk will work.",
        code.code()
    );

    if dry_run {
        eprintln!("(--dry-run: not saving.)");
        return Ok(());
    }

    save_key_to_config(&name)?;
    println!("Saved key `{name}` to ~/.config/utter/config.toml.");
    Ok(())
}

/// Persist the chosen PTT key into the user's config file, preserving
/// whatever other values the file currently holds. Also removes a stale
/// pre-config-file `utter-watcher.service.d/override.conf` if present —
/// that file would otherwise shadow the new config-file key via
/// systemd's `ExecStart=` override.
#[cfg(target_os = "linux")]
fn save_key_to_config(key_name: &str) -> Result<()> {
    let path = Config::default_path()?;
    let env = config::utter_env_snapshot();
    let cfg = Config::load_or_migrate(&path, &env)?.with_key(key_name);
    cfg.save_to(&path)?;
    remove_stale_watcher_override();
    Ok(())
}

#[cfg(target_os = "linux")]
fn remove_stale_watcher_override() {
    let Some(config_dir) = dirs::config_dir() else { return; };
    let override_path = config_dir.join("systemd/user/utter-watcher.service.d/override.conf");
    if !override_path.exists() {
        return;
    }
    if let Err(e) = std::fs::remove_file(&override_path) {
        log::warn!("couldn't remove stale {}: {e:#}", override_path.display());
        return;
    }
    // Best-effort rmdir of the now-empty drop-in dir.
    if let Some(parent) = override_path.parent() {
        let _ = std::fs::remove_dir(parent);
    }
    log::info!("removed stale systemd drop-in at {}", override_path.display());
}

#[cfg(target_os = "linux")]
async fn watch_first_press_release(
    device: evdev::Device,
    tx: tokio::sync::mpsc::Sender<evdev::KeyCode>,
) -> Result<()> {
    let mut stream = device.into_event_stream()?;
    let mut pressed: Option<evdev::KeyCode> = None;
    loop {
        let ev = stream.next_event().await?;
        if ev.event_type() != evdev::EventType::KEY {
            continue;
        }
        let code = evdev::KeyCode::new(ev.code());
        // First key-down wins; release of the held key completes the test.
        // value 2 = autorepeat, ignored.
        match ev.value() {
            1 if pressed.is_none() => pressed = Some(code),
            0 if pressed == Some(code) => {
                let _ = tx.send(code).await;
                return Ok(());
            }
            _ => {}
        }
    }
}

#[cfg(target_os = "linux")]
fn watcher_is_active() -> bool {
    std::process::Command::new("systemctl")
        .args(["--user", "is-active", "--quiet", "utter-watcher.service"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(target_os = "linux")]
fn run_systemctl_user(args: &[&str]) -> std::io::Result<std::process::ExitStatus> {
    std::process::Command::new("systemctl")
        .arg("--user")
        .args(args)
        .status()
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::{
        canonical_name_for, cleanup_transcription, parse_key_name, selections_to_write,
        partial_wav_samples, Selection,
    };

    #[test]
    fn partial_wav_skips_header_and_trailing_byte() {
        let mut bytes = vec![0xAA; 44];
        bytes.extend_from_slice(&0i16.to_le_bytes());
        bytes.extend_from_slice(&i16::MAX.to_le_bytes());
        bytes.push(0x01);
        assert_eq!(partial_wav_samples(&bytes), vec![0.0, 1.0]);
    }

    #[test]
    fn partial_wav_header_only_is_empty() {
        assert!(partial_wav_samples(&[0u8; 30]).is_empty());
        assert!(partial_wav_samples(&[0u8; 44]).is_empty());
    }

    #[test]
    fn drops_fillers() {
        assert_eq!(cleanup_transcription("I uh went to the store"), "I went to the store");
        assert_eq!(cleanup_transcription("uh um er ah"), "");
        assert_eq!(cleanup_transcription("Hello, um, world"), "Hello, world");
    }

    #[test]
    fn collapses_partial_stutter_before_full_word() {
        assert_eq!(cleanup_transcription("wh wh wh what"), "what");
        assert_eq!(
            cleanup_transcription("I want to go to the wh wh wh whatever store"),
            "I want to go to the whatever store"
        );
        assert_eq!(cleanup_transcription("fri fri fri fri frictionless"), "frictionless");
    }

    #[test]
    fn collapses_triple_plus_word_repetition() {
        assert_eq!(cleanup_transcription("I I I think so"), "I think so");
        assert_eq!(cleanup_transcription("no no no no"), "no");
    }

    #[test]
    fn leaves_light_repetition_alone() {
        assert_eq!(cleanup_transcription("very very good"), "very very good");
        assert_eq!(cleanup_transcription("the the cat"), "the the cat");
    }

    #[test]
    fn preserves_contractions_and_case() {
        assert_eq!(cleanup_transcription("I don't know"), "I don't know");
        assert_eq!(cleanup_transcription("Hello, World."), "Hello, World.");
    }

    #[test]
    fn fixes_punctuation_spacing_around_dropped_fillers() {
        assert_eq!(cleanup_transcription("okay , uh , so"), "okay, so");
    }

    #[test]
    fn parse_key_name_resolves_named_aliases() {
        assert_eq!(parse_key_name("rightmeta").unwrap(), evdev::KeyCode::KEY_RIGHTMETA);
        assert_eq!(parse_key_name("leftmeta").unwrap(), evdev::KeyCode::KEY_LEFTMETA);
        assert_eq!(parse_key_name("capslock").unwrap(), evdev::KeyCode::KEY_CAPSLOCK);
        assert_eq!(parse_key_name("scrolllock").unwrap(), evdev::KeyCode::KEY_SCROLLLOCK);
        assert_eq!(parse_key_name("f13").unwrap(), evdev::KeyCode::KEY_F13);
        assert_eq!(parse_key_name("f24").unwrap(), evdev::KeyCode::KEY_F24);
        assert_eq!(parse_key_name("printscreen").unwrap(), evdev::KeyCode::KEY_SYSRQ);
        assert_eq!(parse_key_name("menu").unwrap(), evdev::KeyCode::KEY_COMPOSE);
    }

    #[test]
    fn parse_key_name_accepts_apple_and_synonym_aliases() {
        assert_eq!(parse_key_name("rightcmd").unwrap(), evdev::KeyCode::KEY_RIGHTMETA);
        assert_eq!(parse_key_name("rightcommand").unwrap(), evdev::KeyCode::KEY_RIGHTMETA);
        assert_eq!(parse_key_name("rightsuper").unwrap(), evdev::KeyCode::KEY_RIGHTMETA);
        assert_eq!(parse_key_name("leftoption").unwrap(), evdev::KeyCode::KEY_LEFTALT);
        assert_eq!(parse_key_name("rightcontrol").unwrap(), evdev::KeyCode::KEY_RIGHTCTRL);
        assert_eq!(parse_key_name("caps").unwrap(), evdev::KeyCode::KEY_CAPSLOCK);
        assert_eq!(parse_key_name("sysrq").unwrap(), evdev::KeyCode::KEY_SYSRQ);
        assert_eq!(parse_key_name("pgup").unwrap(), evdev::KeyCode::KEY_PAGEUP);
        assert_eq!(parse_key_name("page_down").unwrap(), evdev::KeyCode::KEY_PAGEDOWN);
    }

    #[test]
    fn parse_key_name_is_case_insensitive() {
        assert_eq!(parse_key_name("RIGHTMETA").unwrap(), evdev::KeyCode::KEY_RIGHTMETA);
        assert_eq!(parse_key_name("RightMeta").unwrap(), evdev::KeyCode::KEY_RIGHTMETA);
        assert_eq!(parse_key_name("F13").unwrap(), evdev::KeyCode::KEY_F13);
    }

    #[test]
    fn parse_key_name_strips_key_prefix() {
        assert_eq!(parse_key_name("KEY_RIGHTMETA").unwrap(), evdev::KeyCode::KEY_RIGHTMETA);
        assert_eq!(parse_key_name("key_capslock").unwrap(), evdev::KeyCode::KEY_CAPSLOCK);
        assert_eq!(parse_key_name("KEY_F24").unwrap(), evdev::KeyCode::KEY_F24);
    }

    #[test]
    fn parse_key_name_numeric_fallback() {
        // 125 = KEY_LEFTMETA in linux/input-event-codes.h
        assert_eq!(parse_key_name("125").unwrap().code(), 125);
        // 194 = KEY_F24
        assert_eq!(parse_key_name("194").unwrap(), evdev::KeyCode::KEY_F24);
        // Arbitrary code with no short name — still accepted.
        assert_eq!(parse_key_name("240").unwrap().code(), 240);
    }

    #[test]
    fn parse_key_name_rejects_unknown_input() {
        assert!(parse_key_name("").is_err());
        assert!(parse_key_name("not_a_real_key").is_err());
        assert!(parse_key_name("f99").is_err());
        // Out-of-range for u16 falls through to the error path.
        assert!(parse_key_name("99999999").is_err());
    }

    #[test]
    fn canonical_name_roundtrips_through_parse_key_name() {
        // Every code with a canonical name should parse back to the same code.
        let codes = [
            evdev::KeyCode::KEY_RIGHTMETA,
            evdev::KeyCode::KEY_LEFTMETA,
            evdev::KeyCode::KEY_RIGHTCTRL,
            evdev::KeyCode::KEY_LEFTCTRL,
            evdev::KeyCode::KEY_RIGHTALT,
            evdev::KeyCode::KEY_LEFTALT,
            evdev::KeyCode::KEY_RIGHTSHIFT,
            evdev::KeyCode::KEY_LEFTSHIFT,
            evdev::KeyCode::KEY_CAPSLOCK,
            evdev::KeyCode::KEY_SCROLLLOCK,
            evdev::KeyCode::KEY_NUMLOCK,
            evdev::KeyCode::KEY_PAUSE,
            evdev::KeyCode::KEY_SYSRQ,
            evdev::KeyCode::KEY_INSERT,
            evdev::KeyCode::KEY_COMPOSE,
            evdev::KeyCode::KEY_HOME,
            evdev::KeyCode::KEY_END,
            evdev::KeyCode::KEY_PAGEUP,
            evdev::KeyCode::KEY_PAGEDOWN,
            evdev::KeyCode::KEY_F1,
            evdev::KeyCode::KEY_F12,
            evdev::KeyCode::KEY_F20,
            evdev::KeyCode::KEY_F24,
        ];
        for code in codes {
            let name = canonical_name_for(code)
                .unwrap_or_else(|| panic!("no canonical name for {code:?}"));
            let parsed = parse_key_name(name)
                .unwrap_or_else(|e| panic!("roundtrip failed for {name}: {e}"));
            assert_eq!(parsed, code, "roundtrip mismatch for {name}");
        }
    }

    #[test]
    fn canonical_name_absent_for_plain_letters() {
        // Letter keys aren't plausible PTT picks; we deliberately don't
        // assign canonical names and the caller falls back to the numeric
        // code instead.
        assert!(canonical_name_for(evdev::KeyCode::KEY_A).is_none());
        assert!(canonical_name_for(evdev::KeyCode::KEY_SPACE).is_none());
    }

    #[test]
    fn selections_default_to_primary_only() {
        assert_eq!(selections_to_write(false), &[Selection::Primary]);
    }

    #[test]
    fn selections_write_both_when_also_clipboard() {
        assert_eq!(
            selections_to_write(true),
            &[Selection::Primary, Selection::Clipboard]
        );
    }

}
