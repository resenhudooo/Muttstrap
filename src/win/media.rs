//! In-app clip playback: Media Foundation decodes the H.264 video to RGB frames and the AAC audio
//! to PCM, and waveOut plays the PCM (its position is the clock the video follows).
//! Media Foundation is loaded at runtime: Windows N and Server editions can lack it, and a
//! load-time import would stop the whole exe from starting there.
use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr::null_mut;
use std::time::Duration;
use windows::core::{Interface, GUID, HRESULT, PCWSTR, PSTR};
use windows::Win32::Media::Audio::{
    waveOutClose, waveOutGetPosition, waveOutOpen, waveOutPause, waveOutPrepareHeader, waveOutReset,
    waveOutRestart, waveOutUnprepareHeader, waveOutWrite, CALLBACK_NULL, HWAVEOUT, WAVEFORMATEX, WAVEHDR,
    WAVE_FORMAT_PCM, WAVE_MAPPER,
};
use windows::Win32::Media::MediaFoundation::{
    IMFAttributes, IMFMediaType, IMFSourceReader, MFAudioFormat_PCM, MFMediaType_Audio, MFMediaType_Video,
    MFVideoFormat_RGB32, MFSTARTUP_NOSOCKET, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE,
    MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, MF_VERSION,
};
use windows::Win32::Media::{MMTIME, TIME_BYTES};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::System::Variant::VT_I8;
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

const FIRST_VIDEO: u32 = 0xFFFF_FFFC;
const FIRST_AUDIO: u32 = 0xFFFF_FFFD;
const ALL_STREAMS: u32 = 0xFFFF_FFFE;
const FLAG_END_OF_STREAM: u32 = 0x2;
const FLAG_TYPE_CHANGED: u32 = 0x20;

type RawProc = unsafe extern "system" fn() -> isize;
type StartupFn = unsafe extern "system" fn(u32, u32) -> HRESULT;
type CreateAttributesFn = unsafe extern "system" fn(*mut *mut c_void, u32) -> HRESULT;
type CreateMediaTypeFn = unsafe extern "system" fn(*mut *mut c_void) -> HRESULT;
type CreateReaderFn = unsafe extern "system" fn(PCWSTR, *mut c_void, *mut *mut c_void) -> HRESULT;

fn hr(h: HRESULT, what: &str) -> Result<(), String> {
    h.ok().map_err(|e| format!("{what}: {e}"))
}

fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
    s.encode_wide().chain([0]).collect()
}

fn proc_address(dll: &str, name: &str) -> Option<RawProc> {
    let dll = wide(std::ffi::OsStr::new(dll));
    let name = format!("{name}\0");
    // SAFETY: both strings are NUL-terminated and outlive the calls.
    unsafe {
        let module = LoadLibraryW(dll.as_ptr());
        if module.is_null() {
            return None;
        }
        GetProcAddress(module, name.as_ptr())
    }
}

/// The few Media Foundation entry points the player needs, resolved at runtime.
pub struct Mf {
    create_attributes: CreateAttributesFn,
    create_media_type: CreateMediaTypeFn,
    create_reader: CreateReaderFn,
}

impl Mf {
    /// Loads Media Foundation and starts it for the calling thread.
    pub fn load() -> Result<Self, String> {
        const MISSING: &str = "Windows Media Foundation is missing (on Windows N, install the Media Feature Pack)";
        let startup = proc_address("mfplat.dll", "MFStartup").ok_or(MISSING)?;
        let attrs = proc_address("mfplat.dll", "MFCreateAttributes").ok_or(MISSING)?;
        let media_type = proc_address("mfplat.dll", "MFCreateMediaType").ok_or(MISSING)?;
        let reader = proc_address("mfreadwrite.dll", "MFCreateSourceReaderFromURL").ok_or(MISSING)?;
        // SAFETY: the pointers come from GetProcAddress for exports with exactly these signatures.
        unsafe {
            // S_FALSE / RPC_E_CHANGED_MODE only mean COM was already set up on this thread
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let startup = std::mem::transmute::<RawProc, StartupFn>(startup);
            hr(startup(MF_VERSION, MFSTARTUP_NOSOCKET), "MFStartup")?;
            Ok(Self {
                create_attributes: std::mem::transmute::<RawProc, CreateAttributesFn>(attrs),
                create_media_type: std::mem::transmute::<RawProc, CreateMediaTypeFn>(media_type),
                create_reader: std::mem::transmute::<RawProc, CreateReaderFn>(reader),
            })
        }
    }

