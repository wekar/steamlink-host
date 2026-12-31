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
#include <libavutil/time.h>
#include <libavutil/hwcontext.h>

#ifdef _WIN32
#include <windows.h>
#include <dwmapi.h>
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
FN(av_frame_ref);
FN(av_gettime_relative);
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
FN(av_buffersrc_parameters_alloc);
FN(av_buffersrc_parameters_set);
FN(av_free);
FN(avfilter_get_by_name);
FN(avfilter_graph_alloc_filter);
FN(avfilter_init_str);
FN(avfilter_link);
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
    LOAD(util, av_frame_ref);
    LOAD(util, av_gettime_relative);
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
    LOAD(filter, av_buffersrc_parameters_alloc);
    LOAD(filter, av_buffersrc_parameters_set);
    LOAD(util, av_free);
    LOAD(filter, avfilter_get_by_name);
    LOAD(filter, avfilter_graph_alloc_filter);
    LOAD(filter, avfilter_init_str);
    LOAD(filter, avfilter_link);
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
    // Capture: a source filter (Windows: "ddagrab=output_idx=0:framerate=60"),
    // or, if input_format is set, an input device (Linux: "x11grab").
    const char *source;
    // Filter chain between the capture and the encoder ("" = frames as they are).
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

// The replaceable half: filters + encoder. A new one can be opened while the
// old one still encodes, and is swapped in between two frames.
typedef struct LavStage {
    AVFilterGraph *graph;
    AVFilterContext *src;
    AVFilterContext *sink;
    AVBufferRef *hwdev;
    AVCodecContext *enc;
    AVFrame *frame;
    AVPacket *pkt;
    LavConfig cfg;  // numbers only
    char chain[1024], encoder[64], preset[32], tune[32];
    int is_x264;
    int64_t frames;
    int applied_kbps;
    int id;
    char err[512];
} LavStage;

// What the capture produces (known from its first frame, then fixed).
typedef struct SourceInfo {
    int w, h, format;
    AVRational tb;
    enum AVColorSpace space;
    enum AVColorRange range;
    AVBufferRef *hw_frames;
} SourceInfo;

#ifdef _WIN32
// A window's own picture, also while others cover it: DWM draws it into a
// bitmap (PrintWindow). No border around the window, unlike
// Windows.Graphics.Capture on Windows 10.
typedef struct WindowGrab {
    HWND hwnd;
    int x, y, w, h;  // the part to take, from the visible frame's corner
    HDC dc;
    HBITMAP bmp;
    HGDIOBJ old;
    uint8_t *bits;
    int bw, bh;      // bitmap size
    int fps, taken;
    int64_t start, due;  // microseconds
} WindowGrab;
#endif

typedef struct LavEnc {
    // The capture: a filter graph or an input device.
    AVFilterGraph *graph;
    AVFilterContext *sink;
    AVFormatContext *input;
    AVCodecContext *dec;
    AVPacket *ipkt;
    int stream;
#ifdef _WIN32
    WindowGrab *win;
#endif
    AVFrame *sframe;
    SourceInfo info;
    // Window capture delivers as many frames as the monitor shows: take
    // every one that is due (seconds; 0 = take all).
    double frame_time, due;
    // Like Steam, a picture that did not change is sent only now and then
    // (SAME_EVERY): 60 copies a second would only fill the Wi-Fi.
    int dda;                       // the source is ddagrab
    int same;                      // sframe shows what the one before did
    uint8_t *shown[2];             // ddagrab: the texture it came in
    AVFrame *last;                 // window: the picture before
    int64_t taken, sent;           // when sframe was captured / last encoded (us)
    _Atomic int info_ready;
    LavStage *stage;               // used by lav_next only
    _Atomic(LavStage *) next;      // waits to be swapped in
    _Atomic(LavStage *) retired;   // swapped out, to be freed by lav_reap
    _Atomic int next_id;
    _Atomic int want_idr;
    _Atomic int bitrate_kbps;
    char err[512];
} LavEnc;

#define SAME_EVERY 40000  // microseconds

static void put_err(char *dst, size_t n, const char *what, int code) {
    char buf[256] = "";
    if (code) p_av_strerror(code, buf, sizeof buf);
    snprintf(dst, n, "%s%s%s", what, code ? ": " : "", buf);
}

#define set_err(x, what, code) put_err((x)->err, sizeof (x)->err, what, code)

