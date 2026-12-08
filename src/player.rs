use crate::yt::{self, Tools};
use eframe::egui;
use serde_json::{Value, json};
use std::io::{self, BufRead, BufReader};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const POLL_EVERY: Duration = Duration::from_millis(250);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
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
    child: Child,
    pipe: String,
}

impl Mpv {
    fn spawn(tools: &Tools, url: &str, volume: f64, paused: bool, extra: &[&str]) -> Result<Self, String> {
        let mpv = tools.mpv.as_ref().ok_or("mpv isn't installed")?;
        let pipe = pipe_path(NEXT_SESSION.fetch_add(1, Ordering::Relaxed));
        let mut cmd = Command::new(mpv);
        cmd.args(mpv_args(url, &pipe, volume, paused, tools.ytdl_hook_args())).args(extra);
        yt::prepare_child(&mut cmd);
        let child = cmd.spawn().map_err(|e| format!("Couldn't start mpv: {e}"))?;
        Ok(Self { child, pipe })
    }

    fn running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

impl Drop for Mpv {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        #[cfg(unix)]
        let _ = std::fs::remove_file(&self.pipe);
    }
}

/// A paused mpv that has already resolved, waited out and buffered a stream.
struct Preload {
    url: String,
    mpv: Mpv,
    started: Instant,
}

impl Preload {
    fn serves(&self, url: &str) -> bool {
        self.url == url && self.started.elapsed() < PRELOAD_FOR
    }
}

pub struct Player {
    mpv: Option<Mpv>,
    tx: Option<mpsc::Sender<Control>>,
    status: Arc<Mutex<Status>>,
    volume: f64,
    preload: Option<Preload>,
}