    fn reader(&self, path: &Path, video_processing: bool) -> Result<IMFSourceReader, String> {
        let url = wide(path.as_os_str());
        // SAFETY: out-pointers are written by Media Foundation on success and wrapped exactly once.
        unsafe {
            let mut raw = null_mut();
            hr((self.create_attributes)(&mut raw, 1), "MFCreateAttributes")?;
            let attrs = IMFAttributes::from_raw(raw);
            if video_processing {
                // converts the decoder's NV12 output to RGB32
                attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1).map_err(|e| e.to_string())?;
            }
            let mut raw = null_mut();
            hr((self.create_reader)(PCWSTR(url.as_ptr()), attrs.as_raw(), &mut raw), "Open video")?;
            Ok(IMFSourceReader::from_raw(raw))
        }
    }

    fn select_output(&self, reader: &IMFSourceReader, stream: u32, major: &GUID, sub: &GUID) -> Result<(), String> {
        // SAFETY: plain COM calls on live interfaces.
        unsafe {
            let mut raw = null_mut();
            hr((self.create_media_type)(&mut raw), "MFCreateMediaType")?;
            let mt = IMFMediaType::from_raw(raw);
            let set = || -> windows::core::Result<()> {
                mt.SetGUID(&MF_MT_MAJOR_TYPE, major)?;
                mt.SetGUID(&MF_MT_SUBTYPE, sub)?;
                if *sub == MFAudioFormat_PCM {
                    mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
                }
                reader.SetStreamSelection(ALL_STREAMS, false)?;
                reader.SetStreamSelection(stream, true)?;
                reader.SetCurrentMediaType(stream, None, &mt)
            };
            set().map_err(|e| format!("Unsupported clip format: {e}"))
        }
    }
}

/// One decoded picture, already converted to RGBA.
pub struct Frame {
    pub time: Duration,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

pub struct VideoDecoder {
    reader: IMFSourceReader,
    width: u32,
    height: u32,
    stride: i32,
}

impl VideoDecoder {
    pub fn open(mf: &Mf, path: &Path) -> Result<Self, String> {
        let reader = mf.reader(path, true)?;
        mf.select_output(&reader, FIRST_VIDEO, &MFMediaType_Video, &MFVideoFormat_RGB32)?;
        let mut dec = Self { reader, width: 0, height: 0, stride: 0 };
        dec.read_format()?;
        Ok(dec)
    }

    fn read_format(&mut self) -> Result<(), String> {
        // SAFETY: plain COM calls on a live reader.
        unsafe {
            let mt = self.reader.GetCurrentMediaType(FIRST_VIDEO).map_err(|e| e.to_string())?;
            let size = mt.GetUINT64(&MF_MT_FRAME_SIZE).map_err(|e| e.to_string())?;
            self.width = (size >> 32) as u32;
            self.height = size as u32;
            // negative stride = bottom-up rows; absent means tightly packed top-down
            self.stride = mt.GetUINT32(&MF_MT_DEFAULT_STRIDE).map(|s| s as i32).unwrap_or(self.width as i32 * 4);
        }
        Ok(())
    }

    /// Jumps to the key frame at or before `t`; later frames continue from there.
    pub fn seek(&mut self, t: Duration) -> Result<(), String> {
        let mut pos = PROPVARIANT::default();
        // SAFETY: a VT_I8 PROPVARIANT owns no memory, so filling the union by hand is sound.
        unsafe {
            let v = &mut pos.Anonymous.Anonymous;
            v.vt = VT_I8;
            v.Anonymous.hVal = (t.as_nanos() / 100) as i64;
            self.reader.SetCurrentPosition(&GUID::zeroed(), &pos).map_err(|e| format!("Seek failed: {e}"))
        }
    }

