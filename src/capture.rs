//! Capture engine: FFmpeg as a child process (ddagrab, or gfxcapture while a game runs),
//! segment buffer and clip creation.
//!
//! FFmpeg continuously writes segments of about 1 second (MPEG-TS) into a temporary
//! folder. On a hotkey the latest segments are joined into an MP4 without re-encoding.

use crate::audio::{AudioFormat, AudioHandle, Source};
use crate::config::Quality;
use crate::game::{self, GameMode};
use std::collections::VecDeque;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command as Proc, Output, Stdio};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use windows::core::PCWSTR;
use windows::Win32::Devices::Display::{
    DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QueryDisplayConfig,
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
    DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SOURCE_DEVICE_NAME,
    DISPLAYCONFIG_TARGET_DEVICE_NAME, QDC_ONLY_ACTIVE_PATHS,
};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITORINFO};
use windows::Win32::System::Threading::{SetPriorityClass, ABOVE_NORMAL_PRIORITY_CLASS};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// Extra retention time of the segments in seconds.
pub const RESERVE_SECS: u64 = 10;
const STARTUP_CHECK: Duration = Duration::from_millis(2200);

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct MonitorInfo {
    /// Output index (output_idx for ddagrab).
    pub index: u32,
    /// Windows monitor handle (HMONITOR), for gfxcapture.
    pub handle: usize,
    /// Top left corner on the virtual desktop.
    pub x: i32,
    pub y: i32,
    /// Windows name, e.g. \\.\DISPLAY1
    pub name: String,
    /// Monitor name from EDID, e.g. "LG ULTRAGEAR". May be empty.
    pub friendly: String,
    pub width: i32,
    pub height: i32,
    pub primary: bool,
}

