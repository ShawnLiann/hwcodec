// CI-only probe (scratch branch, never part of the change under review).
//
// Question it answers: once the lane's ffmpeg is configured with
// `--enable-encoder=h264_videotoolbox,hevc_videotoolbox`, can the *ffmpeg-level* encoder
// actually be found, opened on AV_PIX_FMT_VIDEOTOOLBOX, and fed a frame whose data[3] is a
// CVPixelBuffer -- i.e. is the "hand the surface to ffmpeg's own encoder" shape runnable in
// this lane, or does it only exist as a symbol?
//
// It is deliberately separate from hwcodec: it links against the lane's static ffmpeg and
// touches nothing in the crate, so a failure here is a fact about ffmpeg + the runner, not
// about the change under review.
//
// The arms are chosen so each one answers a different question:
//   1  h264 / NV12 surface / 720p / allow_sw=0            the shape under test
//   2  h264 / BGRA surface / 720p / allow_sw=0            can the BGRA->NV12 conversion be
//                                                         skipped, i.e. does VT eat a BGRA
//                                                         surface straight from the capturer
//   3  h264 / BGRA surface / 4096x2304 / allow_sw=0       the resolution regime the capture
//                                                         side actually runs at
//   4  h264 / NV12 surface / 720p / allow_sw=1            separates "this runner has no
//                                                         hardware encoder" (3 above, 0
//                                                         here) from "this build cannot open
//                                                         it" (both fail)
//   5  hevc / NV12 surface / 720p / allow_sw=0            control: the codec upstream leaves
//                                                         enabled
//
// Build (the lane script does this):
//   clang -O2 -o "$S/vt-encode-probe" ci/vt-encode-probe.c \
//     -I"$PREFIX/include" "$PREFIX/lib/libavcodec.a" "$PREFIX/lib/libavutil.a" \
//     -framework VideoToolbox -framework CoreMedia -framework CoreVideo \
//     -framework CoreFoundation -framework Security -framework AudioToolbox \
//     -lc++ -lz -lm
//
// Exit: 0 = arm 1 found, opened and produced a packet. 3 = found but would not open.
//       4 = opened but produced no packet. 1 = the encoder is not in this ffmpeg at all.

#include <libavcodec/avcodec.h>
#include <libavutil/opt.h>
#include <libavutil/pixfmt.h>
#include <CoreFoundation/CoreFoundation.h>
#include <CoreVideo/CoreVideo.h>
#include <stdio.h>
#include <string.h>

static void free_pixbuf(void* opaque, uint8_t* data) {
    (void)data;
    if (opaque) CFRelease((CVPixelBufferRef)opaque);
}

static CVPixelBufferRef make_surface(int w, int h, OSType pf, int seed) {
    const void* keys[] = {kCVPixelBufferIOSurfacePropertiesKey};
    CFDictionaryRef io_props = CFDictionaryCreate(kCFAllocatorDefault, NULL, NULL, 0,
                                                  &kCFTypeDictionaryKeyCallBacks,
                                                  &kCFTypeDictionaryValueCallBacks);
    const void* vals[] = {io_props};
    CFDictionaryRef attrs = CFDictionaryCreate(kCFAllocatorDefault, keys, vals, 1,
                                               &kCFTypeDictionaryKeyCallBacks,
                                               &kCFTypeDictionaryValueCallBacks);
    CVPixelBufferRef pb = NULL;
    CVReturn st = CVPixelBufferCreate(kCFAllocatorDefault, w, h, pf, attrs, &pb);
    CFRelease(attrs);
    CFRelease(io_props);
    if (st != kCVReturnSuccess || !pb) {
        printf("[probe] CVPixelBufferCreate failed st=%d\n", (int)st);
        return NULL;
    }
    CVPixelBufferLockBaseAddress(pb, 0);
    // A moving grey ramp, so the encoder cannot dedupe a static picture away.
    if (CVPixelBufferIsPlanar(pb)) {
        size_t planes = CVPixelBufferGetPlaneCount(pb);
        for (size_t p = 0; p < planes; p++) {
            uint8_t* base = (uint8_t*)CVPixelBufferGetBaseAddressOfPlane(pb, p);
            size_t stride = CVPixelBufferGetBytesPerRowOfPlane(pb, p);
            size_t ph = CVPixelBufferGetHeightOfPlane(pb, p);
            for (size_t y = 0; y < ph; y++) memset(base + y * stride, (uint8_t)((y + seed * 4) & 0xFF), stride);
        }
    } else {
        uint8_t* base = (uint8_t*)CVPixelBufferGetBaseAddress(pb);
        size_t stride = CVPixelBufferGetBytesPerRow(pb);
        size_t ph = CVPixelBufferGetHeight(pb);
        for (size_t y = 0; y < ph; y++) memset(base + y * stride, (uint8_t)((y + seed * 4) & 0xFF), stride);
    }
    CVPixelBufferUnlockBaseAddress(pb, 0);
    return pb;
}