    /// Next frame in decode order, or `None` at the end of the clip.
    pub fn next_frame(&mut self) -> Result<Option<Frame>, String> {
        loop {
            let (mut flags, mut ts, mut sample) = (0u32, 0i64, None);
            // SAFETY: out-pointers live for the duration of the synchronous call.
            unsafe {
                self.reader
                    .ReadSample(FIRST_VIDEO, 0, None, Some(&mut flags), Some(&mut ts), Some(&mut sample))
                    .map_err(|e| format!("Video decode failed: {e}"))?;
            }
            if flags & FLAG_TYPE_CHANGED != 0 {
                self.read_format()?;
            }
            if flags & FLAG_END_OF_STREAM != 0 {
                return Ok(None);
            }
            let Some(sample) = sample else { continue };
            // SAFETY: the buffer stays locked while `src` is read, then is unlocked.
            let rgba = unsafe {
                let buf = sample.ConvertToContiguousBuffer().map_err(|e| e.to_string())?;
                let (mut ptr, mut len) = (null_mut(), 0u32);
                buf.Lock(&mut ptr, None, Some(&mut len)).map_err(|e| e.to_string())?;
                let src = std::slice::from_raw_parts(ptr, len as usize);
                let out = bgrx_to_rgba(src, self.width, self.height, self.stride);
                let _ = buf.Unlock();
                out
            };
            let Some(rgba) = rgba else { continue };
            let time = Duration::from_nanos(ts.max(0) as u64 * 100);
            return Ok(Some(Frame { time, width: self.width, height: self.height, rgba }));
        }
    }
}

/// Media Foundation RGB32 is B,G,R,X per pixel; Slint wants R,G,B,A. `None` if the buffer is short.
pub fn bgrx_to_rgba(src: &[u8], width: u32, height: u32, stride: i32) -> Option<Vec<u8>> {
    let (w, h) = (width as usize, height as usize);
    let row = stride.unsigned_abs() as usize;
    if w == 0 || h == 0 || row < w * 4 || src.len() < row * (h - 1) + w * 4 {
        return None;
    }
    let mut out = Vec::with_capacity(w * h * 4);
    for y in 0..h {
        let src_y = if stride < 0 { h - 1 - y } else { y };
        for [b, g, r, _] in src[src_y * row..src_y * row + w * 4].as_chunks::<4>().0 {
            out.extend_from_slice(&[*r, *g, *b, 255]);
        }
    }
    Some(out)
}

/// The clip's whole soundtrack as 16-bit PCM (about 4.7 MB for 27 s of 44.1 kHz stereo).
pub struct Pcm {
    pub channels: u16,
    pub rate: u32,
    pub block_align: u16,
    pub data: Vec<u8>,
}

impl Pcm {
    fn bytes_per_sec(&self) -> u64 {
        u64::from(self.rate) * u64::from(self.block_align)
    }

    pub fn duration(&self) -> Duration {
        Duration::from_secs_f64(self.data.len() as f64 / self.bytes_per_sec().max(1) as f64)
    }

    fn offset_of(&self, t: Duration) -> usize {
        let block = usize::from(self.block_align.max(1));
        let raw = (t.as_secs_f64() * self.bytes_per_sec() as f64) as usize;
        (raw / block * block).min(self.data.len())
    }
}

pub fn decode_audio(mf: &Mf, path: &Path) -> Result<Pcm, String> {
    let reader = mf.reader(path, false)?;
    mf.select_output(&reader, FIRST_AUDIO, &MFMediaType_Audio, &MFAudioFormat_PCM)?;
    // SAFETY: plain COM calls; each locked buffer is copied and unlocked before the next read.
    unsafe {
        let mt = reader.GetCurrentMediaType(FIRST_AUDIO).map_err(|e| e.to_string())?;
        let channels = mt.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS).map_err(|e| e.to_string())? as u16;
        let rate = mt.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND).map_err(|e| e.to_string())?;
        let block_align = mt.GetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT).map(|b| b as u16).unwrap_or(channels * 2);
        let mut data = Vec::new();
        loop {
            let (mut flags, mut sample) = (0u32, None);
            reader
                .ReadSample(FIRST_AUDIO, 0, None, Some(&mut flags), None, Some(&mut sample))
                .map_err(|e| format!("Audio decode failed: {e}"))?;
            if let Some(sample) = sample {
                let buf = sample.ConvertToContiguousBuffer().map_err(|e| e.to_string())?;
                let (mut ptr, mut len) = (null_mut(), 0u32);
                buf.Lock(&mut ptr, None, Some(&mut len)).map_err(|e| e.to_string())?;
                data.extend_from_slice(std::slice::from_raw_parts(ptr, len as usize));
                let _ = buf.Unlock();
            }
            if flags & FLAG_END_OF_STREAM != 0 {
                break;
            }
        }
        Ok(Pcm { channels, rate, block_align, data })
    }
}

/// Plays a `Pcm` through the default output device; `position()` is the playback clock.
pub struct AudioOut {
    hwo: HWAVEOUT,
    // boxed so its address stays fixed while the device owns it
    hdr: Box<WAVEHDR>,
    queued: bool,
    base: usize,
    pcm: Pcm,
}

// SAFETY: the handle and header are only used from the thread that owns the AudioOut.
unsafe impl Send for AudioOut {}

