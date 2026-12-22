//! binkw32.dll: Bink video, decoded by an `ffmpeg` process that writes raw frames to a pipe.
//! Sound is decoded up front and played through the game's own OpenAL context.
use crate::guest::*;
use crate::openal;
use crate::win32::{files, Api};
use abi::*;
use std::collections::HashMap;
use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{sync_channel, Receiver};
use std::sync::Mutex;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

struct Movie {
    path: std::path::PathBuf, w: usize, h: usize, frames: u32, period: f64,
    /// 1-based, as Bink counts. `decoded` is the frame currently in `image`.
    frame: u32, decoded: u32, image: Vec<u8>,
    video: Option<(Child, Receiver<Vec<u8>>)>,
    /// When frame 1 was, or would have been, shown.
    start: Option<Instant>, paused: Option<Instant>,
    sound: Option<JoinHandle<Vec<u8>>>, source: u32, buffer: u32, on: bool,
}
static MOVIES: Mutex<Option<HashMap<u32, Movie>>> = Mutex::new(None);

fn ffmpeg(path: &std::path::Path, out: &[&str]) -> std::io::Result<Child> {
    let mut input = std::ffi::OsString::from("file:");
    input.push(path);
    Command::new("ffmpeg").args(["-nostdin", "-v", "error", "-i"]).arg(input).args(out).arg("pipe:1")
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()
}

impl Movie {
    fn open(path: std::path::PathBuf) -> Result<Movie, String> {
        let mut head = [0u8; 44];
        std::fs::File::open(&path).and_then(|mut f| f.read_exact(&mut head)).map_err(|e| e.to_string())?;
        let u = |k: usize| u32::from_le_bytes(head[k..k + 4].try_into().unwrap());
        if &head[..3] != b"BIK" { return Err("not a Bink file".into()); }
        let (w, h, rate, div) = (u(20) as usize, u(24) as usize, u(28), u(32));
        if w == 0 || h == 0 || w > 4096 || h > 4096 || rate == 0 { return Err("bad header".into()); }
        let sound = (u(40) > 0).then(|| {
            let p = path.clone();
            std::thread::spawn(move || {
                let mut pcm = vec![];
                if let Ok(mut c) = ffmpeg(&p, &["-vn", "-f", "s16le", "-ar", "48000", "-ac", "2"]) {
                    let _ = c.stdout.take().unwrap().read_to_end(&mut pcm);
                    let _ = c.wait();
                }
                pcm
            })
        });
        let mut m = Movie { path, w, h, frames: u(8), period: div as f64 / rate as f64, frame: 1, decoded: 0, image: vec![0; w * h * 4],
            video: None, start: None, paused: None, sound, source: 0, buffer: 0, on: true };
        m.spawn()?;
        Ok(m)
    }
    fn spawn(&mut self) -> Result<(), String> {
        self.stop();
        let mut c = ffmpeg(&self.path, &["-an", "-f", "rawvideo", "-pix_fmt", "bgra"]).map_err(|e| format!("cannot run ffmpeg: {e}"))?;
        let mut pipe = c.stdout.take().unwrap();
        let size = self.w * self.h * 4;
        let (tx, rx) = sync_channel(4);
        std::thread::spawn(move || loop {
            let mut b = vec![0u8; size];
            if pipe.read_exact(&mut b).is_err() || tx.send(b).is_err() { break; }
        });
        self.video = Some((c, rx));
        self.decoded = 0;
        Ok(())
    }
    fn stop(&mut self) {
        if let Some((mut c, rx)) = self.video.take() { let _ = c.kill(); let _ = c.wait(); drop(rx); }
    }
    /// Starts the clock, and the sound with it.
    fn play(&mut self) {
        if self.start.is_some() { return; }
        if let Some(t) = self.sound.take() {
            let pcm = t.join().unwrap_or_default();
            if !pcm.is_empty() { (self.source, self.buffer) = openal::movie_sound(&pcm, 48000); }
        }
        openal::movie_play(self.source, self.on);
        self.start = Some(Instant::now());
    }
    fn decode(&mut self) {
        self.play();
        while self.decoded < self.frame {
            let Some((_, rx)) = &self.video else { return };
            // A broken or short stream keeps the last picture instead of hanging the game.
            match rx.recv_timeout(Duration::from_secs(5)) { Ok(b) => self.image = b, Err(_) => { self.decoded = self.frame; return; } }
            self.decoded += 1;
        }
    }
    fn wait(&self) -> bool {
        let Some(s) = self.start else { return false };
        self.paused.is_some() || s.elapsed().as_secs_f64() < (self.frame - 1) as f64 * self.period
    }
    fn restart(&mut self) {
        if self.decoded > 0 { if let Err(e) = self.spawn() { eprintln!("[bink] {e}"); } }
        self.frame = 1;
        self.start = None;
    }
}
impl Drop for Movie { fn drop(&mut self) { self.stop(); openal::movie_delete(self.source, self.buffer); } }

fn with<T: Default>(h: u32, f: impl FnOnce(&mut Movie) -> T) -> T {
    let mut g = MOVIES.lock().unwrap();
    let r = g.get_or_insert_with(HashMap::new).get_mut(&h).map(|m| {
        let r = f(m);
        write(h + 12, [m.frame, m.decoded]);
        r
    });
    r.unwrap_or_default()
}

