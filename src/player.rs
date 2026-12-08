use crate::awake::Awake;
use crate::yt::{self, Tools};
use eframe::egui;
use serde_json::{Value, json};
use std::io::{self, BufRead, BufReader};
use std::process::{Child, Command, ExitStatus};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const POLL_EVERY: Duration = Duration::from_millis(250);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const QUIT_TIMEOUT: Duration = Duration::from_secs(5);
// Comfortably inside YouTube's ~6 hour stream URL expiry.
const PRELOAD_FOR: Duration = Duration::from_secs(60 * 60);

static NEXT_SESSION: AtomicU32 = AtomicU32::new(1);

#[derive(Clone, Debug, Default)]
pub struct Status {
    pub position: Option<f64>,
    pub duration: Option<f64>,
    pub paused: bool,
    pub volume: f64,
    /// mpv paused itself to wait for more data.
    pub buffering: bool,
}

pub enum Control {
    TogglePause,
    SeekTo(f64),
    SetVolume(f64),
    Resume,
}

struct Mpv {
    child: Arc<Mutex<Child>>,
    pipe: String,
}

impl Mpv {
    fn spawn(tools: &Tools, volume: f64, paused: bool, extra: &[&str]) -> Result<Self, String> {
        let mpv = tools.mpv.as_ref().ok_or("mpv isn't installed")?;
        let pipe = pipe_path(NEXT_SESSION.fetch_add(1, Ordering::Relaxed));
        let mut cmd = Command::new(mpv);
        cmd.args(mpv_args(&pipe, volume, paused, tools.ytdl_hook_args())).args(extra);
        yt::prepare_child(&mut cmd);
        let child = cmd.spawn().map_err(|e| format!("Couldn't start mpv: {e}"))?;
        Ok(Self { child: Arc::new(Mutex::new(child)), pipe })
    }

    fn exit(&self) -> Option<ExitStatus> {
        exit_status(&self.child)
    }
}

fn exit_status(child: &Mutex<Child>) -> Option<ExitStatus> {
    child.lock().unwrap().try_wait().ok().flatten()
}

fn reap(child: &Mutex<Child>) {
    let mut child = child.lock().unwrap();
    let _ = child.kill();
    let _ = child.wait();
}

impl Drop for Mpv {
    fn drop(&mut self) {
        reap(&self.child);
        #[cfg(unix)]
        let _ = std::fs::remove_file(&self.pipe);
    }
}

struct Session {
    mpv: Mpv,
    tx: mpsc::Sender<Control>,
    status: Arc<Mutex<Status>>,
    repaint: Arc<OnceLock<egui::Context>>,
}

impl Session {
    fn start(tools: &Tools, url: &str, volume: f64, paused: bool, extra: &[&str]) -> Result<Self, String> {
        let mpv = Mpv::spawn(tools, volume, paused, extra)?;
        let (tx, rx) = mpsc::channel();
        let status = Arc::new(Mutex::new(Status { volume, paused, ..Default::default() }));
        let repaint = Arc::new(OnceLock::new());
        let worker = Worker {
            pipe: mpv.pipe.clone(),
            url: url.to_owned(),
            child: Arc::clone(&mpv.child),
            status: Arc::clone(&status),
            repaint: Arc::clone(&repaint),
        };
        std::thread::spawn(move || worker.run(rx));
        Ok(Self { mpv, tx, status, repaint })
    }
}

/// A paused mpv that has already looked up and buffered a song.
struct Preload {
    url: String,
    session: Session,
    started: Instant,
}

impl Preload {
    fn serves(&self, url: &str) -> bool {
        self.url == url && self.started.elapsed() < PRELOAD_FOR
    }
}

pub struct Player {
    session: Option<Session>,
    status: Arc<Mutex<Status>>,
    volume: f64,
    preload: Option<Preload>,
    awake: Option<Awake>,
}

impl Player {
    pub fn new() -> Self {
        Self { session: None, status: Arc::default(), volume: 80.0, preload: None, awake: None }
    }

    /// Best effort: errors surface when the video is actually played. `None` drops any preload.
    pub fn preload(&mut self, tools: &Tools, url: Option<&str>) {
        let Some(url) = url else {
            self.preload = None;
            return;
        };
        if self.preload.as_ref().is_some_and(|p| p.serves(url)) {
            return;
        }
        self.preload = Session::start(tools, url, self.volume, true, &[]).ok().map(|session| Preload {
            url: url.to_owned(),
            session,
            started: Instant::now(),
        });
    }

