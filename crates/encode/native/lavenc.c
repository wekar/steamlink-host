// In-process screen capture + H.264 encoding through libavfilter/libavcodec.
//
// The FFmpeg libraries are loaded at run time (LoadLibrary / dlopen), so the
// host still starts without them and falls back to the ffmpeg CLI. Struct
// layouts come from the headers this file is compiled against, so the DLLs
// must have the same major versions (checked when loading).
//
// What this gives over the CLI (and what Steam's own NVENC stage does):
//  - an IDR on demand (after the box lost data), no encoder restart;
//  - live bitrate changes (nvEncReconfigureEncoder / x264_encoder_reconfig);
//  - one packet per frame, no stream parsing.

#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <libavcodec/avcodec.h>
#include <libavfilter/avfilter.h>
#include <libavfilter/buffersink.h>
#include <libavfilter/buffersrc.h>
#include <libavformat/avformat.h>
#include <libavdevice/avdevice.h>
#include <libswresample/version_major.h>
#include <libswscale/version_major.h>
#include <libavutil/opt.h>
#include <libavutil/hwcontext.h>

#ifdef _WIN32
#include <windows.h>
typedef HMODULE lib_t;
#else
#include <dlfcn.h>
typedef void *lib_t;
#endif

#define STR2(x) #x
#define STR(x) STR2(x)

#define FN(name) static __typeof__(&name) p_##name
FN(av_frame_alloc);
FN(av_frame_free);
FN(av_frame_unref);
FN(av_frame_get_buffer);
FN(av_frame_make_writable);
FN(av_dict_set);
FN(av_dict_free);
FN(av_strerror);
FN(av_log_set_level);
FN(av_buffer_ref);
FN(av_buffer_unref);
FN(avcodec_find_encoder_by_name);
FN(avcodec_alloc_context3);
FN(avcodec_open2);
FN(avcodec_send_frame);
FN(avcodec_receive_packet);
FN(avcodec_free_context);
FN(av_packet_alloc);
FN(av_packet_free);
FN(av_packet_unref);
FN(avfilter_graph_alloc);
FN(avfilter_graph_parse2);
FN(avfilter_graph_config);
FN(avfilter_graph_free);
FN(avfilter_graph_get_filter);
FN(avfilter_inout_free);
FN(av_buffersink_get_frame);
FN(av_buffersink_get_hw_frames_ctx);
FN(av_buffersink_get_format);
FN(av_buffersink_get_w);
FN(av_buffersink_get_h);
FN(av_buffersink_get_time_base);
FN(av_dict_parse_string);
FN(av_hwdevice_ctx_create);
FN(avcodec_find_decoder);
FN(avcodec_parameters_to_context);
FN(avcodec_send_packet);
FN(avcodec_receive_frame);
FN(av_buffersrc_add_frame_flags);
FN(av_find_input_format);
FN(avformat_open_input);
FN(avformat_find_stream_info);
FN(av_find_best_stream);
FN(av_read_frame);
FN(avformat_close_input);
FN(avdevice_register_all);
FN(avutil_version);
FN(avcodec_version);
FN(avfilter_version);

static int g_loaded;
static char g_load_error[512];

static lib_t open_lib(const char *dir, const char *win_name, const char *unix_name) {
    char path[1024];
#ifdef _WIN32
    (void)unix_name;
    if (dir && *dir) {
        snprintf(path, sizeof path, "%s\\%s", dir, win_name);
        lib_t h = LoadLibraryExA(path, NULL, LOAD_WITH_ALTERED_SEARCH_PATH);
        if (h) return h;
    }
    return LoadLibraryA(win_name);
#else
    (void)win_name;
    if (dir && *dir) {
        snprintf(path, sizeof path, "%s/%s", dir, unix_name);
        lib_t h = dlopen(path, RTLD_NOW | RTLD_GLOBAL);
        if (h) return h;
    }
    return dlopen(unix_name, RTLD_NOW | RTLD_GLOBAL);
#endif
}