fn open(_: &mut Cpu, a: &[u32]) -> HostResult {
    let name = cstr(a[0]);
    match files::locate(&name).ok_or("not found".to_string()).and_then(Movie::open) {
        Ok(m) => {
            let h = alloc(1024, true);
            write(h, [m.w as u32, m.h as u32, m.frames, 1, 0, (1000.0f64 / m.period).round() as u32, 1000]);
            MOVIES.lock().unwrap().get_or_insert_with(HashMap::new).insert(h, m);
            Ok(h)
        }
        Err(e) => { eprintln!("[bink] {name}: {e}"); Ok(0) }
    }
}
fn close(_: &mut Cpu, a: &[u32]) -> HostResult {
    let m = MOVIES.lock().unwrap().as_mut().and_then(|g| g.remove(&a[0]));
    if m.is_some() { free(a[0]); }
    Ok(0)
}
fn next(_: &mut Cpu, a: &[u32]) -> HostResult {
    with(a[0], |m| if m.frame >= m.frames { m.restart() } else { m.frame += 1 });
    Ok(0)
}
fn pause(_: &mut Cpu, a: &[u32]) -> HostResult {
    with(a[0], |m| {
        if a[1] != 0 { m.paused.get_or_insert_with(Instant::now); }
        else if let (Some(p), Some(s)) = (m.paused.take(), m.start.as_mut()) { *s += p.elapsed(); }
        openal::movie_pause(m.source, a[1] != 0);
    });
    Ok(a[1])
}
/// (bink, buffer, pitch, buffer height, x, y, flags)
fn copy(_: &mut Cpu, a: &[u32]) -> HostResult {
    let (at, pitch, height, x, y, kind) = (a[1] as usize, a[2] as usize, a[3] as usize, a[4] as usize, a[5] as usize, a[6] & 15);
    with(a[0], |m| {
        let bytes = match kind { 3..=6 => 4, 1 | 2 => 3, 7..=10 => 2, _ => { eprintln!("[bink] surface type {kind} is not supported"); return } };
        let wide = m.w.min((pitch / bytes).saturating_sub(x));
        for r in 0..m.h.min(height.saturating_sub(y)) {
            let src = &m.image[r * m.w * 4..][..wide * 4];
            // SAFETY: the guest passes a locked surface of `height` rows of `pitch` bytes.
            let dst = unsafe { std::slice::from_raw_parts_mut((at + (r + y) * pitch + x * bytes) as *mut u8, wide * bytes) };
            for (s, d) in src.chunks_exact(4).zip(dst.chunks_exact_mut(bytes)) {
                let (b, g, r) = (s[0], s[1], s[2]);
                let (b5, g5, g6, r5) = (b as u16 >> 3, g as u16 >> 3, g as u16 >> 2, r as u16 >> 3);
                match kind {
                    3 | 5 => d.copy_from_slice(&[b, g, r, 255]),
                    4 | 6 => d.copy_from_slice(&[r, g, b, 255]),
                    1 => d.copy_from_slice(&[b, g, r]),
                    2 => d.copy_from_slice(&[r, g, b]),
                    7 => d.copy_from_slice(&(0xf000 | (r as u16 >> 4) << 8 | (g as u16 >> 4) << 4 | b as u16 >> 4).to_le_bytes()),
                    8 | 9 => d.copy_from_slice(&(0x8000 | r5 << 10 | g5 << 5 | b5).to_le_bytes()),
                    _ => d.copy_from_slice(&(r5 << 11 | g6 << 5 | b5).to_le_bytes()),
                }
            }
        }
    });
    Ok(0)
}
fn summary(_: &mut Cpu, a: &[u32]) -> HostResult {
    let h: [u32; 7] = read(a[0]);
    put_bytes(a[1], &[0; 120]);
    let ms = h[2] as u64 * h[6] as u64 * 1000 / h[5].max(1) as u64;
    write(a[1], [h[0], h[1], ms as u32, h[5], h[6], h[5], h[6]]);
    Ok(0)
}
/// BINKSURFACE* for a Direct3D surface.
fn surface_type(_: &mut Cpu, a: &[u32]) -> HostResult {
    Ok(match crate::d3d9::surface_format(a[0]) { 20 => 1, 21 => 5, 22 => 3, 23 => 10, 24 => 9, 25 => 8, 26 => 7, _ => u32::MAX })
}

pub static TABLE: &[Api] = &[
    ("binkw32.dll", "_BinkOpen@8", 2, open),
    ("binkw32.dll", "_BinkClose@4", 1, close),
    ("binkw32.dll", "_BinkDoFrame@4", 1, |_, a| { with(a[0], Movie::decode); Ok(0) }),
    ("binkw32.dll", "_BinkNextFrame@4", 1, next),
    ("binkw32.dll", "_BinkWait@4", 1, |_, a| Ok(with(a[0], |m| m.wait()) as u32)),
    ("binkw32.dll", "_BinkPause@8", 2, pause),
    ("binkw32.dll", "_BinkGoto@12", 3, |_, a| { with(a[0], Movie::restart); Ok(0) }), // only ever to the start
    ("binkw32.dll", "_BinkSetSoundOnOff@8", 2, |_, a| { with(a[0], |m| { m.on = a[1] != 0; openal::movie_volume(m.source, m.on); }); Ok(1) }),
    ("binkw32.dll", "_BinkCopyToBuffer@28", 7, copy),
    ("binkw32.dll", "_BinkGetSummary@8", 2, summary),
    ("binkw32.dll", "_BinkDX9SurfaceType@4", 1, surface_type),
    ("binkw32.dll", "_BinkSetSoundSystem@8", 2, |_, _| Ok(1)),
    ("binkw32.dll", "_BinkOpenDirectSound@4", 1, |_, _| Ok(0)),
];