    pub fn play_audio(&mut self, tools: &Tools, url: &str, ctx: &egui::Context) -> Result<(), String> {
        self.start(tools, url, ctx, &[])
    }

    /// Plays with audio output disabled, for `--diagnose`: everything else matches real playback.
    pub fn play_silently(&mut self, tools: &Tools, url: &str, ctx: &egui::Context) -> Result<(), String> {
        self.start(tools, url, ctx, &["--ao=null"])
    }

    fn start(&mut self, tools: &Tools, url: &str, ctx: &egui::Context, extra: &[&str]) -> Result<(), String> {
        let preloaded = self
            .preload
            .take()
            .filter(|p| extra.is_empty() && p.serves(url) && p.session.mpv.exit().is_none())
            .map(|p| p.session);
        self.stop();
        let promoted = preloaded.is_some();
        let session = match preloaded {
            Some(session) => session,
            None => Session::start(tools, url, self.volume, false, extra)?,
        };
        let _ = session.repaint.set(ctx.clone());
        self.status = Arc::clone(&session.status);
        self.session = Some(session);
        self.awake = Some(Awake::new());
        if promoted {
            self.send(Control::SetVolume(self.volume));
            self.send(Control::Resume);
        }
        Ok(())
    }

    pub fn send(&mut self, control: Control) {
        {
            let mut s = self.status.lock().unwrap();
            match control {
                Control::TogglePause => s.paused = !s.paused,
                Control::SeekTo(t) => s.position = Some(t),
                Control::SetVolume(v) => {
                    s.volume = v;
                    self.volume = v;
                }
                Control::Resume => s.paused = false,
            }
        }
        if let Some(session) = &self.session {
            let _ = session.tx.send(control);
        }
    }

    pub fn status(&self) -> Status {
        self.status.lock().unwrap().clone()
    }

    pub fn volume(&self) -> f64 {
        self.volume
    }

    /// `Some(true)` when the track played to the end, `Some(false)` when mpv failed.
    pub fn poll_finished(&mut self) -> Option<bool> {
        let exit = self.session.as_ref()?.mpv.exit()?;
        self.session = None;
        self.awake = None;
        Some(exit.success())
    }

    pub fn stop(&mut self) {
        self.session = None;
        self.preload = None;
        self.awake = None;
    }
}

/// Network settings for flaky or filtered connections (e.g. corporate proxies): drop a stalled
/// connection after 10 s instead of mpv's default 60 s, reconnect automatically, and refill a few
/// seconds of buffer after a stall so playback doesn't stutter on and off.
const NETWORK_ARGS: [&str; 4] = [
    "--network-timeout=10",
    "--stream-lavf-o=reconnect=1,reconnect_streamed=1,reconnect_on_network_error=1,reconnect_delay_max=5",
    "--cache=yes",
    "--cache-pause-wait=3",
];

// YouTube throttles any single request over 10 MiB to ~11-16 KB/s, below the audio bitrate.
const MAX_REQUEST: u64 = 10 * 1024 * 1024;

fn mpv_args(pipe: &str, volume: f64, paused: bool, ytdl_hook: Option<String>) -> Vec<String> {
    let mut args: Vec<String> = [
        "--no-video",
        "--sid=no",
        "--force-window=no",
        // Never exits on its own; the session thread quits it when the song ends, so exit still means "finished".
        "--idle=yes",
        "--no-terminal",
        "--ytdl-format=bestaudio/best",
        // Stream links play directly; yt-dlp can't resolve them, so a failed one mustn't be retried through it.
        "--script-opts-append=ytdl_hook-exclude=googlevideo",
    ]
    .map(str::to_owned)
    .into();
    args.push(format!("--ytdl-raw-options-append=extractor-args={}", yt::YTDLP_CLIENTS));
    args.extend(NETWORK_ARGS.map(str::to_owned));
    args.push(format!("--stream-lavf-o-append=request_size={MAX_REQUEST}"));
    args.push(format!("--input-ipc-server={pipe}"));
    args.push(format!("--volume={volume}"));
    if paused {
        // Caps what an unplayed preload downloads (mpv defaults to 150 MiB); still ~15 min of audio once playing.
        args.extend(["--pause", "--demuxer-max-bytes=16MiB"].map(str::to_owned));
    }
    args.extend(ytdl_hook);
    args
}