static void *sym(lib_t l, const char *name) {
#ifdef _WIN32
    return (void *)GetProcAddress(l, name);
#else
    return dlsym(l, name);
#endif
}

#define LIBNAME(lib, major) #lib "-" STR(major) ".dll", "lib" #lib ".so." STR(major)

// Load the FFmpeg libraries from `dir` (or the default search path).
// Returns 0 on success; on failure lav_error() says why.
// They are opened in dependency order, so on Linux each library finds the
// ones it needs already loaded (no rpath needed).
int lav_load(const char *dir) {
    if (g_loaded) return 0;
    lib_t util = open_lib(dir, LIBNAME(avutil, LIBAVUTIL_VERSION_MAJOR));
    lib_t swr = util ? open_lib(dir, LIBNAME(swresample, LIBSWRESAMPLE_VERSION_MAJOR)) : NULL;
    lib_t sws = swr ? open_lib(dir, LIBNAME(swscale, LIBSWSCALE_VERSION_MAJOR)) : NULL;
    lib_t codec = sws ? open_lib(dir, LIBNAME(avcodec, LIBAVCODEC_VERSION_MAJOR)) : NULL;
    lib_t format = codec ? open_lib(dir, LIBNAME(avformat, LIBAVFORMAT_VERSION_MAJOR)) : NULL;
    lib_t filter = format ? open_lib(dir, LIBNAME(avfilter, LIBAVFILTER_VERSION_MAJOR)) : NULL;
    lib_t device = filter ? open_lib(dir, LIBNAME(avdevice, LIBAVDEVICE_VERSION_MAJOR)) : NULL;
    if (!device) {
        snprintf(g_load_error, sizeof g_load_error,
                 "FFmpeg %d.x libraries not found (avutil-%d, avcodec-%d, avformat-%d, avfilter-%d, avdevice-%d)",
                 LIBAVCODEC_VERSION_MAJOR - 54, LIBAVUTIL_VERSION_MAJOR, LIBAVCODEC_VERSION_MAJOR,
                 LIBAVFORMAT_VERSION_MAJOR, LIBAVFILTER_VERSION_MAJOR, LIBAVDEVICE_VERSION_MAJOR);
        return -1;
    }
#define LOAD(lib, name)                                                              \
    do {                                                                             \
        p_##name = (__typeof__(p_##name))sym(lib, #name);                            \
        if (!p_##name) {                                                             \
            snprintf(g_load_error, sizeof g_load_error, "missing FFmpeg symbol %s", #name); \
            return -1;                                                               \
        }                                                                            \
    } while (0)
    LOAD(util, av_frame_alloc);
    LOAD(util, av_frame_free);
    LOAD(util, av_frame_unref);
    LOAD(util, av_frame_get_buffer);
    LOAD(util, av_frame_make_writable);
    LOAD(util, av_dict_set);
    LOAD(util, av_dict_free);
    LOAD(util, av_strerror);
    LOAD(util, av_log_set_level);
    LOAD(util, av_buffer_ref);
    LOAD(util, av_buffer_unref);
    LOAD(util, avutil_version);
    LOAD(util, av_dict_parse_string);
    LOAD(util, av_hwdevice_ctx_create);
    LOAD(codec, avcodec_find_decoder);
    LOAD(codec, avcodec_parameters_to_context);
    LOAD(codec, avcodec_send_packet);
    LOAD(codec, avcodec_receive_frame);
    LOAD(filter, av_buffersrc_add_frame_flags);
    LOAD(format, av_find_input_format);
    LOAD(format, avformat_open_input);
    LOAD(format, avformat_find_stream_info);
    LOAD(format, av_find_best_stream);
    LOAD(format, av_read_frame);
    LOAD(format, avformat_close_input);
    LOAD(device, avdevice_register_all);
    LOAD(codec, avcodec_find_encoder_by_name);
    LOAD(codec, avcodec_alloc_context3);
    LOAD(codec, avcodec_open2);
    LOAD(codec, avcodec_send_frame);
    LOAD(codec, avcodec_receive_packet);
    LOAD(codec, avcodec_free_context);
    LOAD(codec, av_packet_alloc);
    LOAD(codec, av_packet_free);
    LOAD(codec, av_packet_unref);
    LOAD(codec, avcodec_version);
    LOAD(filter, avfilter_graph_alloc);
    LOAD(filter, avfilter_graph_parse2);
    LOAD(filter, avfilter_graph_config);
    LOAD(filter, avfilter_graph_free);
    LOAD(filter, avfilter_graph_get_filter);
    LOAD(filter, avfilter_inout_free);
    LOAD(filter, av_buffersink_get_frame);
    LOAD(filter, av_buffersink_get_hw_frames_ctx);
    LOAD(filter, av_buffersink_get_format);
    LOAD(filter, av_buffersink_get_w);
    LOAD(filter, av_buffersink_get_h);
    LOAD(filter, av_buffersink_get_time_base);
    LOAD(filter, avfilter_version);
#undef LOAD
    if ((p_avutil_version() >> 16) != LIBAVUTIL_VERSION_MAJOR ||
        (p_avcodec_version() >> 16) != LIBAVCODEC_VERSION_MAJOR ||
        (p_avfilter_version() >> 16) != LIBAVFILTER_VERSION_MAJOR) {
        snprintf(g_load_error, sizeof g_load_error, "FFmpeg library version mismatch");
        return -1;
    }
    p_av_log_set_level(AV_LOG_WARNING);
    p_avdevice_register_all();
    g_loaded = 1;
    return 0;
}

const char *lav_error(void) { return g_load_error; }

typedef struct LavConfig {
    const char *encoder;   // "h264_nvenc", "libx264", "h264_amf", "h264_qsv"
    // Capture. Either a source filter chain (Windows: "ddagrab=output_idx=0:framerate=60"),
    // or, if input_format is set, an input device (Linux: "x11grab") whose
    // frames then go through `graph` (a filter chain, "" = as they are).
    const char *graph;
    const char *input_format;  // "" or e.g. "x11grab"
    const char *input_url;     // e.g. ":0.0+1920,0"
    const char *input_options; // "framerate=60:video_size=1920x1080:draw_mouse=1"
    const char *hwdevice;      // "" or e.g. "vaapi" (for hwupload in `graph`)
    const char *hwdevice_path; // e.g. "/dev/dri/renderD128"
    int fps;
    int bitrate_kbps;
    int gop;               // frames between regular IDRs, 0 = only on demand
    float vbv_frames;      // VBV buffer, in frames at the peak rate
    float peak_factor;     // maxrate = bitrate * peak_factor
    int slices;
    const char *preset;    // "" = encoder default
    const char *tune;
} LavConfig;

typedef struct LavEnc {
    AVFilterGraph *graph;
    AVFilterContext *src;
    AVFilterContext *sink;
    AVFormatContext *input;
    AVCodecContext *dec;
    AVFrame *dframe;
    AVPacket *ipkt;
    int stream;
    AVBufferRef *hwdev;
    char chain[1024];
    AVCodecContext *enc;
    AVFrame *frame;
    AVPacket *pkt;
    LavConfig cfg;
    char encoder[64], preset[32], tune[32];
    int is_x264;
    int64_t frames;
    _Atomic int want_idr;
    _Atomic int bitrate_kbps;
    int applied_kbps;
    char err[512];
} LavEnc;

static void set_err(LavEnc *e, const char *what, int code) {
    char buf[256] = "";
    if (code) p_av_strerror(code, buf, sizeof buf);
    snprintf(e->err, sizeof e->err, "%s%s%s", what, code ? ": " : "", buf);
}

const char *lav_last_error(LavEnc *e) { return e->err; }

static void apply_rate(LavEnc *e, int kbps) {
    AVCodecContext *c = e->enc;
    int64_t b = (int64_t)kbps * 1000;
    int fps = e->cfg.fps > 0 ? e->cfg.fps : 60;
    if (e->is_x264) {
        // Steam's x264 stage: ABR with the VBV capped at the bitrate, half a second of buffer.
        c->bit_rate = b;
        c->rc_max_rate = b;
        c->rc_buffer_size = (int)(b / 2);
    } else {
        // Steam's NVENC stage: CBR, peak 1.2x, VBV of one frame at the peak rate.
        int64_t peak = (int64_t)(b * (e->cfg.peak_factor > 0 ? e->cfg.peak_factor : 1.2f));
        float frames = e->cfg.vbv_frames > 0 ? e->cfg.vbv_frames : 1.0f;
        c->bit_rate = b;
        c->rc_max_rate = peak;
        c->rc_buffer_size = (int)(peak * frames / fps);
    }
    e->applied_kbps = kbps;
}

static int open_encoder(LavEnc *e) {
    const AVCodec *codec = p_avcodec_find_encoder_by_name(e->encoder);
    if (!codec) {
        set_err(e, "encoder not available in this FFmpeg build", 0);
        return -1;
    }
    AVCodecContext *c = p_avcodec_alloc_context3(codec);
    e->enc = c;
    int fmt = p_av_buffersink_get_format(e->sink);
    c->width = p_av_buffersink_get_w(e->sink);
    c->height = p_av_buffersink_get_h(e->sink);
    c->pix_fmt = fmt;
    c->time_base = p_av_buffersink_get_time_base(e->sink);
    c->framerate = (AVRational){e->cfg.fps, 1};
    c->max_b_frames = 0;
    c->gop_size = e->cfg.gop > 0 ? e->cfg.gop : 0x7fffffff;  // IDRs only on demand
    c->refs = 1;
    c->slices = e->cfg.slices;
    c->flags |= AV_CODEC_FLAG_LOW_DELAY;
    c->profile = AV_PROFILE_H264_HIGH;
    AVBufferRef *hw = p_av_buffersink_get_hw_frames_ctx(e->sink);
    if (hw) c->hw_frames_ctx = p_av_buffer_ref(hw);
    apply_rate(e, atomic_load(&e->bitrate_kbps));

    AVDictionary *o = NULL;
    if (!strcmp(e->encoder, "h264_nvenc")) {
        p_av_dict_set(&o, "preset", *e->preset ? e->preset : "p4", 0);
        p_av_dict_set(&o, "tune", *e->tune ? e->tune : "ll", 0);
        p_av_dict_set(&o, "rc", "cbr", 0);
        p_av_dict_set(&o, "zerolatency", "1", 0);
        p_av_dict_set(&o, "delay", "0", 0);
        p_av_dict_set(&o, "rc-lookahead", "0", 0);
        p_av_dict_set(&o, "forced-idr", "1", 0);
        p_av_dict_set(&o, "nonref_p", "1", 0);
        p_av_dict_set(&o, "profile", "high", 0);
    } else if (e->is_x264) {
        p_av_dict_set(&o, "preset", *e->preset ? e->preset : "superfast", 0);
        p_av_dict_set(&o, "tune", *e->tune ? e->tune : "zerolatency", 0);
        p_av_dict_set(&o, "forced-idr", "1", 0);
        p_av_dict_set(&o, "profile", "high", 0);
        p_av_dict_set(&o, "x264-params", "repeat-headers=1:keyint=infinite", 0);
    } else if (!strcmp(e->encoder, "h264_vaapi")) {
        p_av_dict_set(&o, "rc_mode", "CBR", 0);
        p_av_dict_set(&o, "async_depth", "1", 0);
        p_av_dict_set(&o, "profile", "high", 0);
    } else if (!strcmp(e->encoder, "h264_amf")) {
        p_av_dict_set(&o, "usage", "ultralowlatency", 0);
        p_av_dict_set(&o, "rc", "cbr", 0);
        p_av_dict_set(&o, "forced_idr", "1", 0);
        p_av_dict_set(&o, "profile", "high", 0);
    } else if (!strcmp(e->encoder, "h264_qsv")) {
        p_av_dict_set(&o, "preset", *e->preset ? e->preset : "veryfast", 0);
        p_av_dict_set(&o, "low_delay_brc", "1", 0);
        p_av_dict_set(&o, "forced_idr", "1", 0);
        p_av_dict_set(&o, "profile", "high", 0);
    }
    int r = p_avcodec_open2(c, codec, &o);
    p_av_dict_free(&o);
    if (r < 0) {
        set_err(e, "could not open the encoder", r);
        return -1;
    }
    return 0;
}

void lav_close(LavEnc *e);

// Build the capture graph. The encoder opens with the first frame (it needs
// the capture's hardware frame context and size).
// Configure the filter graph: `desc` plus the sink.
static int build_graph(LavEnc *e, const char *desc) {
    char full[2048];
    snprintf(full, sizeof full, "%s,buffersink@out", desc);
    e->graph = p_avfilter_graph_alloc();
    AVFilterInOut *in = NULL, *out = NULL;
    int r = p_avfilter_graph_parse2(e->graph, full, &in, &out);
    p_avfilter_inout_free(&in);
    p_avfilter_inout_free(&out);
    if (r >= 0 && e->hwdev) {
        for (unsigned i = 0; i < e->graph->nb_filters; i++)
            e->graph->filters[i]->hw_device_ctx = p_av_buffer_ref(e->hwdev);
    }
    if (r >= 0) r = p_avfilter_graph_config(e->graph, NULL);
    if (r < 0) {
        set_err(e, "could not set up the capture filters", r);
        return r;
    }
    e->sink = p_avfilter_graph_get_filter(e->graph, "buffersink@out");
    e->src = p_avfilter_graph_get_filter(e->graph, "buffer@in");
    return 0;
}

static int open_input(LavEnc *e, const LavConfig *cfg) {
    const AVInputFormat *fmt = p_av_find_input_format(cfg->input_format);
    if (!fmt) {
        set_err(e, "capture device type not available in this FFmpeg build", 0);
        return -1;
    }
    AVDictionary *o = NULL;
    if (cfg->input_options && *cfg->input_options) p_av_dict_parse_string(&o, cfg->input_options, "=", ":", 0);
    int r = p_avformat_open_input(&e->input, cfg->input_url ? cfg->input_url : "", fmt, &o);
    p_av_dict_free(&o);
    if (r < 0) {
        set_err(e, "could not open the screen", r);
        return r;
    }
    r = p_avformat_find_stream_info(e->input, NULL);
    if (r >= 0) r = e->stream = p_av_find_best_stream(e->input, AVMEDIA_TYPE_VIDEO, -1, -1, NULL, 0);
    if (r < 0) {
        set_err(e, "no video from the screen", r);
        return r;
    }
    AVCodecParameters *par = e->input->streams[e->stream]->codecpar;
    const AVCodec *dc = p_avcodec_find_decoder(par->codec_id);
    e->dec = dc ? p_avcodec_alloc_context3(dc) : NULL;
    if (!e->dec) {
        set_err(e, "no decoder for the capture format", 0);
        return -1;
    }
    p_avcodec_parameters_to_context(e->dec, par);
    e->dec->time_base = e->input->streams[e->stream]->time_base;
    r = p_avcodec_open2(e->dec, dc, NULL);
    if (r < 0) {
        set_err(e, "could not open the capture decoder", r);
        return r;
    }
    e->dframe = p_av_frame_alloc();
    e->ipkt = p_av_packet_alloc();
    return 0;
}

// Set up the capture. The encoder opens with the first frame (it needs the
// capture's frame size and hardware frame context).
LavEnc *lav_open(const LavConfig *cfg, char *err, int errlen) {
    if (!g_loaded) {
        snprintf(err, errlen, "FFmpeg libraries not loaded");
        return NULL;
    }
    LavEnc *e = calloc(1, sizeof *e);
    e->cfg = *cfg;
    snprintf(e->encoder, sizeof e->encoder, "%s", cfg->encoder ? cfg->encoder : "h264_nvenc");
    snprintf(e->preset, sizeof e->preset, "%s", cfg->preset ? cfg->preset : "");
    snprintf(e->tune, sizeof e->tune, "%s", cfg->tune ? cfg->tune : "");
    snprintf(e->chain, sizeof e->chain, "%s", cfg->graph ? cfg->graph : "");
    e->cfg.encoder = e->cfg.preset = e->cfg.tune = e->cfg.graph = NULL;
    e->cfg.input_format = e->cfg.input_url = e->cfg.input_options = e->cfg.hwdevice = e->cfg.hwdevice_path = NULL;
    e->is_x264 = !strcmp(e->encoder, "libx264");
    atomic_store(&e->bitrate_kbps, cfg->bitrate_kbps);
    e->frame = p_av_frame_alloc();
    e->pkt = p_av_packet_alloc();

    int r = 0;
    if (cfg->hwdevice && *cfg->hwdevice) {
        enum AVHWDeviceType t = !strcmp(cfg->hwdevice, "vaapi") ? AV_HWDEVICE_TYPE_VAAPI
                              : !strcmp(cfg->hwdevice, "cuda") ? AV_HWDEVICE_TYPE_CUDA
                                                               : AV_HWDEVICE_TYPE_NONE;
        r = p_av_hwdevice_ctx_create(&e->hwdev, t, cfg->hwdevice_path && *cfg->hwdevice_path ? cfg->hwdevice_path : NULL,
                                     NULL, 0);
        if (r < 0) set_err(e, "could not open the GPU for encoding", r);
    }
    if (r >= 0) {
        if (cfg->input_format && *cfg->input_format)
            r = open_input(e, cfg);  // the graph is built with the first frame
        else
            r = build_graph(e, e->chain);
    }
    if (r < 0) {
        snprintf(err, errlen, "%s", e->err);
        lav_close(e);
        return NULL;
    }
    return e;
}

// Next captured (and filtered) frame into e->frame.
static int next_frame(LavEnc *e) {
    if (!e->input) return p_av_buffersink_get_frame(e->sink, e->frame);
    for (;;) {
        if (e->graph) {
            int r = p_av_buffersink_get_frame(e->sink, e->frame);
            if (r != AVERROR(EAGAIN)) return r;
        }
        int r = p_avcodec_receive_frame(e->dec, e->dframe);
        if (r == AVERROR(EAGAIN)) {
            r = p_av_read_frame(e->input, e->ipkt);
            if (r < 0) return r;
            if (e->ipkt->stream_index == e->stream) r = p_avcodec_send_packet(e->dec, e->ipkt);
            p_av_packet_unref(e->ipkt);
            if (r < 0) return r;
            continue;
        }
        if (r < 0) return r;
        if (!e->graph) {
            AVRational tb = e->input->streams[e->stream]->time_base;
            char desc[2048];
            snprintf(desc, sizeof desc, "buffer@in=video_size=%dx%d:pix_fmt=%d:time_base=%d/%d:pixel_aspect=1/1,%s",
                     e->dframe->width, e->dframe->height, e->dframe->format, tb.num, tb.den,
                     *e->chain ? e->chain : "null");
            r = build_graph(e, desc);
            if (r < 0) return r;
        }
        r = p_av_buffersrc_add_frame_flags(e->src, e->dframe, 0);
        p_av_frame_unref(e->dframe);
        if (r < 0) return r;
    }
}

void lav_request_idr(LavEnc *e) { atomic_store(&e->want_idr, 1); }

void lav_set_bitrate(LavEnc *e, int kbps) { atomic_store(&e->bitrate_kbps, kbps); }

// Capture and encode the next frame. On success returns 0 and points `data`
// at the encoded access unit (valid until the next call). Returns <0 on error.
int lav_next(LavEnc *e, const uint8_t **data, int *size, int *keyframe, int *width, int *height) {
    for (;;) {
        if (e->enc && p_avcodec_receive_packet(e->enc, e->pkt) == 0) {
            *data = e->pkt->data;
            *size = e->pkt->size;
            *keyframe = (e->pkt->flags & AV_PKT_FLAG_KEY) != 0;
            *width = e->enc->width;
            *height = e->enc->height;
            return 0;
        }
        p_av_packet_unref(e->pkt);
        p_av_frame_unref(e->frame);
        int r = next_frame(e);
        if (r < 0) {
            set_err(e, "capture failed", r);
            return r;
        }
        if (!e->enc && open_encoder(e) < 0) return -1;
        int kbps = atomic_load(&e->bitrate_kbps);
        if (kbps > 0 && kbps != e->applied_kbps) apply_rate(e, kbps);  // the encoder reconfigures itself
        if (atomic_exchange(&e->want_idr, 0) || e->frames == 0) {
            e->frame->pict_type = AV_PICTURE_TYPE_I;
            e->frame->flags |= AV_FRAME_FLAG_KEY;
        } else {
            e->frame->pict_type = AV_PICTURE_TYPE_NONE;
        }
        e->frames++;
        r = p_avcodec_send_frame(e->enc, e->frame);
        if (r < 0) {
            set_err(e, "encoding failed", r);
            return r;
        }
    }
}

void lav_close(LavEnc *e) {
    if (!e) return;
    if (e->enc) p_avcodec_free_context(&e->enc);
    if (e->graph) p_avfilter_graph_free(&e->graph);
    if (e->dec) p_avcodec_free_context(&e->dec);
    if (e->input) p_avformat_close_input(&e->input);
    if (e->dframe) p_av_frame_free(&e->dframe);
    if (e->ipkt) p_av_packet_free(&e->ipkt);
    if (e->hwdev) p_av_buffer_unref(&e->hwdev);
    if (e->frame) p_av_frame_free(&e->frame);
    if (e->pkt) p_av_packet_free(&e->pkt);
    free(e);
}

// ---- Opus audio (what the box decodes: 48 kHz, one 10 ms frame = 480 samples per packet) ----

typedef struct LavOpus {
    AVCodecContext *ctx;
    AVFrame *frame;
    AVPacket *pkt;
} LavOpus;

void lav_opus_close(LavOpus *o) {
    if (!o) return;
    if (o->ctx) p_avcodec_free_context(&o->ctx);
    if (o->frame) p_av_frame_free(&o->frame);
    if (o->pkt) p_av_packet_free(&o->pkt);
    free(o);
}

// An Opus encoder (FFmpeg's libopus wrapper): 48 kHz, 16-bit interleaved,
// 10 ms frames, low-delay (CELT) mode. NULL if this FFmpeg has no libopus.
LavOpus *lav_opus_open(int channels, int kbps, char *err, int errlen) {
    if (!g_loaded) { snprintf(err, errlen, "FFmpeg not loaded"); return NULL; }
    const AVCodec *codec = p_avcodec_find_encoder_by_name("libopus");
    if (!codec) { snprintf(err, errlen, "this FFmpeg build has no libopus encoder"); return NULL; }
    LavOpus *o = calloc(1, sizeof *o);
    if (!o) return NULL;
    o->ctx = p_avcodec_alloc_context3(codec);
    o->frame = p_av_frame_alloc();
    o->pkt = p_av_packet_alloc();
    if (!o->ctx || !o->frame || !o->pkt) { lav_opus_close(o); snprintf(err, errlen, "out of memory"); return NULL; }
    AVChannelLayout layout = channels == 1 ? (AVChannelLayout)AV_CHANNEL_LAYOUT_MONO : (AVChannelLayout)AV_CHANNEL_LAYOUT_STEREO;
    o->ctx->sample_rate = 48000;
    o->ctx->ch_layout = layout;
    o->ctx->sample_fmt = AV_SAMPLE_FMT_S16;
    o->ctx->bit_rate = (int64_t)kbps * 1000;
    o->ctx->time_base = (AVRational){1, 48000};
    AVDictionary *opts = NULL;
    p_av_dict_set(&opts, "application", "lowdelay", 0);
    p_av_dict_set(&opts, "frame_duration", "10", 0);
    int r = p_avcodec_open2(o->ctx, codec, &opts);
    p_av_dict_free(&opts);
    if (r < 0) {
        char e[128];
        p_av_strerror(r, e, sizeof e);
        snprintf(err, errlen, "cannot open the Opus encoder: %s", e);
        lav_opus_close(o);
        return NULL;
    }
    o->frame->nb_samples = 480;
    o->frame->format = AV_SAMPLE_FMT_S16;
    o->frame->ch_layout = layout;
    o->frame->sample_rate = 48000;
    if (p_av_frame_get_buffer(o->frame, 0) < 0) { snprintf(err, errlen, "no audio frame buffer"); lav_opus_close(o); return NULL; }
    return o;
}

// Encode 480 interleaved samples per channel. Returns the packet size written
// to `out` (0 = no packet yet), or < 0 on error.
int lav_opus_encode(LavOpus *o, const int16_t *pcm, int samples, uint8_t *out, int out_cap) {
    if (samples != 480) return -1;
    int ch = o->ctx->ch_layout.nb_channels;
    if (p_av_frame_make_writable(o->frame) < 0) return -1;
    memcpy(o->frame->data[0], pcm, (size_t)samples * ch * sizeof(int16_t));
    o->frame->pts += samples;
    int r = p_avcodec_send_frame(o->ctx, o->frame);
    if (r < 0) return r;
    r = p_avcodec_receive_packet(o->ctx, o->pkt);
    if (r == AVERROR(EAGAIN)) return 0;
    if (r < 0) return r;
    int n = o->pkt->size <= out_cap ? o->pkt->size : -1;
    if (n > 0) memcpy(out, o->pkt->data, n);
    p_av_packet_unref(o->pkt);
    return n;
}

// Can this encoder work on this PC? Opens it (or its GPU device) once with a
// tiny picture and closes it again. 0 = yes; otherwise the reason is in err.
int lav_probe(const char *name, char *err, int errlen) {
    if (!g_loaded) { snprintf(err, errlen, "FFmpeg not loaded"); return -1; }
    const AVCodec *codec = p_avcodec_find_encoder_by_name(name);
    if (!codec) { snprintf(err, errlen, "this FFmpeg build has no %s encoder", name); return -1; }
    char e[256] = "";
    int r;
    // VA-API and QSV encode GPU frames: the device is what can be missing.
    enum AVHWDeviceType dev = !strcmp(name, "h264_vaapi") ? AV_HWDEVICE_TYPE_VAAPI
                            : !strcmp(name, "h264_qsv")   ? AV_HWDEVICE_TYPE_QSV
                                                          : AV_HWDEVICE_TYPE_NONE;
    if (dev != AV_HWDEVICE_TYPE_NONE) {
        AVBufferRef *hw = NULL;
        r = p_av_hwdevice_ctx_create(&hw, dev, NULL, NULL, 0);
        if (hw) p_av_buffer_unref(&hw);
        if (r < 0) {
            p_av_strerror(r, e, sizeof e);
            snprintf(err, errlen, "cannot open the GPU device: %s", e);
            return -1;
        }
        return 0;
    }
    AVCodecContext *c = p_avcodec_alloc_context3(codec);
    if (!c) { snprintf(err, errlen, "out of memory"); return -1; }
    c->width = 640;
    c->height = 480;
    c->pix_fmt = !strcmp(name, "h264_amf") ? AV_PIX_FMT_NV12 : AV_PIX_FMT_YUV420P;
    c->time_base = (AVRational){1, 60};
    c->framerate = (AVRational){60, 1};
    c->bit_rate = 2000000;
    r = p_avcodec_open2(c, codec, NULL);
    p_avcodec_free_context(&c);
    if (r < 0) {
        p_av_strerror(r, e, sizeof e);
        snprintf(err, errlen, "the encoder does not open: %s", e);
        return -1;
    }
    return 0;
}