impl MonitorInfo {
    /// Display name: the monitor's own name, otherwise the Windows display name.
    pub fn short_name(&self) -> String {
        if self.friendly.trim().is_empty() {
            self.name.trim_start_matches(r"\\.\").to_string()
        } else {
            self.friendly.trim().to_string()
        }
    }

    pub fn label(&self) -> String {
        let mut s = format!("{}  |  {}x{}", self.short_name(), self.width, self.height);
        if self.primary {
            s.push_str("  |  Primär");
        }
        s
    }
}

#[derive(Clone, Debug)]
pub struct Settings {
    pub ffmpeg: PathBuf,
    pub monitor_index: u32,
    pub fps: u32,
    pub scale_height: u32,
    pub quality: Quality,
    pub audio_system: bool,
    pub audio_all_devices: bool,
    pub audio_mic: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum RecState {
    Stopped,
    Starting,
    /// FFmpeg was interrupted (e.g. desktop duplication lost), a new attempt is running.
    Reconnecting,
    /// The user paused the capture. The buffer stays and clips can still be saved from it.
    Paused,
    Running { encoder: String },
    Error(String),
}

pub enum Command {
    /// Start (or restart) the capture.
    Start(Settings),
    Stop,
    /// Pause the capture without losing the buffer.
    Pause,
    Resume,
    /// Update the output folder and the retention time.
    Configure {
        output_dir: PathBuf,
        retention_secs: u64,
    },
    Save {
        slot: usize,
        duration: u32,
    },
    Shutdown,
}

pub enum Event {
    State(RecState),
    /// A problem that does not stop the capture (e.g. the microphone is blocked).
    Notice(String),
    /// A save was requested and is running now: the notification must not wait for the result.
    SaveStarted {
        slot: usize,
        duration: u32,
    },
    Saved {
        slot: usize,
        path: PathBuf,
        got_secs: u32,
        wanted_secs: u32,
        partial: bool,
    },
    SaveFailed {
        slot: usize,
        message: String,
    },
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn proc(path: &Path) -> Proc {
    let mut c = Proc::new(path);
    c.creation_flags(CREATE_NO_WINDOW);
    c
}

/// Finds ffmpeg.exe: configured path, next to the EXE, then PATH.
pub fn find_ffmpeg(configured: &str) -> Option<PathBuf> {
    let configured = configured.trim();
    if !configured.is_empty() {
        let p = PathBuf::from(configured);
        if p.is_file() {
            return Some(p);
        }
        let q = p.join("ffmpeg.exe");
        if q.is_file() {
            return Some(q);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let p = dir.join("ffmpeg.exe");
            if p.is_file() {
                return Some(p);
            }
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let p = dir.join("ffmpeg.exe");
            if p.is_file() {
                return Some(p);
            }
        }
    }
    // FFmpeg installed via winget, in case the PATH has not been refreshed yet.
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let p = PathBuf::from(local)
            .join("Microsoft")
            .join("WinGet")
            .join("Links")
            .join("ffmpeg.exe");
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

/// Lists the monitors of the first graphics adapter (same order as ddagrab).
pub fn list_monitors() -> Vec<MonitorInfo> {
    let mut result = Vec::new();
    let names = friendly_names();
    unsafe {
        let factory: IDXGIFactory1 = match CreateDXGIFactory1() {
            Ok(f) => f,
            Err(e) => {
                log::error!("DXGI factory not available: {e}");
                return fallback_monitors();
            }
        };
        let adapter = match factory.EnumAdapters1(0) {
            Ok(a) => a,
            Err(e) => {
                log::error!("No graphics adapter found: {e}");
                return fallback_monitors();
            }
        };
        let mut i = 0u32;
        while let Ok(output) = adapter.EnumOutputs(i) {
            if let Ok(desc) = output.GetDesc() {
                if desc.AttachedToDesktop.as_bool() {
                    let r = desc.DesktopCoordinates;
                    let len = desc
                        .DeviceName
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(desc.DeviceName.len());
                    let name = String::from_utf16_lossy(&desc.DeviceName[..len]);
                    let mut info = MONITORINFO {
                        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                        ..Default::default()
                    };
                    let primary = GetMonitorInfoW(desc.Monitor, &mut info).as_bool()
                        && (info.dwFlags & 1) != 0;
                    let friendly = names
                        .iter()
                        .find(|(gdi, _)| gdi.eq_ignore_ascii_case(&name))
                        .map(|(_, f)| f.clone())
                        .unwrap_or_default();
                    result.push(MonitorInfo {
                        index: i,
                        handle: desc.Monitor.0 as usize,
                        x: r.left,
                        y: r.top,
                        friendly,
                        name,
                        width: r.right - r.left,
                        height: r.bottom - r.top,
                        primary,
                    });
                }
            }
            i += 1;
        }
    }
    if result.is_empty() {
        return fallback_monitors();
    }
    result
}

fn wide_to_string(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

/// Returns pairs of Windows display name (\\.\DISPLAY1) and monitor name.
fn friendly_names() -> Vec<(String, String)> {
    let mut out = Vec::new();
    unsafe {
        let mut paths = 0u32;
        let mut modes = 0u32;
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut paths, &mut modes).0 != 0 {
            return out;
        }
        let mut path_buf = vec![DISPLAYCONFIG_PATH_INFO::default(); paths as usize];
        let mut mode_buf = vec![DISPLAYCONFIG_MODE_INFO::default(); modes as usize];
        if QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut paths,
            path_buf.as_mut_ptr(),
            &mut modes,
            mode_buf.as_mut_ptr(),
            None,
        )
        .0 != 0
        {
            return out;
        }
        for path in path_buf.iter().take(paths as usize) {
            let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
            source.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
            source.header.size = std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
            source.header.adapterId = path.sourceInfo.adapterId;
            source.header.id = path.sourceInfo.id;
            if DisplayConfigGetDeviceInfo(&mut source.header) != 0 {
                continue;
            }
            let mut target = DISPLAYCONFIG_TARGET_DEVICE_NAME::default();
            target.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME;
            target.header.size = std::mem::size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32;
            target.header.adapterId = path.targetInfo.adapterId;
            target.header.id = path.targetInfo.id;
            if DisplayConfigGetDeviceInfo(&mut target.header) != 0 {
                continue;
            }
            out.push((
                wide_to_string(&source.viewGdiDeviceName),
                wide_to_string(&target.monitorFriendlyDeviceName),
            ));
        }
    }
    out
}

fn fallback_monitors() -> Vec<MonitorInfo> {
    vec![MonitorInfo {
        handle: 0,
        index: 0,
        x: 0,
        y: 0,
        name: "DISPLAY1".to_string(),
        friendly: String::new(),
        width: 0,
        height: 0,
        primary: true,
    }]
}

struct Probe {
    nvenc: bool,
    qsv: bool,
    amf: bool,
    ddagrab: bool,
    gfxcapture: bool,
}

fn run_text(ffmpeg: &Path, args: &[&str]) -> String {
    proc(ffmpeg)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default()
}

fn probe(ffmpeg: &Path) -> Probe {
    let encoders = run_text(ffmpeg, &["-hide_banner", "-encoders"]);
    let filters = run_text(ffmpeg, &["-hide_banner", "-filters"]);
    Probe {
        nvenc: encoders.contains("h264_nvenc"),
        qsv: encoders.contains("h264_qsv"),
        amf: encoders.contains("h264_amf"),
        ddagrab: filters.contains("ddagrab"),
        gfxcapture: filters.contains("gfxcapture"),
    }
}

// ---------------------------------------------------------------------------
// Job object: FFmpeg is terminated if DeuClip crashes
// ---------------------------------------------------------------------------

struct Job(HANDLE);
unsafe impl Send for Job {}

impl Drop for Job {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn create_job() -> Option<Job> {
    unsafe {
        let handle = CreateJobObjectW(None, PCWSTR::null()).ok()?;
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = SetInformationJobObject(
            handle,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const std::ffi::c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        if ok.is_err() {
            let _ = CloseHandle(handle);
            return None;
        }
        Some(Job(handle))
    }
}

fn assign_to_job(job: &Job, child: &Child) {
    unsafe {
        let h = HANDLE(child.as_raw_handle());
        if let Err(e) = AssignProcessToJobObject(job.0, h) {
            log::warn!("Could not assign FFmpeg to the job object: {e}");
        }
    }
}

// ---------------------------------------------------------------------------
// Priority
// ---------------------------------------------------------------------------

#[link(name = "gdi32")]
extern "system" {
    fn D3DKMTSetProcessSchedulingPriorityClass(process: HANDLE, class: i32) -> i32;
}

/// D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH.
const GPU_PRIORITY_HIGH: i32 = 4;

/// A game that uses the whole GPU leaves FFmpeg too little time: the clip stutters.
/// Like other recorders, FFmpeg gets a higher GPU and CPU priority. It needs very
/// little of both, so the game keeps its frame rate.
fn raise_priority(child: &Child) {
    let process = HANDLE(child.as_raw_handle());
    unsafe {
        let status = D3DKMTSetProcessSchedulingPriorityClass(process, GPU_PRIORITY_HIGH);
        if status != 0 {
            log::warn!("Could not raise the GPU priority of FFmpeg: {status:#010x}");
        }
        if let Err(e) = SetPriorityClass(process, ABOVE_NORMAL_PRIORITY_CLASS) {
            log::warn!("Could not raise the CPU priority of FFmpeg: {e}");
        }
    }
}

// ---------------------------------------------------------------------------
// FFmpeg invocation
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Enc {
    Nvenc,
    Qsv,
    Amf,
    X264,
}

impl Enc {
    fn name(self) -> &'static str {
        match self {
            Enc::Nvenc => "h264_nvenc",
            Enc::Qsv => "h264_qsv",
            Enc::Amf => "h264_amf",
            Enc::X264 => "libx264",
        }
    }
}

#[derive(Clone, Copy)]
struct Candidate {
    enc: Enc,
    /// true: frames stay on the GPU (with ddagrab only without scaling).
    direct: bool,
    /// true: Windows Graphics Capture instead of Desktop Duplication, used while a game runs.
    game: bool,
}

fn candidates(p: &Probe, scaled: bool) -> Vec<Candidate> {
    let mut list = Vec::new();
    if p.nvenc {
        if !scaled {
            list.push(Candidate { enc: Enc::Nvenc, direct: true, game: false });
        }
        list.push(Candidate { enc: Enc::Nvenc, direct: false, game: false });
    }
    if p.qsv {
        list.push(Candidate { enc: Enc::Qsv, direct: false, game: false });
    }
    if p.amf {
        if !scaled {
            list.push(Candidate { enc: Enc::Amf, direct: true, game: false });
        }
        list.push(Candidate { enc: Enc::Amf, direct: false, game: false });
    }
    list.push(Candidate { enc: Enc::X264, direct: false, game: false });
    list
}

/// Order in which the candidates are tried. The encoder that worked last comes first,
/// but its GPU path stays ahead of its CPU path. The GPU path gets a second try,
/// it can fail just because the screen is switching at that moment.
fn attempt_order(mut list: Vec<Candidate>, working: Option<Enc>) -> Vec<Candidate> {
    if let Some(enc) = working {
        list.sort_by_key(|c| c.enc != enc);
    }
    if let Some(first) = list.first().copied().filter(|c| c.direct) {
        list.insert(0, first);
    }
    list
}

/// Output of the recording: 1 second MPEG-TS segments. The timestamps keep running
/// across the segments, so joining them gives back the recorded timeline exactly.
const SEGMENT_ARGS: &[&str] = &[
    "-f", "segment", "-segment_time", "1", "-segment_format", "mpegts",
];

/// While a game runs, the game capture is tried before everything else. It scales on
/// the GPU itself, so frames stay there at every clip resolution.
fn with_game_capture(mut list: Vec<Candidate>, probe: &Probe, game: bool) -> Vec<Candidate> {
    if game && probe.gfxcapture && probe.nvenc {
        list.insert(0, Candidate { enc: Enc::Nvenc, direct: true, game: true });
    }
    list
}

/// The capture source of a candidate. `monitor` is needed for the game capture.
fn video_source(s: &Settings, cand: Candidate, monitor: Option<&MonitorInfo>) -> String {
    let fps = s.fps.max(1);
    let Some(mon) = monitor.filter(|_| cand.game) else {
        return format!("ddagrab=output_idx={}:framerate={}:draw_mouse=1", s.monitor_index, fps);
    };
    let mut source = format!("gfxcapture=hmonitor={}:max_framerate={fps}:capture_cursor=1", mon.handle);
    let height = s.scale_height as i64;
    if height > 0 && height < mon.height as i64 {
        // The same even width that the scale filter picks for -2.
        let (w, h) = (mon.width as i64, mon.height as i64);
        let width = (height * w + h) / (2 * h) * 2;
        source.push_str(&format!(":width={width}:height={height}:resize_mode=scale"));
    }
    source
}

fn build_args(
    s: &Settings,
    cand: Candidate,
    dir: &Path,
    start_number: u32,
    audio: &[(AudioFormat, u16)],
    monitor: Option<&MonitorInfo>,
) -> Vec<String> {
    let q = s.quality.value().to_string();
    let fps = s.fps.max(1);
    let mut a: Vec<String> = Vec::new();
    let mut push = |items: &[&str]| {
        for i in items {
            a.push((*i).to_string());
        }
    };
    push(&["-hide_banner", "-loglevel", "warning", "-f", "lavfi", "-i"]);
    a.push(video_source(s, cand, monitor));

    // Audio inputs: raw samples that this process streams over a local TCP connection.
    for (format, port) in audio {
        for item in [
            "-thread_queue_size".to_string(),
            "1024".to_string(),
            "-probesize".to_string(),
            "32".to_string(),
            "-analyzeduration".to_string(),
            "0".to_string(),
            "-f".to_string(),
            format.ffmpeg.to_string(),
            "-ar".to_string(),
            format.rate.to_string(),
            "-ac".to_string(),
            format.channels.to_string(),
            "-i".to_string(),
            format!("tcp://127.0.0.1:{port}"),
        ] {
            a.push(item);
        }
    }

    if !cand.direct {
        let scale = if s.scale_height > 0 {
            format!("scale=-2:{}", s.scale_height)
        } else {
            "scale=trunc(iw/2)*2:trunc(ih/2)*2".to_string()
        };
        let pix = if cand.enc == Enc::X264 { "yuv420p" } else { "nv12" };
        a.push("-vf".to_string());
        a.push(format!("hwdownload,format=bgra,{scale},format={pix}"));
    }

    let mut push = |items: &[&str]| {
        for i in items {
            a.push((*i).to_string());
        }
    };
    match cand.enc {
        Enc::Nvenc => {
            // Spatial AQ spends more bits on dark and flat areas, where blocks show up first.
            // Preset p2 keeps the video encoder of the GPU free for the game: p5 used about
            // 2.5 times as much for hardly any visible gain at this bitrate.
            push(&[
                "-c:v", "h264_nvenc", "-preset", "p2", "-rc", "vbr", "-cq", &q,
                "-b:v", "0", "-maxrate", "100M", "-bufsize", "200M", "-spatial-aq", "1",
                "-aq-strength", "8",
            ]);
        }
        Enc::Qsv => push(&[
            "-c:v", "h264_qsv", "-preset", "veryfast", "-global_quality", &q,
        ]),
        Enc::Amf => push(&[
            "-c:v", "h264_amf", "-quality", "speed", "-rc", "cqp", "-qp_i", &q, "-qp_p", &q,
            "-qp_b", &q,
        ]),
        Enc::X264 => {
            let preset = if s.quality == Quality::High { "superfast" } else { "ultrafast" };
            push(&[
                "-c:v", "libx264", "-preset", preset, "-crf", &q, "-aq-mode", "3", "-sc_threshold", "0",
            ]);
        }
    }
    let gop = fps.to_string();
    push(&["-g", &gop, "-bf", "0"]);
    if cand.game {
        // Frames only arrive when the picture changes, the clip needs a constant rate.
        push(&["-fps_mode", "cfr", "-r", &gop]);
    }
    match audio.len() {
        0 => push(&["-an"]),
        1 => push(&["-map", "0:v", "-map", "1:a", "-c:a", "aac", "-b:a", "160k", "-ar", "48000", "-ac", "2"]),
        _ => push(&[
            "-filter_complex",
            "[1:a][2:a]amix=inputs=2:duration=longest:normalize=0[aout]",
            "-map", "0:v", "-map", "[aout]", "-c:a", "aac", "-b:a", "160k", "-ar", "48000", "-ac", "2",
        ]),
    }
    push(SEGMENT_ARGS);
    let start = start_number.to_string();
    push(&["-segment_start_number", &start]);
    a.push(dir.join("seg_%08d.ts").to_string_lossy().into_owned());
    a
}

// ---------------------------------------------------------------------------
// Capture process
// ---------------------------------------------------------------------------

struct Recorder {
    child: Child,
    stdin: Option<ChildStdin>,
    dir: PathBuf,
    encoder: String,
    /// Records with the game capture.
    game: bool,
    started: Instant,
    /// Set by the log reader when ddagrab reports that Windows took the screen away
    /// (DXGI_ERROR_ACCESS_LOST). With an audio input FFmpeg keeps running after that.
    failed: Arc<AtomicBool>,
    /// Newest segment number seen and when it last changed: segments must keep coming.
    last_index: Option<u32>,
    last_progress: Instant,
    tail: Arc<Mutex<VecDeque<String>>>,
    audio: Vec<AudioHandle>,
}

impl Recorder {
    fn tail_text(&self) -> String {
        tail_text(&self.tail)
    }