const PLAYED: i32 = 0;
// mpv's own exit code for "nothing could be played".
const FAILED: i32 = 2;

#[derive(Debug, PartialEq)]
enum Next {
    Wait,
    Load(String),
    Quit(i32),
}

struct Playback {
    fallback: Option<String>,
}

impl Playback {
    fn on_event(&mut self, event: &Value) -> Next {
        match event.get("event").and_then(Value::as_str) {
            Some("file-loaded") => {
                self.fallback = None;
                Next::Wait
            }
            Some("end-file") => match event.get("reason").and_then(Value::as_str) {
                Some("eof") => Next::Quit(PLAYED),
                Some("error") => self.fallback.take().map_or(Next::Quit(FAILED), Next::Load),
                _ => Next::Wait,
            },
            _ => Next::Wait,
        }
    }
}

#[cfg(windows)]
fn pipe_path(session: u32) -> String {
    format!(r"\\.\pipe\fastyt-{}-{session}", std::process::id())
}

#[cfg(windows)]
fn connect(path: &str) -> io::Result<std::fs::File> {
    std::fs::OpenOptions::new().read(true).write(true).open(path)
}

#[cfg(unix)]
fn pipe_path(session: u32) -> String {
    std::env::temp_dir().join(format!("fastyt-{}-{session}.sock", std::process::id())).to_string_lossy().into_owned()
}

#[cfg(unix)]
fn connect(path: &str) -> io::Result<std::os::unix::net::UnixStream> {
    std::os::unix::net::UnixStream::connect(path)
}

struct Worker {
    pipe: String,
    url: String,
    child: Arc<Mutex<Child>>,
    status: Arc<Mutex<Status>>,
    repaint: Arc<OnceLock<egui::Context>>,
}

enum End {
    Quit,
    Stop,
}

impl Worker {
    fn run(self, rx: mpsc::Receiver<Control>) {
        if let End::Quit = self.play(&rx) {
            let deadline = Instant::now() + QUIT_TIMEOUT;
            while !self.gone() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        // Reap before waking the app: if it looked while mpv was still exiting, it would see a
        // running player and go back to sleep.
        reap(&self.child);
        self.notify();
    }

    fn notify(&self) {
        if let Some(ctx) = self.repaint.get() {
            ctx.request_repaint();
        }
    }

    fn gone(&self) -> bool {
        exit_status(&self.child).is_some()
    }

    fn play(&self, rx: &mpsc::Receiver<Control>) -> End {
        let id = yt::video_id(&self.url);
        let watch = match id {
            Some(id) => yt::watch_url(id),
            None if self.url.starts_with("https://") => self.url.clone(),
            None => return End::Stop,
        };
        if self.gone() {
            return End::Stop;
        }
        let direct = id.and_then(|id| yt::stream_url(id).ok());
        let (initial, mut playback) = match direct {
            Some(stream) => (stream, Playback { fallback: Some(watch) }),
            None => (watch, Playback { fallback: None }),
        };

        let started = Instant::now();
        let stream = loop {
            if self.gone() {
                return End::Stop;
            }
            match connect(&self.pipe) {
                Ok(s) => break s,
                Err(_) if started.elapsed() < CONNECT_TIMEOUT => std::thread::sleep(Duration::from_millis(40)),
                Err(_) => return End::Stop,
            }
        };
        let mut conn = Ipc::new(stream);
        // mpv 0.42+ downloads with libcurl, which ignores `request_size`. Set over IPC because older
        // mpv refuses to start on an unknown option but only rejects an unknown property.
        let _ = conn.request(json!(["set_property", "curl-max-request-size", MAX_REQUEST]));
        if conn.command(json!(["loadfile", initial])).is_err() {
            return End::Stop;
        }

        loop {
            let received = match rx.recv_timeout(POLL_EVERY) {
                Ok(control) => Some(control),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return End::Stop,
            };
            for control in received.into_iter().chain(rx.try_iter()) {
                let command = match control {
                    Control::TogglePause => json!(["cycle", "pause"]),
                    Control::SeekTo(t) => json!(["seek", t, "absolute"]),
                    Control::SetVolume(v) => json!(["set_property", "volume", v]),
                    Control::Resume => json!(["set_property", "pause", false]),
                };
                if conn.request(command).is_err() {
                    return End::Stop;
                }
            }

            let polled = (|| -> io::Result<Status> {
                Ok(Status {
                    position: conn.request(json!(["get_property", "time-pos"]))?.as_f64(),
                    duration: conn.request(json!(["get_property", "duration"]))?.as_f64(),
                    paused: conn.request(json!(["get_property", "pause"]))?.as_bool().unwrap_or(false),
                    volume: conn.request(json!(["get_property", "volume"]))?.as_f64().unwrap_or(80.0),
                    buffering: conn.request(json!(["get_property", "paused-for-cache"]))?.as_bool().unwrap_or(false),
                })
            })();
            match polled {
                Ok(s) => *self.status.lock().unwrap() = s,
                Err(_) => return End::Stop,
            }

            for event in std::mem::take(&mut conn.events) {
                match playback.on_event(&event) {
                    Next::Wait => {}
                    Next::Load(url) => {
                        if conn.command(json!(["loadfile", url])).is_err() {
                            return End::Stop;
                        }
                    }
                    Next::Quit(code) => {
                        let _ = conn.request(json!(["quit", code]));
                        return End::Quit;
                    }
                }
            }
            self.notify();
        }
    }
}

struct Ipc<S> {
    reader: BufReader<S>,
    next_id: u64,
    events: Vec<Value>,
}

impl<S: io::Read + io::Write> Ipc<S> {
    fn new(stream: S) -> Self {
        Self { reader: BufReader::new(stream), next_id: 0, events: Vec::new() }
    }