impl Player {
    pub fn new() -> Self {
        Self { mpv: None, tx: None, status: Arc::default(), volume: 80.0, preload: None }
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
        self.preload = Mpv::spawn(tools, url, self.volume, true, &[]).ok().map(|mpv| Preload {
            url: url.to_owned(),
            mpv,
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
            .filter(|p| extra.is_empty() && p.serves(url))
            .map(|p| p.mpv)
            .and_then(|mut mpv| mpv.running().then_some(mpv));
        self.stop();
        let (tx, rx) = mpsc::channel();
        let mpv = match preloaded {
            Some(mpv) => {
                let _ = tx.send(Control::SetVolume(self.volume));
                let _ = tx.send(Control::Resume);
                mpv
            }
            None => Mpv::spawn(tools, url, self.volume, false, extra)?,
        };

        let status = Arc::new(Mutex::new(Status { volume: self.volume, ..Default::default() }));
        let (pipe, thread_status, ctx) = (mpv.pipe.clone(), status.clone(), ctx.clone());
        std::thread::spawn(move || run_ipc(&pipe, rx, thread_status, ctx));

        self.mpv = Some(mpv);
        self.tx = Some(tx);
        self.status = status;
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
        if let Some(tx) = &self.tx {
            let _ = tx.send(control);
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
        let exit = self.mpv.as_mut()?.child.try_wait().ok()??;
        self.mpv = None;
        self.tx = None;
        Some(exit.success())
    }

    pub fn stop(&mut self) {
        self.tx = None;
        self.mpv = None;
        self.preload = None;
    }
}

/// Network settings for flaky or filtered connections (e.g. corporate proxies): drop a stalled
/// connection after 10 s instead of mpv's default 60 s, reconnect automatically, and refill a few
/// seconds of buffer after a stall so playback doesn't stutter on and off.
const NETWORK_ARGS: [&str; 5] = [
    "--network-timeout=10",
    "--stream-lavf-o=reconnect=1,reconnect_streamed=1,reconnect_on_network_error=1,reconnect_delay_max=5",
    // YouTube throttles any single request over 10 MiB to ~11 KB/s, below the audio bitrate.
    "--stream-lavf-o-append=request_size=10485760",
    "--cache=yes",
    "--cache-pause-wait=3",
];

fn mpv_args(url: &str, pipe: &str, volume: f64, paused: bool, ytdl_hook: Option<String>) -> Vec<String> {
    let mut args: Vec<String> = [
        url,
        "--no-video",
        "--sid=no",
        "--force-window=no",
        "--idle=no",
        "--no-terminal",
        "--ytdl-format=bestaudio/best",
    ]
    .map(str::to_owned)
    .into();
    args.extend(NETWORK_ARGS.map(str::to_owned));
    args.push(format!("--input-ipc-server={pipe}"));
    args.push(format!("--volume={volume}"));
    if paused {
        // Caps what an unplayed preload downloads (mpv defaults to 150 MiB); still ~15 min of audio once playing.
        args.extend(["--pause", "--demuxer-max-bytes=16MiB"].map(str::to_owned));
    }
    args.extend(ytdl_hook);
    args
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

fn run_ipc(path: &str, rx: mpsc::Receiver<Control>, status: Arc<Mutex<Status>>, ctx: egui::Context) {
    let started = Instant::now();
    let stream = loop {
        match connect(path) {
            Ok(s) => break s,
            Err(_) if started.elapsed() < CONNECT_TIMEOUT => std::thread::sleep(Duration::from_millis(40)),
            Err(_) => return,
        }
    };
    let mut conn = Ipc { reader: BufReader::new(stream), next_id: 0 };

    loop {
        loop {
            let command = match rx.try_recv() {
                Ok(Control::TogglePause) => json!(["cycle", "pause"]),
                Ok(Control::SeekTo(t)) => json!(["seek", t, "absolute"]),
                Ok(Control::SetVolume(v)) => json!(["set_property", "volume", v]),
                Ok(Control::Resume) => json!(["set_property", "pause", false]),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return,
            };
            if conn.request(command).is_err() {
                return;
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
            Ok(s) => *status.lock().unwrap() = s,
            Err(_) => {
                ctx.request_repaint();
                return;
            }
        }
        ctx.request_repaint();
        std::thread::sleep(POLL_EVERY);
    }
}

struct Ipc<S> {
    reader: BufReader<S>,
    next_id: u64,
}

impl<S: io::Read + io::Write> Ipc<S> {
    fn request(&mut self, command: Value) -> io::Result<Value> {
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
            if reply.get("request_id").and_then(Value::as_u64) == Some(id) {
                return Ok(reply.get("data").cloned().unwrap_or(Value::Null));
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
    fn ipc_request_skips_events_and_other_replies() {
        let fake = FakeMpv::replying(&[
            r#"{"event":"playback-restart"}"#,
            "not json",
            r#"{"data":1.0,"request_id":7,"error":"success"}"#,
            r#"{"data":42.5,"request_id":1,"error":"success"}"#,
        ]);
        let mut ipc = Ipc { reader: BufReader::new(fake), next_id: 0 };

        let data = ipc.request(json!(["get_property", "volume"])).unwrap();

        assert_eq!(data, json!(42.5));
        assert_eq!(
            String::from_utf8(ipc.reader.get_ref().sent.clone()).unwrap(),
            "{\"command\":[\"get_property\",\"volume\"],\"request_id\":1}\n"
        );
    }

    #[test]
    fn ipc_request_treats_missing_data_as_null() {
        let fake = FakeMpv::replying(&[r#"{"request_id":1,"error":"property unavailable"}"#]);
        let mut ipc = Ipc { reader: BufReader::new(fake), next_id: 0 };
        assert_eq!(ipc.request(json!(["get_property", "time-pos"])).unwrap(), Value::Null);
    }

    #[test]
    fn ipc_request_fails_when_mpv_goes_away() {
        let mut ipc = Ipc { reader: BufReader::new(FakeMpv::replying(&[])), next_id: 0 };
        let err = ipc.request(json!(["cycle", "pause"])).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn mpv_is_launched_audio_only() {
        let args =
            mpv_args("https://youtu.be/x", "PIPE", 80.0, false, Some("--script-opts=ytdl_hook-ytdl_path=Y".into()));
        assert_eq!(
            args,
            [
                "https://youtu.be/x",
                "--no-video",
                "--sid=no",
                "--force-window=no",
                "--idle=no",
                "--no-terminal",
                "--ytdl-format=bestaudio/best",
                "--network-timeout=10",
                "--stream-lavf-o=reconnect=1,reconnect_streamed=1,reconnect_on_network_error=1,reconnect_delay_max=5",
                "--stream-lavf-o-append=request_size=10485760",
                "--cache=yes",
                "--cache-pause-wait=3",
                "--input-ipc-server=PIPE",
                "--volume=80",
                "--script-opts=ytdl_hook-ytdl_path=Y",
            ]
        );
        assert_eq!(mpv_args("u", "p", 35.5, false, None).last().unwrap(), "--volume=35.5");
    }

    #[test]
    fn preloads_start_paused_with_a_small_buffer() {
        let plain = mpv_args("u", "p", 35.5, false, None);
        let args = mpv_args("u", "p", 35.5, true, Some("HOOK".into()));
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