    /// Stops FFmpeg cleanly ("q"). With `remove_dir` the buffer is deleted as well.
    fn stop(mut self, remove_dir: bool) {
        if let Some(mut stdin) = self.stdin.take() {
            let _ = stdin.write_all(b"q\n");
            let _ = stdin.flush();
        }
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(50)),
                _ => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    break;
                }
            }
        }
        for audio in self.audio.drain(..) {
            audio.stop();
        }
        if remove_dir {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

fn tail_text(tail: &Arc<Mutex<VecDeque<String>>>) -> String {
    tail.lock()
        .map(|t| t.iter().cloned().collect::<Vec<_>>().join(" | "))
        .unwrap_or_default()
}

fn spawn_ffmpeg(ffmpeg: &Path, args: &[String], dir: &Path, encoder: &str) -> Result<Recorder, String> {
    let mut cmd = proc(ffmpeg);
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("FFmpeg konnte nicht gestartet werden: {e}"))?;
    let stdin = child.stdin.take();
    let tail: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
    let failed = Arc::new(AtomicBool::new(false));
    if let Some(stderr) = child.stderr.take() {
        let tail = Arc::clone(&tail);
        let failed = Arc::clone(&failed);
        let label = encoder.to_string();
        let _ = thread::Builder::new()
            .name("deuclip-ffmpeg-log".into())
            .spawn(move || {
                for line in BufReader::new(stderr).split(b'\n').map_while(Result::ok) {
                    let text = String::from_utf8_lossy(&line).trim().to_string();
                    if text.is_empty() {
                        continue;
                    }
                    log::warn!("ffmpeg[{label}]: {text}");
                    if text.contains("AcquireNextFrame failed") || text.contains("Error during demuxing") {
                        failed.store(true, Ordering::SeqCst);
                    }
                    if let Ok(mut t) = tail.lock() {
                        if t.len() >= 6 {
                            t.pop_front();
                        }
                        t.push_back(text);
                    }
                }
            });
    }
    Ok(Recorder {
        child,
        stdin,
        dir: dir.to_path_buf(),
        encoder: encoder.to_string(),
        game: false,
        started: Instant::now(),
        failed,
        last_index: None,
        last_progress: Instant::now(),
        tail,
        audio: Vec::new(),
    })
}

fn temp_root() -> PathBuf {
    std::env::temp_dir().join("DeuClip")
}

/// Number in the file name of a segment (seg_00000012.ts -> 12).
fn segment_index(path: &Path) -> Option<u32> {
    path.file_name()?
        .to_str()?
        .strip_prefix("seg_")?
        .strip_suffix(".ts")?
        .parse()
        .ok()
}

/// Number for the next segment, so that a restarted FFmpeg continues the buffer.
fn next_segment_number(dir: &Path) -> u32 {
    all_segments(dir)
        .iter()
        .filter_map(|p| segment_index(p))
        .max()
        .map(|n| n + 1)
        .unwrap_or(0)
}

/// All finished segments in ascending order. While FFmpeg runs, the newest one (still being
/// written) is excluded.
fn finished_segments(dir: &Path, recording: bool) -> Vec<PathBuf> {
    let mut files = all_segments(dir);
    if recording {
        files.pop();
    }
    files.retain(|p| fs::metadata(p).map(|m| m.len() > 0).unwrap_or(false));
    files
}

fn all_segments(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = match fs::read_dir(dir) {
        Ok(rd) => rd
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.starts_with("seg_") && n.ends_with(".ts"))
                    .unwrap_or(false)
            })
            .collect(),
        Err(_) => Vec::new(),
    };
    files.sort();
    files
}