    fn request(&mut self, command: Value) -> io::Result<Value> {
        Ok(self.reply(command)?.get("data").cloned().unwrap_or(Value::Null))
    }

    /// Fails when mpv rejects the command, unlike `request`, where errors such as an unavailable property are normal.
    fn command(&mut self, command: Value) -> io::Result<()> {
        match self.reply(command)?.get("error").and_then(Value::as_str) {
            Some("success") => Ok(()),
            error => Err(io::Error::other(format!("mpv rejected the command: {}", error.unwrap_or("no error field")))),
        }
    }

    fn reply(&mut self, command: Value) -> io::Result<Value> {
        self.next_id += 1;
        let id = self.next_id;
        let stream = self.reader.get_mut();
        writeln!(stream, "{}", json!({ "command": command, "request_id": id }))?;
        stream.flush()?;
        let mut line = String::new();
        loop {
            line.clear();
            if self.reader.read_line(&mut line)? == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            let Ok(reply) = serde_json::from_str::<Value>(&line) else { continue };
            if reply.get("event").is_some() {
                self.events.push(reply);
            } else if reply.get("request_id").and_then(Value::as_u64) == Some(id) {
                return Ok(reply);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Read, Write};

    struct FakeMpv {
        replies: Cursor<Vec<u8>>,
        sent: Vec<u8>,
    }

    impl FakeMpv {
        fn replying(lines: &[&str]) -> Self {
            let replies = lines.iter().map(|l| format!("{l}\n")).collect::<String>();
            Self { replies: Cursor::new(replies.into_bytes()), sent: Vec::new() }
        }
    }

    impl Read for FakeMpv {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.replies.read(buf)
        }
    }

    impl Write for FakeMpv {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.sent.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn ipc_request_keeps_events_and_skips_other_replies() {
        let fake = FakeMpv::replying(&[
            r#"{"event":"playback-restart"}"#,
            "not json",
            r#"{"data":1.0,"request_id":7,"error":"success"}"#,
            r#"{"data":42.5,"request_id":1,"error":"success"}"#,
        ]);
        let mut ipc = Ipc::new(fake);

        let data = ipc.request(json!(["get_property", "volume"])).unwrap();

        assert_eq!(data, json!(42.5));
        assert_eq!(ipc.events, [json!({"event": "playback-restart"})]);
        assert_eq!(
            String::from_utf8(ipc.reader.get_ref().sent.clone()).unwrap(),
            "{\"command\":[\"get_property\",\"volume\"],\"request_id\":1}\n"
        );
    }

    #[test]
    fn ipc_request_treats_missing_data_as_null() {
        let mut ipc = Ipc::new(FakeMpv::replying(&[r#"{"request_id":1,"error":"property unavailable"}"#]));
        assert_eq!(ipc.request(json!(["get_property", "time-pos"])).unwrap(), Value::Null);
    }

    #[test]
    fn ipc_request_fails_when_mpv_goes_away() {
        let mut ipc = Ipc::new(FakeMpv::replying(&[]));
        let err = ipc.request(json!(["cycle", "pause"])).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn ipc_command_fails_when_mpv_rejects_it() {
        let mut ipc = Ipc::new(FakeMpv::replying(&[
            r#"{"request_id":1,"error":"success"}"#,
            r#"{"request_id":2,"error":"invalid parameter"}"#,
        ]));
        assert!(ipc.command(json!(["loadfile", "https://a"])).is_ok());
        let err = ipc.command(json!(["loadfile", 3])).unwrap_err();
        assert_eq!(err.to_string(), "mpv rejected the command: invalid parameter");
    }

    fn event(name: &str, reason: Option<&str>) -> Value {
        match reason {
            Some(reason) => json!({ "event": name, "reason": reason }),
            None => json!({ "event": name }),
        }
    }

    #[test]
    fn direct_stream_plays_to_the_end() {
        let mut playback = Playback { fallback: Some("watch".into()) };
        assert_eq!(playback.on_event(&event("start-file", None)), Next::Wait);
        assert_eq!(playback.on_event(&event("file-loaded", None)), Next::Wait);
        assert_eq!(playback.on_event(&event("end-file", Some("eof"))), Next::Quit(PLAYED));
    }

    #[test]
    fn direct_stream_that_fails_to_load_falls_back_once() {
        let mut playback = Playback { fallback: Some("watch".into()) };
        assert_eq!(playback.on_event(&event("end-file", Some("error"))), Next::Load("watch".into()));
        assert_eq!(playback.on_event(&event("file-loaded", None)), Next::Wait);
        assert_eq!(playback.on_event(&event("end-file", Some("eof"))), Next::Quit(PLAYED));
    }

    #[test]
    fn errors_after_loading_or_without_a_fallback_end_playback() {
        let mut playback = Playback { fallback: Some("watch".into()) };
        assert_eq!(playback.on_event(&event("file-loaded", None)), Next::Wait);
        assert_eq!(playback.on_event(&event("end-file", Some("error"))), Next::Quit(FAILED));

        let mut playback = Playback { fallback: None };
        assert_eq!(playback.on_event(&event("end-file", Some("stop"))), Next::Wait);
        assert_eq!(playback.on_event(&event("end-file", Some("error"))), Next::Quit(FAILED));
    }

    #[test]
    fn mpv_is_launched_audio_only() {
        let args = mpv_args("PIPE", 80.0, false, Some("--script-opts-append=ytdl_hook-ytdl_path=Y".into()));
        assert_eq!(
            args,
            [
                "--no-video",
                "--sid=no",
                "--force-window=no",
                "--idle=yes",
                "--no-terminal",
                "--ytdl-format=bestaudio/best",
                "--script-opts-append=ytdl_hook-exclude=googlevideo",
                "--ytdl-raw-options-append=extractor-args=youtube:player_client=visionos,default",
                "--network-timeout=10",
                "--stream-lavf-o=reconnect=1,reconnect_streamed=1,reconnect_on_network_error=1,reconnect_delay_max=5",
                "--cache=yes",
                "--cache-pause-wait=3",
                "--stream-lavf-o-append=request_size=10485760",
                "--input-ipc-server=PIPE",
                "--volume=80",
                "--script-opts-append=ytdl_hook-ytdl_path=Y",
            ]
        );
        assert_eq!(mpv_args("p", 35.5, false, None).last().unwrap(), "--volume=35.5");
    }

    #[test]
    fn preloads_start_paused_with_a_small_buffer() {
        let plain = mpv_args("p", 35.5, false, None);
        let args = mpv_args("p", 35.5, true, Some("HOOK".into()));
        assert_eq!(args[..plain.len()], plain);
        assert_eq!(args[plain.len()..], ["--pause", "--demuxer-max-bytes=16MiB", "HOOK"]);
    }

    #[test]
    fn controls_update_status_immediately_without_mpv() {
        let mut player = Player::new();
        assert_eq!(player.poll_finished(), None);

        player.send(Control::TogglePause);
        player.send(Control::SeekTo(12.0));
        player.send(Control::SetVolume(30.0));

        let s = player.status();
        assert!(s.paused);
        assert_eq!(s.position, Some(12.0));
        assert_eq!(s.volume, 30.0);
        assert_eq!(player.volume(), 30.0);
    }
}
