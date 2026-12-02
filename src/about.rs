//! About page extras: the clip under the "A Message to Masterstrap" letter, played inside the card.
//! A worker thread decodes it (`win::media`) and paces frames against the audio clock.
use crate::win::media::{self, AudioOut, Frame, Mf, VideoDecoder};
use crate::{log, settings, AboutVideo, AppWindow};
use slint::{ComponentHandle, Image, Rgba8Pixel, SharedPixelBuffer, Weak};
use std::cell::RefCell;
use std::fs;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

/// Ships inside the exe so it plays offline and never depends on an expiring CDN link.
const MESSAGE_VIDEO: &[u8] = include_bytes!("../assets/about/message.mp4");
const LOG_CAT: &str = "About";
/// Frames this far behind the clock are dropped so playback catches up instead of lagging.
const LATE: Duration = Duration::from_millis(120);
const IDLE_WAIT: Duration = Duration::from_secs(3600);
const MAX_WAIT: Duration = Duration::from_millis(30);

#[derive(Clone, Copy)]
enum Cmd {
    Toggle,
    Seek(f32),
    Pause,
}

thread_local! {
    static PLAYER: RefCell<Option<Sender<Cmd>>> = const { RefCell::new(None) };
}

/// Media Foundation reads from a file, so the clip is unpacked to `%APPDATA%\Muttstrap\media` once.
fn clip_path() -> Result<PathBuf, String> {
    let path = settings::app_dir().join("media").join("message-to-masterstrap.mp4");
    if fs::metadata(&path).map(|m| m.len()).ok() != Some(MESSAGE_VIDEO.len() as u64) {
        settings::write_atomic(&path, MESSAGE_VIDEO).map_err(|e| format!("Could not unpack the video: {e}"))?;
    }
    Ok(path)
}

pub fn wire(app: &AppWindow) {
    let v = app.global::<AboutVideo>();
    let weak = app.as_weak();
    v.on_toggle(move || send(&weak, Cmd::Toggle, true));
    let weak = app.as_weak();
    v.on_seek(move |f| send(&weak, Cmd::Seek(f), true));
    let weak = app.as_weak();
    v.on_pause(move || send(&weak, Cmd::Pause, false));
}

/// Hands `cmd` to the player thread, starting one first when `spawn` allows it.
fn send(weak: &Weak<AppWindow>, cmd: Cmd, spawn: bool) {
    PLAYER.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.as_ref().is_some_and(|tx| tx.send(cmd).is_ok()) || !spawn {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let _ = tx.send(cmd);
        let weak = weak.clone();
        thread::spawn(move || {
            if let Err(e) = run(rx, weak.clone()) {
                log::line(LOG_CAT, &format!("Video playback failed: {e}"));
                let _ = weak.upgrade_in_event_loop(move |app| {
                    let v = app.global::<AboutVideo>();
                    v.set_playing(false);
                    v.set_error(format!("Can't play the video here: {e}").into());
                });
            }
        });
        *slot = Some(tx);
    });
}

/// Audio position when a sound device is available, wall time otherwise.
enum Clock {
    Audio(AudioOut),
    Wall { base: Duration, since: Option<Instant> },
}

impl Clock {
    fn now(&self) -> Duration {
        match self {
            Clock::Audio(a) => a.position(),
            Clock::Wall { base, since } => *base + since.map(|s| s.elapsed()).unwrap_or_default(),
        }
    }

    fn start_at(&mut self, t: Duration, paused: bool) {
        match self {
            Clock::Audio(a) => a.play_from(t, paused),
            Clock::Wall { base, since } => {
                *base = t;
                *since = (!paused).then(Instant::now);
            }
        }
    }

    fn pause(&mut self) {
        let now = self.now();
        match self {
            Clock::Audio(a) => a.pause(),
            Clock::Wall { base, since } => {
                *base = now;
                *since = None;
            }
        }
    }

    fn resume(&mut self) {
        match self {
            Clock::Audio(a) => a.resume(),
            Clock::Wall { since, .. } => *since = Some(Instant::now()),
        }
    }
}

fn fmt_time(t: Duration) -> String {
    let s = t.as_secs();
    format!("{}:{:02}", s / 60, s % 60)
}

/// Pushes the latest picture and transport state to the card.
fn show(weak: &Weak<AppWindow>, frame: Option<Frame>, pos: Duration, total: Duration, playing: bool, ended: bool) {
    let pixels = frame.map(|f| SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&f.rgba, f.width, f.height));
    let progress = if total.is_zero() { 0.0 } else { (pos.as_secs_f32() / total.as_secs_f32()).clamp(0.0, 1.0) };
    let text = format!("{} / {}", fmt_time(pos.min(total)), fmt_time(total));
    let _ = weak.upgrade_in_event_loop(move |app| {
        let v = app.global::<AboutVideo>();
        if let Some(px) = pixels {
            v.set_frame(Image::from_rgba8(px));
        }
        v.set_started(true);
        v.set_playing(playing);
        v.set_ended(ended);
        v.set_progress(progress);
        v.set_time_text(text.into());
        v.set_error("".into());
    });
}

struct Player {
    video: VideoDecoder,
    clock: Clock,
    total: Duration,
    next: Option<Frame>,
    video_done: bool,
    started: bool,
    playing: bool,
    ended: bool,
}