// ---------------------------------------------------------------------------
// Saving clips
// ---------------------------------------------------------------------------

struct SavedClip {
    path: PathBuf,
    got_secs: u32,
    partial: bool,
}

/// Joins the segments into an MP4 without re-encoding. MPEG-TS can simply be
/// concatenated, the bytes are streamed to FFmpeg. After a restart of the capture the
/// timestamps start again, FFmpeg closes such a jump by itself.
/// The concat demuxer is not used: it places every file by its length, which the audio
/// stretches a little, so the video hitched about once a second.
fn join_segments(ffmpeg: &Path, segments: &[PathBuf], out: &Path) -> std::io::Result<Output> {
    let mut child = proc(ffmpeg)
        .args(["-y", "-hide_banner", "-loglevel", "error", "-f", "mpegts", "-i", "pipe:0"])
        .args(["-c", "copy", "-bsf:a", "aac_adtstoasc", "-movflags", "+faststart"])
        .arg(out)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdin = child.stdin.take();
    let segments = segments.to_vec();
    let feeder = thread::spawn(move || -> std::io::Result<()> {
        let Some(mut stdin) = stdin else { return Ok(()) };
        for seg in segments {
            std::io::copy(&mut fs::File::open(seg)?, &mut stdin)?;
        }
        Ok(())
    });
    let output = child.wait_with_output()?;
    // A segment that could not be read would silently shorten the clip. If FFmpeg
    // failed itself, its own message says more than the broken pipe here.
    let fed = feeder.join();
    if output.status.success() {
        if let Ok(Err(e)) = fed {
            let _ = fs::remove_file(out);
            return Err(e);
        }
    }
    Ok(output)
}

