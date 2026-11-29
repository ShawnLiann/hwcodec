//! macOS encode entry that accepts a CVPixelBuffer directly.
//!
//! `vt_pixbuf_encode.mm` holds the VideoToolbox session; this file is the Rust side that
//! hwcodec's encoder calls when the frame arrived as a pixel buffer instead of a RAM slice.
//!
use crate::common::DataFormat;
use std::{
    ffi::c_void,
    os::raw::c_int,
    sync::{Arc, Mutex},
};

#[repr(C)]
pub struct VTPixbufEncoder {
    _private: [u8; 0],
}

type RawCallback = unsafe extern "C" fn(*const u8, c_int, i64, c_int, *const c_void);

extern "C" {
    fn vt_pixbuf_new(
        width: c_int,
        height: c_int,
        codec: c_int,
        fps: c_int,
        kbps: c_int,
        gop: c_int,
        cb: Option<RawCallback>,
        obj: *const c_void,
    ) -> *mut VTPixbufEncoder;
    fn vt_pixbuf_encode(enc: *mut VTPixbufEncoder, cvpixelbuffer: *mut c_void, pts: i64) -> c_int;
    fn vt_pixbuf_set_bitrate(enc: *mut VTPixbufEncoder, kbps: c_int);
    fn vt_pixbuf_free(enc: *mut VTPixbufEncoder);
}

pub struct Frame {
    pub data: Vec<u8>,
    pub pts: i64,
    pub key: bool,
}

struct Sink {
    frames: Mutex<Vec<Frame>>,
}

unsafe extern "C" fn on_frame(data: *const u8, size: c_int, pts: i64, key: c_int, obj: *const c_void) {
    if obj.is_null() || data.is_null() || size <= 0 {
        return;
    }
    let sink = &*(obj as *const Sink);
    let slice = std::slice::from_raw_parts(data, size as usize);
    if let Ok(mut frames) = sink.frames.lock() {
        frames.push(Frame {
            data: slice.to_vec(),
            pts,
            key: key != 0,
        });
    }
}

/// One VideoToolbox session fed with BGRA pixel buffers. Dropping it flushes and releases.
pub struct VTEncoder {
    enc: *mut VTPixbufEncoder,
    sink: Arc<Sink>,
}

// The VT session is documented as safe to submit to from one thread at a time; hwcodec already
// serialises encoding per encoder instance.
unsafe impl Send for VTEncoder {}

impl VTEncoder {
    pub fn new(
        width: i32,
        height: i32,
        format: DataFormat,
        fps: i32,
        kbps: i32,
        gop: i32,
    ) -> Option<Self> {
        let sink = Arc::new(Sink {
            frames: Mutex::new(Vec::new()),
        });
        let codec = match format {
            DataFormat::H264 => 0,
            DataFormat::H265 => 1,
            _ => return None,
        };
        let enc = unsafe {
            vt_pixbuf_new(
                width,
                height,
                codec,
                fps,
                kbps,
                gop,
                Some(on_frame),
                Arc::as_ptr(&sink) as *const c_void,
            )
        };
        if enc.is_null() {
            return None;
        }
        Some(Self { enc, sink })
    }

    /// `cvpixelbuffer` must be a BGRA `CVPixelBufferRef` (IOSurface-backed is fine, that is the
    /// point). The wrapper tags it BT.601 if it carries no matrix attachment.
    pub fn encode(
        &self,
        cvpixelbuffer: *mut c_void,
        pts_ms: i64,
    ) -> Result<Vec<Frame>, Box<dyn std::error::Error>> {
        let rc = unsafe { vt_pixbuf_encode(self.enc, cvpixelbuffer, pts_ms) };
        if rc != 0 {
            let e = format!("vt_pixbuf_encode rc={rc}");
            return Err(e.into());
        }
        self.drain()
    }

    /// Applies to the live session too, so a quality change does not need a new encoder.
    pub fn set_bitrate(&self, kbps: i32) {
        unsafe { vt_pixbuf_set_bitrate(self.enc, kbps) }
    }

    fn drain(&self) -> Result<Vec<Frame>, Box<dyn std::error::Error>> {
        let mut frames = self
            .sink
            .frames
            .lock()
            .map_err(|e| format!("frame sink poisoned: {e}"))?;
        let out: Vec<Frame> = frames.drain(..).collect();
        Ok(out)
    }
}

impl Drop for VTEncoder {
    fn drop(&mut self) {
        if !self.enc.is_null() {
            unsafe { vt_pixbuf_free(self.enc) };
            self.enc = std::ptr::null_mut();
        }
    }
}