impl Player {
    fn restart_at(&mut self, t: Duration) -> Result<(), String> {
        self.video.seek(t)?;
        self.next = None;
        self.video_done = false;
        self.ended = false;
        self.clock.start_at(t, !self.playing);
        Ok(())
    }

    fn handle(&mut self, cmd: Cmd, weak: &Weak<AppWindow>) -> Result<(), String> {
        let mut shown = None;
        match cmd {
            Cmd::Toggle if !self.started || self.ended => {
                self.started = true;
                self.playing = true;
                self.restart_at(Duration::ZERO)?;
            }
            Cmd::Toggle if self.playing => {
                self.playing = false;
                self.clock.pause();
            }
            Cmd::Toggle => {
                self.playing = true;
                self.clock.resume();
            }
            Cmd::Pause => {
                if self.playing {
                    self.playing = false;
                    self.clock.pause();
                }
            }
            Cmd::Seek(f) => {
                self.started = true;
                let t = self.total.mul_f32(f.clamp(0.0, 1.0));
                self.restart_at(t)?;
                if !self.playing {
                    // paused: decode up to the target so the picture follows the seek bar
                    while let Some(frame) = self.video.next_frame()? {
                        if frame.time + LATE >= t {
                            shown = Some(frame);
                            break;
                        }
                    }
                }
            }
        }
        show(weak, shown, self.clock.now(), self.total, self.playing, self.ended);
        Ok(())
    }

    /// Shows the frame that is due; returns how long to wait before the next one.
    fn tick(&mut self, weak: &Weak<AppWindow>) -> Result<Duration, String> {
        if !self.playing {
            return Ok(IDLE_WAIT);
        }
        let now = self.clock.now();
        if self.next.is_none() && !self.video_done {
            self.next = self.video.next_frame()?;
            self.video_done = self.next.is_none();
        }
        match self.next.take() {
            Some(f) if f.time <= now => {
                if now - f.time < LATE {
                    show(weak, Some(f), now, self.total, true, false);
                }
                Ok(Duration::ZERO)
            }
            Some(f) => {
                let wait = (f.time - now).min(MAX_WAIT);
                self.next = Some(f);
                Ok(wait)
            }
            None if now >= self.total => {
                self.playing = false;
                self.ended = true;
                show(weak, None, self.total, self.total, false, true);
                Ok(IDLE_WAIT)
            }
            None => Ok(MAX_WAIT),
        }
    }
}

fn run(rx: Receiver<Cmd>, weak: Weak<AppWindow>) -> Result<(), String> {
    let path = clip_path()?;
    let mf = Mf::load()?;
    let video = VideoDecoder::open(&mf, &path)?;
    let pcm = media::decode_audio(&mf, &path)?;
    let total = pcm.duration();
    let clock = match AudioOut::open(pcm) {
        Ok(audio) => Clock::Audio(audio),
        Err(_) => {
            log::line(LOG_CAT, "No audio output device; playing the video silently.");
            Clock::Wall { base: Duration::ZERO, since: None }
        }
    };
    let mut p = Player { video, clock, total, next: None, video_done: false, started: false, playing: false, ended: false };
    let mut wait = Duration::ZERO;
    loop {
        match rx.recv_timeout(wait) {
            Ok(cmd) => p.handle(cmd, &weak)?,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        }
        wait = p.tick(&weak)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_clip_is_an_mp4() {
        assert!(MESSAGE_VIDEO.len() > 1024);
        assert_eq!(&MESSAGE_VIDEO[4..8], b"ftyp");
    }

    #[test]
    fn clip_decodes_to_frames_and_sound() {
        // CI images without Media Foundation (Windows Server) skip this check
        let Ok(mf) = Mf::load() else { return };
        let path = std::env::temp_dir().join(format!("muttstrap-clip-{}.mp4", std::process::id()));
        fs::write(&path, MESSAGE_VIDEO).unwrap();

        let mut video = VideoDecoder::open(&mf, &path).unwrap();
        let first = video.next_frame().unwrap().expect("first frame");
        assert_eq!((first.width, first.height), (768, 576));
        assert_eq!(first.rgba.len(), 768 * 576 * 4);
        assert!(first.rgba.as_chunks::<4>().0.iter().any(|p| p[0] > 16 || p[1] > 16 || p[2] > 16), "frame is not blank");
        video.seek(Duration::from_secs(20)).unwrap();
        let later = video.next_frame().unwrap().expect("frame after seek");
        assert!(later.time >= Duration::from_secs(15), "seek landed at {:?}", later.time);

        let pcm = media::decode_audio(&mf, &path).unwrap();
        assert!((26.0..28.0).contains(&pcm.duration().as_secs_f32()), "audio lasts {:?}", pcm.duration());
        if let Ok(dir) = std::env::var("MUTTSTRAP_DUMP_FRAME") {
            image::save_buffer(PathBuf::from(dir).join("clip_first_frame.png"), &first.rgba, 768, 576, image::ExtendedColorType::Rgba8).unwrap();
        }
        fs::remove_file(&path).ok();
    }

    #[test]
    fn time_labels_use_minutes_and_padded_seconds() {
        assert_eq!(fmt_time(Duration::from_secs(27)), "0:27");
        assert_eq!(fmt_time(Duration::from_secs(75)), "1:15");
    }
}