fn save_clip(
    ffmpeg: &Path,
    buffer_dir: &Path,
    output_dir: &Path,
    slot: usize,
    duration: u32,
    recording: bool,
) -> Result<SavedClip, String> {
    let segments = finished_segments(buffer_dir, recording);
    if segments.is_empty() {
        return Err("Der Puffer ist noch leer. Bitte kurz warten und erneut versuchen.".to_string());
    }
    let wanted = duration as usize;
    let partial = segments.len() < wanted;
    let take = segments.len().min(wanted);
    let chosen = &segments[segments.len() - take..];

    fs::create_dir_all(output_dir)
        .map_err(|e| format!("Ausgabeordner konnte nicht angelegt werden: {e}"))?;

    let stamp = chrono::Local::now().format("%Y-%m-%d_%H-%M-%S").to_string();
    let mut out = output_dir.join(format!("clip_{}_{}.mp4", stamp, slot + 1));
    let mut n = 2;
    while out.exists() {
        out = output_dir.join(format!("clip_{}_{}_{}.mp4", stamp, slot + 1, n));
        n += 1;
    }

    let output = join_segments(ffmpeg, chosen, &out);

    match output {
        Ok(o) if o.status.success() => Ok(SavedClip {
            path: out,
            got_secs: take as u32,
            partial,
        }),
        Ok(o) => {
            let _ = fs::remove_file(&out);
            let err = String::from_utf8_lossy(&o.stderr);
            let last = err.lines().last().unwrap_or("unbekannter Fehler").to_string();
            Err(format!("Zusammenfuegen fehlgeschlagen: {last}"))
        }
        Err(e) => {
            let _ = fs::remove_file(&out);
            Err(format!("FFmpeg konnte nicht gestartet werden: {e}"))
        }
    }
}

// ---------------------------------------------------------------------------
// Engine thread
// ---------------------------------------------------------------------------

pub struct Engine {
    tx: Sender<Command>,
    handle: Option<JoinHandle<()>>,
}

impl Engine {
    pub fn spawn(events: Sender<Event>) -> Engine {
        let (tx, rx) = channel::<Command>();
        let handle = thread::Builder::new()
            .name("deuclip-capture".into())
            .spawn(move || {
                let mut mgr = Manager {
                    events,
                    rx,
                    rec: None,
                    settings: None,
                    output_dir: crate::config::default_output_dir(),
                    retention_secs: 30 + RESERVE_SECS,
                    job: create_job(),
                    buffer_dir: None,
                    working: None,
                    game: GameMode::default(),
                    game_possible: false,
                    monitor_rect: None,
                    want_running: false,
                    next_restart: None,
                    restart_attempts: 0,
                    error_reported: false,
                    audio_notice_sent: false,
                    paused: false,
                };
                mgr.run();
            })
            .ok();
        Engine { tx, handle }
    }

    pub fn sender(&self) -> Sender<Command> {
        self.tx.clone()
    }

    pub fn send(&self, cmd: Command) {
        if self.tx.send(cmd).is_err() {
            log::error!("Capture thread is no longer reachable");
        }
    }

