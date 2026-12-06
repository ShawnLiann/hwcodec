//! The encoder-side surface contract: a CVPixelBuffer goes in through
//! `Encoder::encode_surface` and packets come out, with no software frame in
//! between.
//!
//! `cargo test --test macos_encode_surface -- --nocapture` (macOS only).

#![cfg(target_os = "macos")]

use hwcodec::{
    common::{Quality::*, RateControl::*},
    ffmpeg::AVPixelFormat::*,
    ffmpeg_ram::encode::{EncodeContext, Encoder},
};
use std::ffi::c_void;

#[link(name = "CoreVideo", kind = "framework")]
extern "C" {
    fn CVPixelBufferCreate(
        allocator: *const c_void,
        width: usize,
        height: usize,
        pixel_format_type: u32,
        pixel_buffer_attributes: *const c_void,
        pixel_buffer_out: *mut *mut c_void,
    ) -> i32;
    fn CVPixelBufferRelease(pixelbuffer: *mut c_void);
    fn CVPixelBufferLockBaseAddress(pixelbuffer: *mut c_void, flags: u64) -> i32;
    fn CVPixelBufferUnlockBaseAddress(pixelbuffer: *mut c_void, flags: u64) -> i32;
    fn CVPixelBufferGetBaseAddress(pixelbuffer: *mut c_void) -> *mut c_void;
    fn CVPixelBufferGetBytesPerRow(pixelbuffer: *mut c_void) -> usize;
    fn CVPixelBufferGetBaseAddressOfPlane(pixelbuffer: *mut c_void, plane: usize) -> *mut c_void;
    fn CVPixelBufferGetBytesPerRowOfPlane(pixelbuffer: *mut c_void, plane: usize) -> usize;
    fn CVPixelBufferGetHeightOfPlane(pixelbuffer: *mut c_void, plane: usize) -> usize;
    fn CVPixelBufferGetPlaneCount(pixelbuffer: *mut c_void) -> usize;
    fn CVPixelBufferIsPlanar(pixelbuffer: *mut c_void) -> bool;
    fn CVPixelBufferGetIOSurface(pixelbuffer: *mut c_void) -> *mut c_void;
    static kCVPixelBufferIOSurfacePropertiesKey: *const c_void;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFDictionaryCreate(
        allocator: *const c_void,
        keys: *const *const c_void,
        values: *const *const c_void,
        num_values: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> *const c_void;
    fn CFRelease(cf: *const c_void);
    static kCFTypeDictionaryKeyCallBacks: u8;
    static kCFTypeDictionaryValueCallBacks: u8;
}

const FORMAT_420V: u32 = 0x3432_3076; // '420v'
const FORMAT_BGRA: u32 = 0x4247_5241; // 'BGRA'

unsafe fn dictionary(
    num_values: isize,
    keys: *const *const c_void,
    values: *const *const c_void,
) -> *const c_void {
    CFDictionaryCreate(
        std::ptr::null(),
        keys,
        values,
        num_values,
        &kCFTypeDictionaryKeyCallBacks as *const u8 as *const c_void,
        &kCFTypeDictionaryValueCallBacks as *const u8 as *const c_void,
    )
}

/// A gradient-filled, IOSurface-backed buffer of `format`. Frames differ so
/// the encoder cannot dedupe them away.
unsafe fn pixel_buffer(width: usize, height: usize, format: u32, seed: u8) -> *mut c_void {
    let io_properties = dictionary(0, std::ptr::null(), std::ptr::null());
    let keys = [kCVPixelBufferIOSurfacePropertiesKey];
    let values = [io_properties];
    let attributes = dictionary(1, keys.as_ptr(), values.as_ptr());

    let mut pixelbuffer: *mut c_void = std::ptr::null_mut();
    let status = CVPixelBufferCreate(
        std::ptr::null(),
        width,
        height,
        format,
        attributes,
        &mut pixelbuffer,
    );
    CFRelease(attributes);
    CFRelease(io_properties);
    assert_eq!(status, 0, "CVPixelBufferCreate({format:#x}) failed");
    assert!(!pixelbuffer.is_null());

    assert_eq!(CVPixelBufferLockBaseAddress(pixelbuffer, 0), 0);
    if CVPixelBufferIsPlanar(pixelbuffer) {
        for plane in 0..CVPixelBufferGetPlaneCount(pixelbuffer) {
            let base = CVPixelBufferGetBaseAddressOfPlane(pixelbuffer, plane) as *mut u8;
            let stride = CVPixelBufferGetBytesPerRowOfPlane(pixelbuffer, plane);
            let rows = CVPixelBufferGetHeightOfPlane(pixelbuffer, plane);
            for row in 0..rows {
                std::ptr::write_bytes(base.add(row * stride), seed.wrapping_add(row as u8), stride);
            }
        }
    } else {
        let base = CVPixelBufferGetBaseAddress(pixelbuffer) as *mut u8;
        let stride = CVPixelBufferGetBytesPerRow(pixelbuffer);
        for row in 0..height {
            std::ptr::write_bytes(base.add(row * stride), seed.wrapping_add(row as u8), stride);
        }
    }
    assert_eq!(CVPixelBufferUnlockBaseAddress(pixelbuffer, 0), 0);
    assert!(
        !CVPixelBufferGetIOSurface(pixelbuffer).is_null(),
        "the buffer has to be IOSurface-backed"
    );
    pixelbuffer
}

fn context(pixfmt: hwcodec::ffmpeg::AVPixelFormat) -> EncodeContext {
    let _ = env_logger::builder()
        .filter_level(log::LevelFilter::Debug)
        .try_init();
    EncodeContext {
        name: "h264_videotoolbox".to_owned(),
        mc_name: None,
        width: 640,
        height: 480,
        pixfmt,
        align: 1,
        fps: 30,
        gop: 30,
        rc: RC_CBR,
        quality: Quality_Default,
        kbs: 500,
        q: -1,
        thread_count: 1,
    }
}

fn is_annex_b(packet: &[u8]) -> bool {
    packet.starts_with(&[0, 0, 0, 1]) || packet.starts_with(&[0, 0, 1])
}

/// Five frames in, at least one packet out, and the first packet is a
/// keyframe in Annex-B. A missing `buf[0]` makes the frame a flush request
/// instead, which shows up here as zero packets.
fn encode_five(format: u32, pixfmt: hwcodec::ffmpeg::AVPixelFormat) {
    let mut encoder = Encoder::new_surface(context(pixfmt)).expect("surface encoder");
    let mut packets = 0;
    let mut first_key = None;
    for i in 0..5u8 {
        let pixelbuffer = unsafe { pixel_buffer(640, 480, format, i * 8) };
        // A negative return means "no packet for this frame", not "stop": the
        // first frames can sit in the encoder's pipeline. The final count is
        // what says whether the surface path works.
        if let Ok(frames) = encoder.encode_surface(pixelbuffer, i as i64 * 33) {
            for frame in frames.iter() {
                if packets == 0 {
                    first_key = Some(frame.key);
                    assert!(is_annex_b(&frame.data), "packet is not Annex-B");
                }
                packets += 1;
            }
        }
        unsafe { CVPixelBufferRelease(pixelbuffer) };
    }
    assert!(packets >= 1, "no packet came out of five frames");
    assert_eq!(first_key, Some(1), "the first packet has to be a keyframe");
}

#[test]
fn nv12_surface_encodes() {
    encode_five(FORMAT_420V, AV_PIX_FMT_NV12);
}

#[test]
fn bgra_surface_encodes() {
    // VT takes a BGRA surface directly (measured with the lane probe), so the
    // API must not grow an "NV12 only" assumption.
    encode_five(FORMAT_BGRA, AV_PIX_FMT_BGRA);
}

#[test]
fn surface_guards_reject_the_wrong_encoder_and_a_null_buffer() {
    let mut surface = Encoder::new_surface(context(AV_PIX_FMT_NV12)).expect("surface encoder");
    assert!(surface.encode_surface(std::ptr::null_mut(), 0).is_err());

    let mut ram = Encoder::new(context(AV_PIX_FMT_NV12)).expect("ram encoder");
    assert!(
        ram.encode_surface(std::ptr::null_mut(), 0).is_err(),
        "the yuv encoder is not a surface encoder"
    );

    let yuv = vec![0u8; 640 * 480 * 3 / 2];
    assert!(
        surface.encode(&yuv, 0).is_err(),
        "the yuv entry is an error on a surface encoder"
    );
}