const char *lav_last_error(LavEnc *e) { return e->err; }

static void apply_rate(LavStage *e, int kbps) {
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

static int open_encoder(LavStage *e, int kbps) {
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
    apply_rate(e, kbps);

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

static void stage_free(LavStage *s) {
    if (!s) return;
    if (s->enc) p_avcodec_free_context(&s->enc);
    if (s->graph) p_avfilter_graph_free(&s->graph);
    if (s->hwdev) p_av_buffer_unref(&s->hwdev);
    if (s->frame) p_av_frame_free(&s->frame);
    if (s->pkt) p_av_packet_free(&s->pkt);
    free(s);
}

static LavStage *stage_new(const LavConfig *cfg) {
    LavStage *s = calloc(1, sizeof *s);
    if (!s) return NULL;
    s->cfg = *cfg;
    snprintf(s->encoder, sizeof s->encoder, "%s", cfg->encoder ? cfg->encoder : "h264_nvenc");
    snprintf(s->preset, sizeof s->preset, "%s", cfg->preset ? cfg->preset : "");
    snprintf(s->tune, sizeof s->tune, "%s", cfg->tune ? cfg->tune : "");
    snprintf(s->chain, sizeof s->chain, "%s", cfg->graph && *cfg->graph ? cfg->graph : "null");
    s->is_x264 = !strcmp(s->encoder, "libx264");
    s->frame = p_av_frame_alloc();
    s->pkt = p_av_packet_alloc();
    if (!s->frame || !s->pkt) {
        stage_free(s);
        return NULL;
    }
    int r = 0;
    if (cfg->hwdevice && *cfg->hwdevice) {
        enum AVHWDeviceType t = !strcmp(cfg->hwdevice, "vaapi") ? AV_HWDEVICE_TYPE_VAAPI
                              : !strcmp(cfg->hwdevice, "cuda") ? AV_HWDEVICE_TYPE_CUDA
                                                               : AV_HWDEVICE_TYPE_NONE;
        r = p_av_hwdevice_ctx_create(&s->hwdev, t, cfg->hwdevice_path && *cfg->hwdevice_path ? cfg->hwdevice_path : NULL,
                                     NULL, 0);
        if (r < 0) set_err(s, "could not open the GPU for encoding", r);
    }
    // The caller's strings are not kept.
    s->cfg.encoder = s->cfg.preset = s->cfg.tune = s->cfg.graph = s->cfg.source = NULL;
    s->cfg.input_format = s->cfg.input_url = s->cfg.input_options = s->cfg.hwdevice = s->cfg.hwdevice_path = NULL;
    return s;
}

// Connect the stage to frames like `in` and open its encoder.
static int stage_open(LavStage *s, const SourceInfo *in, int kbps) {
    if (s->err[0]) return -1;  // the GPU did not open
    char full[1200];
    snprintf(full, sizeof full, "%s,buffersink@out", s->chain);
    s->graph = p_avfilter_graph_alloc();
    if (!s->graph) return -1;
    int r = -1;
    AVFilterInOut *open_in = NULL, *open_out = NULL;
    AVBufferSrcParameters *par = p_av_buffersrc_parameters_alloc();
    s->src = p_avfilter_graph_alloc_filter(s->graph, p_avfilter_get_by_name("buffer"), "in");
    if (par && s->src) {
        par->format = in->format;
        par->width = in->w;
        par->height = in->h;
        par->time_base = in->tb;
        par->color_space = in->space;
        par->color_range = in->range;
        par->sample_aspect_ratio = (AVRational){1, 1};
        par->hw_frames_ctx = in->hw_frames;  // the filter takes its own reference
        r = p_av_buffersrc_parameters_set(s->src, par);
        if (r >= 0) r = p_avfilter_init_str(s->src, NULL);
    }
    p_av_free(par);
    if (r >= 0) r = p_avfilter_graph_parse2(s->graph, full, &open_in, &open_out);
    if (r >= 0) r = open_in ? p_avfilter_link(s->src, 0, open_in->filter_ctx, open_in->pad_idx) : AVERROR(EINVAL);
    p_avfilter_inout_free(&open_in);
    p_avfilter_inout_free(&open_out);
    if (r >= 0 && s->hwdev) {
        for (unsigned i = 0; i < s->graph->nb_filters; i++)
            s->graph->filters[i]->hw_device_ctx = p_av_buffer_ref(s->hwdev);
    }
    if (r >= 0) r = p_avfilter_graph_config(s->graph, NULL);
    if (r < 0) {
        set_err(s, "could not set up the picture filters", r);
        return r;
    }
    s->sink = p_avfilter_graph_get_filter(s->graph, "buffersink@out");
    return open_encoder(s, kbps);
}

void lav_close(LavEnc *e);

// The capture's own filter graph: `desc` plus a sink.
static int build_source(LavEnc *e, const char *desc) {
    char full[1200];
    snprintf(full, sizeof full, "%s,buffersink@out", desc);
    e->graph = p_avfilter_graph_alloc();
    AVFilterInOut *in = NULL, *out = NULL;
    int r = p_avfilter_graph_parse2(e->graph, full, &in, &out);
    p_avfilter_inout_free(&in);
    p_avfilter_inout_free(&out);
    if (r >= 0) r = p_avfilter_graph_config(e->graph, NULL);
    if (r < 0) {
        set_err(e, "could not start the screen capture", r);
        return r;
    }
    e->sink = p_avfilter_graph_get_filter(e->graph, "buffersink@out");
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
    e->ipkt = p_av_packet_alloc();
    return 0;
}

#ifdef _WIN32
static int64_t now_us(void) {
    LARGE_INTEGER t, f;
    QueryPerformanceCounter(&t);
    QueryPerformanceFrequency(&f);
    return t.QuadPart / f.QuadPart * 1000000 + t.QuadPart % f.QuadPart * 1000000 / f.QuadPart;
}

static void window_close(WindowGrab *g) {
    if (!g) return;
    if (g->dc) {
        if (g->old) SelectObject(g->dc, g->old);
        DeleteDC(g->dc);
    }
    if (g->bmp) DeleteObject(g->bmp);
    free(g);
}

// The mouse pointer, if it is over this window and not over one covering it.
static void draw_pointer(WindowGrab *g, const RECT *r) {
    CURSORINFO ci = {.cbSize = sizeof ci};
    if (!GetCursorInfo(&ci) || !(ci.flags & CURSOR_SHOWING) || !ci.hCursor) return;
    if (GetAncestor(WindowFromPoint(ci.ptScreenPos), GA_ROOT) != g->hwnd) return;
    ICONINFO ii;
    int hx = 0, hy = 0;
    if (GetIconInfo((HICON)ci.hCursor, &ii)) {
        hx = (int)ii.xHotspot;
        hy = (int)ii.yHotspot;
        if (ii.hbmMask) DeleteObject(ii.hbmMask);
        if (ii.hbmColor) DeleteObject(ii.hbmColor);
    }
    DrawIconEx(g->dc, ci.ptScreenPos.x - r->left - hx, ci.ptScreenPos.y - r->top - hy, (HICON)ci.hCursor, 0, 0, 0, NULL, DI_NORMAL);
}

// Draw the window into the bitmap. 0 = done, 1 = nothing new (minimized).
static int window_draw(WindowGrab *g, RECT *frame, RECT *seen) {
    if (!IsWindow(g->hwnd)) return AVERROR_EOF;
    if (IsIconic(g->hwnd)) return 1;
    if (!GetWindowRect(g->hwnd, frame)) return AVERROR_EOF;
    if (DwmGetWindowAttribute(g->hwnd, DWMWA_EXTENDED_FRAME_BOUNDS, seen, sizeof *seen) != S_OK) *seen = *frame;
    int w = frame->right - frame->left, h = frame->bottom - frame->top;
    if (w <= 0 || h <= 0) return 1;
    if (w != g->bw || h != g->bh) {
        BITMAPINFO bi = {.bmiHeader = {sizeof(BITMAPINFOHEADER), w, -h, 1, 32, BI_RGB, 0, 0, 0, 0, 0}};
        void *bits = NULL;
        HBITMAP b = CreateDIBSection(g->dc, &bi, DIB_RGB_COLORS, &bits, NULL, 0);
        if (!b) return AVERROR(ENOMEM);
        HGDIOBJ prev = SelectObject(g->dc, b);
        if (!g->old) g->old = prev;
        if (g->bmp) DeleteObject(g->bmp);
        g->bmp = b;
        g->bits = bits;
        g->bw = w;
        g->bh = h;
    }
    if (!PrintWindow(g->hwnd, g->dc, 2 /* PW_RENDERFULLCONTENT */)) return AVERROR(EIO);
    GdiFlush();
    return 0;
}

// `spec` = "window=<hwnd>:<x>:<y>:<w>:<h>".
static int window_open(LavEnc *e, const char *spec, int fps) {
    unsigned long long hwnd;
    WindowGrab *g = e->win = calloc(1, sizeof *g);
    if (!g) return AVERROR(ENOMEM);
    if (sscanf(spec, "window=%llu:%d:%d:%d:%d", &hwnd, &g->x, &g->y, &g->w, &g->h) != 5 || g->w <= 0 || g->h <= 0) {
        set_err(e, "bad window to capture", 0);
        return -1;
    }
    g->hwnd = (HWND)(uintptr_t)hwnd;
    g->fps = fps > 0 ? fps : 60;
    g->dc = CreateCompatibleDC(NULL);
    // Some programs (games) cannot be drawn this way and stay black.
    for (int i = 0; i < 10; i++) {
        RECT frame, seen;
        int r = window_draw(g, &frame, &seen);
        if (r < 0) {
            set_err(e, "could not draw the window", r);
            return r;
        }
        if (r == 1) break;
        // Look at its middle: the title bar is drawn in any case.
        for (int y = g->bh / 4; y < g->bh * 3 / 4; y += 3)
            for (int x = g->bw / 8; x < g->bw * 7 / 8; x += 3)
                if (((uint32_t *)g->bits)[y * g->bw + x] & 0xffffff) goto drawn;
        Sleep(30);
    }
    if (!IsIconic(g->hwnd)) {
        set_err(e, "the window stays black", 0);
        return -1;
    }
drawn:
    g->start = g->due = now_us();
    return 0;
}

static int window_frame(LavEnc *e) {
    WindowGrab *g = e->win;
    const int64_t step = 1000000 / g->fps;
    // Drawing waits for the monitor's next refresh: start half a frame early.
    int64_t wait = g->due - step / 2 - now_us();
    if (wait > 1000) Sleep((DWORD)(wait / 1000));
    RECT frame, seen;
    int r = window_draw(g, &frame, &seen);
    if (r < 0) return r;
    AVFrame *f = e->sframe;
    f->format = AV_PIX_FMT_BGR0;
    f->width = g->w;
    f->height = g->h;
    f->colorspace = AVCOL_SPC_RGB;
    f->color_range = AVCOL_RANGE_JPEG;
    int a = p_av_frame_get_buffer(f, 0);
    if (a < 0) return a;
    if (r == 1) {
        // Minimized: Windows does not draw it, so the last picture stays.
        while ((wait = g->due - now_us()) > 1000) Sleep((DWORD)(wait / 1000));
        seen = frame = (RECT){0, 0, g->bw, g->bh};
        seen.left += g->taken >> 16;
        seen.top += g->taken & 0xffff;
    } else {
        draw_pointer(g, &frame);
        GdiFlush();
        g->taken = (seen.left - frame.left) << 16 | ((seen.top - frame.top) & 0xffff);
    }
    int ox = seen.left - frame.left + g->x, oy = seen.top - frame.top + g->y;
    int w = FFMIN(g->w, g->bw - ox), h = FFMIN(g->h, g->bh - oy);  // it may have shrunk
    if (ox < 0 || oy < 0 || !g->bits) w = h = 0;
    int same = e->last->data[0] != NULL;
    for (int y = 0; y < g->h; y++) {
        uint8_t *to = f->data[0] + (ptrdiff_t)y * f->linesize[0];
        int n = y < h && w > 0 ? w * 4 : 0;
        if (n) memcpy(to, g->bits + ((size_t)(y + oy) * g->bw + ox) * 4, n);
        if (n < g->w * 4) memset(to + n, 0, g->w * 4 - n);
        if (same) same = !memcmp(to, e->last->data[0] + (ptrdiff_t)y * e->last->linesize[0], (size_t)g->w * 4);
    }
    e->same = same;
    if (!same) {
        p_av_frame_unref(e->last);
        if ((a = p_av_frame_ref(e->last, f)) < 0) return a;
    }
    int64_t t = now_us();
    f->pts = t - g->start;
    g->due = t - g->due > step ? t + step : g->due + step;
    return 0;
}
#endif

// Set up the capture. The encoder opens with the first frame (it needs the
// capture's frame size and hardware frame context).
LavEnc *lav_open(const LavConfig *cfg, char *err, int errlen) {
    if (!g_loaded) {
        snprintf(err, errlen, "FFmpeg libraries not loaded");
        return NULL;
    }
    LavEnc *e = calloc(1, sizeof *e);
    if (!e) {
        snprintf(err, errlen, "out of memory");
        return NULL;
    }
    atomic_store(&e->bitrate_kbps, cfg->bitrate_kbps);
    if (cfg->source && !strncmp(cfg->source, "gfxcapture", 10) && cfg->fps > 0) e->frame_time = 1.0 / cfg->fps;
    e->dda = cfg->source && !strncmp(cfg->source, "ddagrab", 7);
    e->sframe = p_av_frame_alloc();
    e->last = p_av_frame_alloc();
    e->stage = stage_new(cfg);
    int r = e->sframe && e->last && e->stage ? 0 : -1;
#ifdef _WIN32
    SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);  // the capture thread, like Steam's
    if (r >= 0 && cfg->source && !strncmp(cfg->source, "window=", 7)) r = window_open(e, cfg->source, cfg->fps);
    else
#endif
    if (r >= 0) r = cfg->input_format && *cfg->input_format ? open_input(e, cfg) : build_source(e, cfg->source);
    if (r < 0) {
        snprintf(err, errlen, "%s", e->err[0] ? e->err : "out of memory");
        lav_close(e);
        return NULL;
    }
    return e;
}

// Next captured frame into e->sframe.
static int next_frame(LavEnc *e) {
    p_av_frame_unref(e->sframe);
#ifdef _WIN32
    if (e->win) return window_frame(e);
#endif
    if (!e->input) return p_av_buffersink_get_frame(e->sink, e->sframe);
    for (;;) {
        int r = p_avcodec_receive_frame(e->dec, e->sframe);
        if (r != AVERROR(EAGAIN)) return r;
        r = p_av_read_frame(e->input, e->ipkt);
        if (r < 0) return r;
        if (e->ipkt->stream_index == e->stream) r = p_avcodec_send_packet(e->dec, e->ipkt);
        p_av_packet_unref(e->ipkt);
        if (r < 0) return r;
    }
}

void lav_request_idr(LavEnc *e) { atomic_store(&e->want_idr, 1); }

void lav_set_bitrate(LavEnc *e, int kbps) { atomic_store(&e->bitrate_kbps, kbps); }

// Open another encoder (and filters) for the running capture; may run on any
// thread while lav_next works. Returns NULL with the reason in err.
LavStage *lav_prepare(LavEnc *e, const LavConfig *cfg, char *err, int errlen) {
    if (!atomic_load(&e->info_ready)) {
        snprintf(err, errlen, "the capture has not started yet");
        return NULL;
    }
    LavStage *s = stage_new(cfg);
    if (s && stage_open(s, &e->info, atomic_load(&e->bitrate_kbps)) >= 0) return s;
    snprintf(err, errlen, "%s", s ? s->err : "out of memory");
    stage_free(s);
    return NULL;
}

void lav_discard(LavStage *s) { stage_free(s); }

// Use `s` (from lav_prepare) from the next frame on.
void lav_swap(LavEnc *e, LavStage *s) { stage_free(atomic_exchange(&e->next, s)); }

// Free the encoder that was swapped out. Returns 1 if there was one.
int lav_reap(LavEnc *e) {
    LavStage *s = atomic_exchange(&e->retired, NULL);
    stage_free(s);
    return s != NULL;
}

// Returned by lav_next when the encoder (not the capture) could not be opened.
#define LAV_NO_ENCODER (-100000)

// How long ago the picture lav_next returned was captured, in microseconds.
int64_t lav_age(LavEnc *e) { return p_av_gettime_relative() - e->taken; }

// Capture and encode the next frame. On success returns 0 and points `data`
// at the encoded access unit (valid until the next call); `stage` changes
// when another encoder took over. Returns <0 on error.
int lav_next(LavEnc *e, const uint8_t **data, int *size, int *keyframe, int *width, int *height, int *stage) {
    LavStage *n = atomic_exchange(&e->next, NULL);
    if (n) {
        stage_free(atomic_exchange(&e->retired, e->stage));
        n->id = atomic_fetch_add(&e->next_id, 1) + 1;
        e->stage = n;
    }
    LavStage *s = e->stage;
    int r;
    for (;;) {
        if (s->enc && p_avcodec_receive_packet(s->enc, s->pkt) == 0) {
            *data = s->pkt->data;
            *size = s->pkt->size;
            *keyframe = (s->pkt->flags & AV_PKT_FLAG_KEY) != 0;
            *width = s->enc->width;
            *height = s->enc->height;
            *stage = s->id;
            return 0;
        }
        p_av_packet_unref(s->pkt);
        r = next_frame(e);
        if (r < 0) {
            set_err(e, "capture failed", r);
            return r;
        }
        e->taken = p_av_gettime_relative();
        if (e->dda) {
            // It repeats its last texture when nothing changed.
            e->same = e->shown[0] == e->sframe->data[0] && e->shown[1] == e->sframe->data[1];
            e->shown[0] = e->sframe->data[0];
            e->shown[1] = e->sframe->data[1];
        }
        if (e->same && s->frames > 0 && !atomic_load(&e->want_idr) && e->taken - e->sent < SAME_EVERY) continue;
        if (!atomic_load(&e->info_ready)) {
            e->info.w = e->sframe->width;
            e->info.h = e->sframe->height;
            e->info.format = e->sframe->format;
            e->info.space = e->sframe->colorspace;
            e->info.range = e->sframe->color_range;
#ifdef _WIN32
            if (e->win) e->info.tb = (AVRational){1, 1000000};
            else
#endif
            e->info.tb = e->input ? e->input->streams[e->stream]->time_base : p_av_buffersink_get_time_base(e->sink);
            if (e->sframe->hw_frames_ctx) e->info.hw_frames = p_av_buffer_ref(e->sframe->hw_frames_ctx);
            atomic_store(&e->info_ready, 1);
        }
        if (e->frame_time > 0 && e->sframe->pts != AV_NOPTS_VALUE) {
            double t = e->sframe->pts * av_q2d(e->info.tb);
            if (s->enc && t < e->due - e->frame_time / 4 && t > e->due - 1) continue;
            e->due = t - e->due > e->frame_time || t < e->due - 1 ? t + e->frame_time : e->due + e->frame_time;
        }
        if (!s->enc && stage_open(s, &e->info, atomic_load(&e->bitrate_kbps)) < 0) {
            snprintf(e->err, sizeof e->err, "%s", s->err);
            return LAV_NO_ENCODER;
        }
        r = p_av_buffersrc_add_frame_flags(s->src, e->sframe, 0);
        p_av_frame_unref(s->frame);
        if (r >= 0) r = p_av_buffersink_get_frame(s->sink, s->frame);
        if (r == AVERROR(EAGAIN)) continue;
        if (r < 0) {
            set_err(e, "picture filters failed", r);
            return r;
        }
        int kbps = atomic_load(&e->bitrate_kbps);
        if (kbps > 0 && kbps != s->applied_kbps) apply_rate(s, kbps);  // the encoder reconfigures itself
        if (atomic_exchange(&e->want_idr, 0) || s->frames == 0) {
            s->frame->pict_type = AV_PICTURE_TYPE_I;
            s->frame->flags |= AV_FRAME_FLAG_KEY;
        } else {
            s->frame->pict_type = AV_PICTURE_TYPE_NONE;
        }
        s->frames++;
        e->sent = e->taken;
        r = p_avcodec_send_frame(s->enc, s->frame);
        if (r < 0) {
            set_err(e, "encoding failed", r);
            return r;
        }
    }
}

void lav_close(LavEnc *e) {
    if (!e) return;
    stage_free(e->stage);
    stage_free(atomic_exchange(&e->next, NULL));
    stage_free(atomic_exchange(&e->retired, NULL));
    if (e->info.hw_frames) p_av_buffer_unref(&e->info.hw_frames);
    if (e->sframe) p_av_frame_free(&e->sframe);
    if (e->last) p_av_frame_free(&e->last);
#ifdef _WIN32
    window_close(e->win);
#endif
    if (e->graph) p_avfilter_graph_free(&e->graph);
    if (e->dec) p_avcodec_free_context(&e->dec);
    if (e->input) p_avformat_close_input(&e->input);
    if (e->ipkt) p_av_packet_free(&e->ipkt);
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