// One arm: open `name` at WxH on AV_PIX_FMT_VIDEOTOOLBOX and encode `frames` frames whose
// data[3] carries a real, IOSurface-backed CVPixelBuffer of format `pb_fmt`.
static int arm(const char* name, enum AVPixelFormat sw_fmt, OSType pb_fmt, int allow_sw,
               int w, int h, int frames) {
    int rc;
    const AVCodec* codec = avcodec_find_encoder_by_name(name);
    printf("[probe] find %-18s -> %s\n", name, codec ? "OK" : "NULL");
    if (!codec) return 1;

    AVCodecContext* ctx = avcodec_alloc_context3(codec);
    if (!ctx) return 1;
    ctx->width = w;
    ctx->height = h;
    ctx->pix_fmt = AV_PIX_FMT_VIDEOTOOLBOX;
    ctx->sw_pix_fmt = sw_fmt;
    ctx->time_base = (AVRational){1, 30};
    ctx->framerate = (AVRational){30, 1};
    ctx->bit_rate = 8000000;
    ctx->gop_size = 30;
    av_opt_set(ctx->priv_data, "realtime", "1", 0);
    av_opt_set(ctx->priv_data, "prio_speed", "1", 0);
    av_opt_set(ctx->priv_data, "allow_sw", allow_sw ? "1" : "0", 0);

    rc = avcodec_open2(ctx, codec, NULL);
    printf("[probe] open %s sw_pix_fmt=%d pb_fmt=%c%c%c%c allow_sw=%d %dx%d -> rc=%d\n",
           name, (int)sw_fmt,
           (char)((pb_fmt >> 24) & 0xFF), (char)((pb_fmt >> 16) & 0xFF),
           (char)((pb_fmt >> 8) & 0xFF), (char)(pb_fmt & 0xFF),
           allow_sw, w, h, rc);
    if (rc < 0) {
        char err[256] = {0};
        av_strerror(rc, err, sizeof(err));
        printf("[probe] open failed: %s\n", err);
        avcodec_free_context(&ctx);
        return 3;
    }

    int packets = 0, bytes = 0, keys = 0, annexb_ok = 0, annexb_bad = 0, sent = 0;
    AVPacket* pkt = av_packet_alloc();
    for (int i = 0; i < frames; i++) {
        CVPixelBufferRef pb = make_surface(w, h, pb_fmt, i);
        if (!pb) break;

        AVFrame* f = av_frame_alloc();
        f->format = AV_PIX_FMT_VIDEOTOOLBOX;
        f->width = w;
        f->height = h;
        f->pts = i;
        f->data[3] = (uint8_t*)pb;  // the contract videotoolboxenc.c:2478 reads
        // buf[0] is optional to ffmpeg (it refs it when present); it is what keeps the
        // surface alive for the encoder's lifetime, so the free callback releases it.
        f->buf[0] = av_buffer_create((uint8_t*)pb, 0, free_pixbuf, (void*)pb, 0);
        if (!f->buf[0]) {
            printf("[probe] av_buffer_create failed\n");
            av_frame_free(&f);
            CFRelease(pb);
            break;
        }
        rc = avcodec_send_frame(ctx, f);
        av_frame_free(&f);  // releases f->buf[0] -> free_pixbuf -> CFRelease(pb)
        if (rc < 0) {
            char err[256] = {0};
            av_strerror(rc, err, sizeof(err));
            printf("[probe] send_frame %d -> rc=%d (%s)\n", i, rc, err);
            break;
        }
        sent++;
        while ((rc = avcodec_receive_packet(ctx, pkt)) == 0) {
            packets++;
            bytes += pkt->size;
            if (pkt->flags & AV_PKT_FLAG_KEY) keys++;
            if (pkt->size >= 4 && pkt->data[0] == 0 && pkt->data[1] == 0 && pkt->data[2] == 0 && pkt->data[3] == 1)
                annexb_ok++;
            else
                annexb_bad++;
            av_packet_unref(pkt);
        }
        if (rc != AVERROR(EAGAIN) && rc != AVERROR_EOF) break;
    }
    av_packet_free(&pkt);
    avcodec_free_context(&ctx);
    printf("[probe] %s: sent=%d packets=%d bytes=%d keys=%d annexb_ok=%d annexb_bad=%d\n",
           name, sent, packets, bytes, keys, annexb_ok, annexb_bad);
    return packets > 0 ? 0 : 4;
}

int main(void) {
    printf("[probe] ffmpeg %s / libavcodec %u\n", av_version_info(), avcodec_version());

    int a1 = arm("h264_videotoolbox", AV_PIX_FMT_NV12, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, 0, 1280, 720, 10);
    printf("[probe] RESULT 1 h264 NV12-surface 720p allow_sw=0 -> %d\n", a1);
    int a2 = arm("h264_videotoolbox", AV_PIX_FMT_BGRA, kCVPixelFormatType_32BGRA, 0, 1280, 720, 10);
    printf("[probe] RESULT 2 h264 BGRA-surface 720p allow_sw=0 -> %d\n", a2);
    int a3 = arm("h264_videotoolbox", AV_PIX_FMT_BGRA, kCVPixelFormatType_32BGRA, 0, 4096, 2304, 10);
    printf("[probe] RESULT 3 h264 BGRA-surface 4096x2304 allow_sw=0 -> %d\n", a3);
    int a4 = arm("h264_videotoolbox", AV_PIX_FMT_NV12, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, 1, 1280, 720, 10);
    printf("[probe] RESULT 4 h264 NV12-surface 720p allow_sw=1 -> %d\n", a4);
    int a5 = arm("hevc_videotoolbox", AV_PIX_FMT_NV12, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, 0, 1280, 720, 10);
    printf("[probe] RESULT 5 hevc NV12-surface 720p allow_sw=0 (control) -> %d\n", a5);
    return a1;
}