impl AudioOut {
    /// `Err` hands the PCM back when no output device can be opened.
    pub fn open(pcm: Pcm) -> Result<Self, Pcm> {
        let fmt = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: pcm.channels,
            nSamplesPerSec: pcm.rate,
            nAvgBytesPerSec: pcm.rate * u32::from(pcm.block_align),
            nBlockAlign: pcm.block_align,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        let mut hwo = HWAVEOUT::default();
        // SAFETY: `fmt` and `hwo` outlive the synchronous call.
        let rc = unsafe { waveOutOpen(Some(&mut hwo), WAVE_MAPPER, &fmt, None, None, CALLBACK_NULL) };
        if rc != 0 {
            return Err(pcm);
        }
        Ok(Self { hwo, hdr: Box::default(), queued: false, base: 0, pcm })
    }

    fn unqueue(&mut self) {
        if self.queued {
            // SAFETY: the header was prepared on this device; reset returns it before unprepare.
            unsafe {
                waveOutReset(self.hwo);
                waveOutUnprepareHeader(self.hwo, &mut *self.hdr, size_of::<WAVEHDR>() as u32);
            }
            self.queued = false;
        }
    }

    /// (Re)starts the soundtrack at `t`, left paused when `paused`.
    pub fn play_from(&mut self, t: Duration, paused: bool) {
        self.unqueue();
        self.base = self.pcm.offset_of(t);
        let rest = &self.pcm.data[self.base..];
        *self.hdr = WAVEHDR { lpData: PSTR(rest.as_ptr() as *mut u8), dwBufferLength: rest.len() as u32, ..Default::default() };
        if rest.is_empty() {
            return;
        }
        let size = size_of::<WAVEHDR>() as u32;
        // SAFETY: `pcm.data` is never resized while queued, and the boxed header has a fixed address.
        unsafe {
            if paused {
                waveOutPause(self.hwo);
            } else {
                waveOutRestart(self.hwo);
            }
            if waveOutPrepareHeader(self.hwo, &mut *self.hdr, size) == 0 {
                self.queued = waveOutWrite(self.hwo, &mut *self.hdr, size) == 0;
            }
        }
    }

    pub fn pause(&self) {
        // SAFETY: valid open device handle.
        unsafe { waveOutPause(self.hwo) };
    }

    pub fn resume(&self) {
        // SAFETY: valid open device handle.
        unsafe { waveOutRestart(self.hwo) };
    }

    pub fn position(&self) -> Duration {
        let mut t = MMTIME { wType: TIME_BYTES, ..Default::default() };
        // SAFETY: `t` outlives the call; TIME_BYTES makes the device fill `u.cb`.
        let played = unsafe {
            if waveOutGetPosition(self.hwo, &mut t, size_of::<MMTIME>() as u32) != 0 || t.wType != TIME_BYTES {
                0
            } else {
                t.u.cb as usize
            }
        };
        let at = (self.base + played).min(self.pcm.data.len());
        Duration::from_secs_f64(at as f64 / self.pcm.bytes_per_sec().max(1) as f64)
    }
}

impl Drop for AudioOut {
    fn drop(&mut self) {
        self.unqueue();
        // SAFETY: nothing is queued any more, so the device can close.
        unsafe { waveOutClose(self.hwo) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bgrx_rows_flip_for_negative_stride_and_swap_channels() {
        // 1x2 image: top pixel blue-ish, bottom pixel red-ish, stored bottom-up
        let src = [0x00, 0x00, 0xFF, 0x00, 0xFF, 0x00, 0x00, 0x00];
        assert_eq!(bgrx_to_rgba(&src, 1, 2, -4).unwrap(), vec![0, 0, 255, 255, 255, 0, 0, 255]);
        assert_eq!(bgrx_to_rgba(&src, 1, 2, 4).unwrap(), vec![255, 0, 0, 255, 0, 0, 255, 255]);
        assert!(bgrx_to_rgba(&src[..6], 1, 2, 4).is_none());
    }

    #[test]
    fn pcm_offsets_stay_on_sample_boundaries() {
        let pcm = Pcm { channels: 2, rate: 44_100, block_align: 4, data: vec![0; 44_100 * 4] };
        assert_eq!(pcm.duration(), Duration::from_secs(1));
        assert_eq!(pcm.offset_of(Duration::from_millis(500)) % 4, 0);
        assert_eq!(pcm.offset_of(Duration::from_secs(9)), pcm.data.len());
    }
}