    /// Stops FFmpeg and waits for the thread.
    pub fn shutdown(&mut self) {
        let _ = self.tx.send(Command::Shutdown);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

struct Manager {
    events: Sender<Event>,
    rx: Receiver<Command>,
    rec: Option<Recorder>,
    settings: Option<Settings>,
    output_dir: PathBuf,
    retention_secs: u64,
    job: Option<Job>,
    /// Segment folder. Survives an interrupted FFmpeg so that clips can still be saved.
    buffer_dir: Option<PathBuf>,
    /// Encoder that worked last, tried first after an interruption.
    working: Option<Enc>,
    /// Switches to the game capture while a fullscreen app runs on the recorded monitor.
    game: GameMode,
    game_possible: bool,
    monitor_rect: Option<(i32, i32, i32, i32)>,
    /// false after Stop or before the first Start: no automatic restart.
    want_running: bool,
    next_restart: Option<Instant>,
    restart_attempts: u32,
    error_reported: bool,
    audio_notice_sent: bool,
    paused: bool,
}

impl Manager {
    fn emit(&self, e: Event) {
        let _ = self.events.send(e);
    }

    fn state(&self, s: RecState) {
        self.emit(Event::State(s));
    }

    fn run(&mut self) {
        // Remove leftovers of earlier runs.
        let _ = fs::remove_dir_all(temp_root());
        let mut ticks = 0u32;
        loop {
            match self.rx.recv_timeout(Duration::from_millis(500)) {
                Ok(Command::Start(s)) => self.start(s),
                Ok(Command::Pause) => self.pause(),
                Ok(Command::Resume) => self.resume(),
                Ok(Command::Stop) => {
                    self.want_running = false;
                    self.paused = false;
                    self.next_restart = None;
                    self.stop_recording();
                    self.state(RecState::Stopped);
                }
                Ok(Command::Configure { output_dir, retention_secs }) => {
                    self.output_dir = output_dir;
                    self.retention_secs = retention_secs;
                }
                Ok(Command::Save { slot, duration }) => self.save(slot, duration),
                Ok(Command::Shutdown) => {
                    self.want_running = false;
                    self.stop_recording();
                    let _ = fs::remove_dir_all(temp_root());
                    break;
                }
                Err(RecvTimeoutError::Timeout) => {
                    ticks = ticks.wrapping_add(1);
                    self.tick(ticks);
                }
                Err(RecvTimeoutError::Disconnected) => {
                    self.want_running = false;
                    self.stop_recording();
                    let _ = fs::remove_dir_all(temp_root());
                    break;
                }
            }
        }
    }

    /// Stops FFmpeg and removes the buffer.
    fn stop_recording(&mut self) {
        if let Some(rec) = self.rec.take() {
            rec.stop(true);
        }
        if let Some(dir) = self.buffer_dir.take() {
            let _ = fs::remove_dir_all(dir);
        }
    }

    /// Stops FFmpeg but keeps the buffer, no automatic restart.
    fn pause(&mut self) {
        if self.settings.is_none() || self.paused {
            return;
        }
        self.paused = true;
        self.want_running = false;
        self.next_restart = None;
        if let Some(rec) = self.rec.take() {
            rec.stop(false);
        }
        log::info!("Capture paused");
        self.state(RecState::Paused);
    }

    fn resume(&mut self) {
        let Some(s) = self.settings.clone() else { return };
        if !self.paused {
            return;
        }
        self.paused = false;
        self.want_running = true;
        self.restart_attempts = 0;
        self.error_reported = false;
        log::info!("Capture resumed by the user");
        self.state(RecState::Starting);
        if let Err((msg, fatal)) = self.begin(&s, true) {
            log::error!("{msg}");
            if fatal {
                self.want_running = false;
                self.state(RecState::Error(msg));
            } else {
                self.schedule_restart(msg);
            }
        }
    }

    fn start(&mut self, s: Settings) {
        self.stop_recording();
        if self.paused {
            // New settings while paused: they apply when the capture is resumed.
            self.settings = Some(s);
            self.state(RecState::Paused);
            return;
        }
        self.want_running = true;
        self.restart_attempts = 0;
        self.error_reported = false;
        self.audio_notice_sent = false;
        self.next_restart = None;
        self.working = None;
        self.settings = Some(s.clone());
        self.state(RecState::Starting);
        if let Err((msg, fatal)) = self.begin(&s, false) {
            log::error!("{msg}");
            if fatal {
                self.want_running = false;
                self.state(RecState::Error(msg));
            } else {
                // E.g. right after logging in, the graphics stack may not be ready yet.
                self.schedule_restart(msg);
            }
        }
    }

    /// Starts FFmpeg. With `resume` the existing buffer is kept and the numbering continues.
    /// The error carries a flag: true when retrying makes no sense.
    fn begin(&mut self, s: &Settings, resume: bool) -> Result<(), (String, bool)> {
        let probe = probe(&s.ffmpeg);
        if !probe.ddagrab {
            return Err((
                "Diese FFmpeg-Version enthaelt den Filter ddagrab nicht. Bitte ein aktuelles Windows-Build (ab Version 6.0) verwenden.".to_string(),
                true,
            ));
        }

        let dir = match (&self.buffer_dir, resume) {
            (Some(d), true) => d.clone(),
            _ => {
                let d = temp_root().join(format!("buf_{}", std::process::id()));
                let _ = fs::remove_dir_all(&d);
                fs::create_dir_all(&d)
                    .map_err(|e| (format!("Temporaerer Ordner nicht anlegbar: {e}"), false))?;
                d
            }
        };
        let start_number = if resume { next_segment_number(&dir) } else { 0 };

        let working = if resume { self.working } else { None };
        let list = attempt_order(candidates(&probe, s.scale_height > 0), working);
        let monitor = list_monitors().into_iter().find(|m| m.index == s.monitor_index);
        self.monitor_rect = monitor
            .as_ref()
            .map(|m| (m.x, m.y, m.x + m.width, m.y + m.height));
        self.game_possible = probe.gfxcapture && probe.nvenc && monitor.is_some();
        let list = with_game_capture(list, &probe, self.game.active() && monitor.is_some());

        let mut last_error = String::from("Kein Encoder konnte gestartet werden.");
        for cand in list {
            let label = if cand.game {
                format!("{} (GPU direct, game capture)", cand.enc.name())
            } else if cand.direct {
                format!("{} (GPU direct)", cand.enc.name())
            } else {
                cand.enc.name().to_string()
            };
            let audio = self.open_audio(s);
            let specs: Vec<(AudioFormat, u16)> =
                audio.iter().map(|a| (a.format.clone(), a.port)).collect();
            let args = build_args(s, cand, &dir, start_number, &specs, monitor.as_ref());
            log::info!("Starting FFmpeg with {label} ({} audio source(s))", specs.len());
            let mut rec = match spawn_ffmpeg(&s.ffmpeg, &args, &dir, &label) {
                Ok(r) => r,
                Err(e) => {
                    log::error!("{e}");
                    last_error = e;
                    break;
                }
            };
            let first_segment = dir.join(format!("seg_{start_number:08}.ts"));
            for a in &audio {
                a.go(first_segment.clone());
            }
            rec.audio = audio;
            if let Some(job) = &self.job {
                assign_to_job(job, &rec.child);
            }
            let deadline = Instant::now() + STARTUP_CHECK;
            let mut exited = false;
            while Instant::now() < deadline {
                if let Ok(Some(status)) = rec.child.try_wait() {
                    log::warn!("FFmpeg with {label} exits immediately: {status}");
                    exited = true;
                    break;
                }
                thread::sleep(Duration::from_millis(100));
            }
            if exited {
                thread::sleep(Duration::from_millis(200));
                let tail = rec.tail_text();
                last_error = if tail.is_empty() {
                    format!("{label} lieferte keine Ausgabe")
                } else {
                    tail
                };
                if cand.direct {
                    // Give a screen switch a moment before the next try.
                    thread::sleep(Duration::from_millis(800));
                }
                // Remove only what this attempt wrote, the older buffer stays.
                for seg in all_segments(&dir) {
                    if segment_index(&seg).map(|n| n >= start_number).unwrap_or(false) {
                        let _ = fs::remove_file(seg);
                    }
                }
                continue;
            }
            log::info!("Capture running with {label}");
            raise_priority(&rec.child);
            rec.game = cand.game;
            self.working = Some(cand.enc);
            self.buffer_dir = Some(dir.clone());
            let enc = rec.encoder.clone();
            self.rec = Some(rec);
            self.state(RecState::Running { encoder: enc });
            return Ok(());
        }

        if !resume {
            let _ = fs::remove_dir_all(&dir);
        }
        Err((format!("Aufnahme konnte nicht gestartet werden: {last_error}"), false))
    }

    /// Opens the wanted audio sources. A source that cannot be opened is skipped and reported once.
    fn open_audio(&mut self, s: &Settings) -> Vec<AudioHandle> {
        let mut wanted = Vec::new();
        if s.audio_system {
            wanted.push(Source::System);
        }
        if s.audio_mic {
            wanted.push(Source::Microphone);
        }
        let mut handles = Vec::new();
        for source in wanted {
            match AudioHandle::start(source, s.audio_all_devices) {
                Ok(h) => handles.push(h),
                Err(e) => {
                    log::warn!("Audio source unavailable: {e}");
                    if !self.audio_notice_sent {
                        self.audio_notice_sent = true;
                        self.emit(Event::Notice(format!("{e} Die Aufnahme läuft ohne diese Tonquelle.")));
                    }
                }
            }
        }
        handles
    }

    /// FFmpeg ended or stalled (e.g. DXGI_ERROR_ACCESS_LOST when a fullscreen app takes
    /// over the screen): keep the buffer and try again with a growing delay.
    fn capture_lost(&mut self, msg: String) {
        log::warn!("Capture interrupted: {msg}");
        if let Some(rec) = self.rec.take() {
            rec.stop(false);
        }
        self.schedule_restart(msg);
    }

    fn schedule_restart(&mut self, msg: String) {
        if !self.want_running {
            return;
        }
        self.restart_attempts += 1;
        let delays = [1u64, 2, 4, 8, 15];
        let delay = delays[(self.restart_attempts as usize - 1).min(delays.len() - 1)];
        self.next_restart = Some(Instant::now() + Duration::from_secs(delay));
        if self.restart_attempts >= 5 && !self.error_reported {
            // Reported once, the attempts continue in the background.
            self.error_reported = true;
            self.state(RecState::Error(format!(
                "Die Aufnahme ist unterbrochen und wird weiter neu versucht. {msg}"
            )));
        } else if !self.error_reported {
            self.state(RecState::Reconnecting);
        }
    }

    fn try_resume(&mut self) {
        let Some(settings) = self.settings.clone() else { return };
        if !self.error_reported {
            self.state(RecState::Reconnecting);
        }
        match self.begin(&settings, true) {
            Ok(()) => log::info!("Capture resumed after {} attempt(s)", self.restart_attempts),
            Err((msg, _)) => self.schedule_restart(msg),
        }
    }

    fn tick(&mut self, ticks: u32) {
        let mut failure: Option<String> = None;
        if let Some(rec) = self.rec.as_mut() {
            match rec.child.try_wait() {
                Ok(Some(status)) => {
                    let tail = rec.tail_text();
                    failure = Some(format!("FFmpeg wurde unerwartet beendet ({status}). {tail}"));
                }
                Ok(None) => {
                    if rec.failed.load(Ordering::SeqCst) {
                        let tail = rec.tail_text();
                        failure = Some(format!(
                            "Windows hat den Zugriff auf den Bildschirm entzogen. {tail}"
                        ));
                    } else {
                        // A new segment must appear every second, otherwise the capture stalled.
                        let newest = all_segments(&rec.dir).last().and_then(|p| segment_index(p));
                        if newest.is_some() && newest != rec.last_index {
                            rec.last_index = newest;
                            rec.last_progress = Instant::now();
                        }
                        if rec.started.elapsed() > Duration::from_secs(8)
                            && rec.last_progress.elapsed() > Duration::from_secs(6)
                        {
                            let tail = rec.tail_text();
                            failure = Some(format!("FFmpeg liefert keine neuen Daten mehr. {tail}"));
                        }
                    }
                }
                Err(e) => failure = Some(format!("FFmpeg-Status nicht lesbar: {e}")),
            }
        }
        if let Some(msg) = failure {
            // Whatever stopped the game capture (e.g. a still picture): back to
            // Desktop Duplication until the game is gone.
            if self.rec.as_ref().is_some_and(|r| r.game) {
                self.game.block();
            }
            self.capture_lost(msg);
        }

        self.follow_game();

        // A stable capture resets the retry counter.
        if let Some(rec) = &self.rec {
            if self.restart_attempts > 0 && rec.started.elapsed() > Duration::from_secs(30) {
                self.restart_attempts = 0;
                self.error_reported = false;
            }
        }

        // Next attempt after an interruption.
        if self.rec.is_none() && self.want_running {
            if let Some(at) = self.next_restart {
                if Instant::now() >= at {
                    self.next_restart = None;
                    self.try_resume();
                }
            }
        }

        // Clean up old segments every 2 seconds (also while FFmpeg is interrupted).
        if ticks % 4 == 0 {
            if let Some(dir) = &self.buffer_dir {
                let max_age = Duration::from_secs(self.retention_secs);
                let now = SystemTime::now();
                for seg in all_segments(dir) {
                    let old = fs::metadata(&seg)
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| now.duration_since(t).ok())
                        .map(|age| age > max_age)
                        .unwrap_or(false);
                    if old {
                        let _ = fs::remove_file(&seg);
                    }
                }
            }
        }
    }

    /// Restarts the capture when a game appears or is gone. The buffer is kept.
    fn follow_game(&mut self) {
        let Some(monitor) = self.monitor_rect.filter(|_| self.game_possible && self.want_running) else {
            return;
        };
        let changed = self.game.update(game::fullscreen_app_on(monitor), Instant::now());
        let wanted = self.game.active();
        if !changed || self.rec.as_ref().map_or(true, |r| r.game == wanted) {
            return;
        }
        log::info!(
            "{}",
            if wanted { "Fullscreen app found, switching to the game capture" } else { "Fullscreen app gone, switching back" }
        );
        if let Some(rec) = self.rec.take() {
            rec.stop(false);
        }
        let Some(settings) = self.settings.clone() else { return };
        if let Err((msg, _)) = self.begin(&settings, true) {
            self.schedule_restart(msg);
        }
    }

    fn save(&mut self, slot: usize, duration: u32) {
        // Instant feedback: joining the segments takes a moment.
        self.emit(Event::SaveStarted { slot, duration });
        let (Some(dir), Some(settings)) = (self.buffer_dir.clone(), self.settings.as_ref()) else {
            self.emit(Event::SaveFailed {
                slot,
                message: "Die Aufnahme laeuft nicht. Clip kann nicht gespeichert werden.".to_string(),
            });
            return;
        };
        let ffmpeg = settings.ffmpeg.clone();
        let buffer_dir = dir;
        let recording = self.rec.is_some();
        let output_dir = self.output_dir.clone();
        let events = self.events.clone();
        let spawned = thread::Builder::new()
            .name("deuclip-save".into())
            .spawn(move || {
                match save_clip(&ffmpeg, &buffer_dir, &output_dir, slot, duration, recording) {
                    Ok(clip) => {
                        log::info!(
                            "Clip gespeichert: {} ({} s, partial={})",
                            clip.path.display(),
                            clip.got_secs,
                            clip.partial
                        );
                        let _ = events.send(Event::Saved {
                            slot,
                            path: clip.path,
                            got_secs: clip.got_secs,
                            wanted_secs: duration,
                            partial: clip.partial,
                        });
                    }
                    Err(message) => {
                        log::error!("Saving the clip failed: {message}");
                        let _ = events.send(Event::SaveFailed { slot, message });
                    }
                }
            });
        if let Err(e) = spawned {
            self.emit(Event::SaveFailed {
                slot,
                message: format!("Speicher-Thread konnte nicht gestartet werden: {e}"),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(list: &[Candidate]) -> Vec<(Enc, bool)> {
        list.iter().map(|c| (c.enc, c.direct)).collect()
    }

    /// A one-off failure of the GPU path must not keep the capture on the slow CPU path.
    #[test]
    fn resume_after_cpu_fallback_tries_the_gpu_path_first() {
        let probe = Probe {
            nvenc: true,
            qsv: true,
            amf: false,
            ddagrab: true,
            gfxcapture: false,
        };
        let list = attempt_order(candidates(&probe, false), Some(Enc::Nvenc));
        assert_eq!(
            names(&list),
            vec![
                (Enc::Nvenc, true),
                (Enc::Nvenc, true),
                (Enc::Nvenc, false),
                (Enc::Qsv, false),
                (Enc::X264, false),
            ]
        );
    }

    #[test]
    fn the_working_encoder_is_tried_first() {
        let probe = Probe {
            nvenc: true,
            qsv: true,
            amf: false,
            ddagrab: true,
            gfxcapture: false,
        };
        let list = attempt_order(candidates(&probe, false), Some(Enc::Qsv));
        assert_eq!(names(&list)[0], (Enc::Qsv, false));
    }

    /// Every join must continue exactly where the segment before ended, otherwise the
    /// clip hitches about once a second. Needs ffmpeg in the PATH.
    #[test]
    fn a_saved_clip_has_no_gaps_between_the_segments() {
        let ffmpeg = Path::new("ffmpeg");
        if proc(ffmpeg).arg("-version").output().is_err() {
            eprintln!("skipped: ffmpeg is not in the PATH");
            return;
        }
        let dir = std::env::temp_dir().join(format!("deuclip_join_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let recorded = proc(ffmpeg)
            .args(["-hide_banner", "-loglevel", "error"])
            .args(["-f", "lavfi", "-i", "testsrc2=r=60:s=320x180", "-f", "lavfi", "-i", "sine=r=48000"])
            .args(["-t", "8", "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p"])
            .args(["-g", "60", "-bf", "0", "-c:a", "aac", "-ac", "2"])
            .args(SEGMENT_ARGS)
            .arg(dir.join("seg_%08d.ts"))
            .status()
            .unwrap();
        assert!(recorded.success());

        let clip = save_clip(ffmpeg, &dir, &dir, 0, 6, false).unwrap();
        let probed = proc(Path::new("ffprobe"))
            .args(["-v", "error", "-select_streams", "v:0"])
            .args(["-show_entries", "packet=pts_time", "-of", "csv=p=0"])
            .arg(&clip.path)
            .output()
            .unwrap();
        let pts: Vec<f64> = String::from_utf8_lossy(&probed.stdout)
            .split_whitespace()
            .filter_map(|v| v.trim_end_matches(',').parse().ok())
            .collect();
        let _ = fs::remove_dir_all(&dir);

        assert_eq!(pts.len(), 360);
        let worst = pts.windows(2).map(|w| w[1] - w[0]).fold(0.0, f64::max);
        assert!(worst < 0.018, "gap of {:.1} ms between two frames", worst * 1000.0);
    }

    fn monitor() -> MonitorInfo {
        MonitorInfo {
            index: 0,
            handle: 65537,
            x: 0,
            y: 0,
            name: String::new(),
            friendly: String::new(),
            width: 1920,
            height: 1080,
            primary: true,
        }
    }

    fn settings(scale_height: u32) -> Settings {
        Settings {
            ffmpeg: PathBuf::from("ffmpeg"),
            monitor_index: 0,
            fps: 60,
            scale_height,
            quality: Quality::High,
            audio_system: false,
            audio_all_devices: false,
            audio_mic: false,
        }
    }

    const GAME: Candidate = Candidate {
        enc: Enc::Nvenc,
        direct: true,
        game: true,
    };

    #[test]
    fn a_running_game_puts_the_game_capture_first() {
        let probe = Probe {
            nvenc: true,
            qsv: false,
            amf: false,
            ddagrab: true,
            gfxcapture: true,
        };
        let list = with_game_capture(candidates(&probe, true), &probe, true);
        assert!(list[0].game && list[0].direct);
        assert!(!list[1].game);
        let off = with_game_capture(candidates(&probe, false), &probe, false);
        assert!(off.iter().all(|c| !c.game));
    }

    #[test]
    fn game_capture_uses_the_monitor_and_keeps_a_constant_frame_rate() {
        let args = build_args(&settings(0), GAME, Path::new("x"), 0, &[], Some(&monitor())).join(" ");
        assert!(args.contains("gfxcapture=hmonitor=65537:max_framerate=60"), "{args}");
        assert!(args.contains("-fps_mode cfr -r 60"), "{args}");
        assert!(!args.contains("ddagrab") && !args.contains("-vf") && !args.contains("width="), "{args}");
    }

    #[test]
    fn game_capture_scales_on_the_gpu_to_the_same_size() {
        let args = build_args(&settings(720), GAME, Path::new("x"), 0, &[], Some(&monitor())).join(" ");
        assert!(args.contains(":width=1280:height=720:resize_mode=scale"), "{args}");
        assert!(!args.contains("-vf"), "{args}");
        // A clip resolution above the screen is never scaled up.
        let args = build_args(&settings(2160), GAME, Path::new("x"), 0, &[], Some(&monitor())).join(" ");
        assert!(!args.contains("width="), "{args}");
    }
}
