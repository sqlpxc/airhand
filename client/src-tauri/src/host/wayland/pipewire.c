// Capture a PipeWire ScreenCast monitor stream (video frames + SPA_META_Cursor metadata)
// over the file descriptor returned by org.freedesktop.portal.ScreenCast.OpenPipeWireRemote.
#include <errno.h>
#include <pthread.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#include <pipewire/pipewire.h>
#include <spa/buffer/buffer.h>
#include <spa/buffer/meta.h>
#include <spa/param/video/format-utils.h>
#include <spa/pod/builder.h>
#include <spa/utils/result.h>

#define AH_MAX_CURSOR_DIM 256
#define AH_MAX_CURSOR_BYTES (AH_MAX_CURSOR_DIM * AH_MAX_CURSOR_DIM * 4)

struct ah_pw_cursor_out {
    uint64_t seq;
    uint64_t bitmap_seq;
    int32_t x;
    int32_t y;
    uint16_t width;
    uint16_t height;
    uint16_t hot_x;
    uint16_t hot_y;
    uint8_t visible;
    uint8_t has_position;
    uint8_t has_bitmap;
};

struct ah_pw_capture {
    struct pw_thread_loop *loop;
    struct pw_context *context;
    struct pw_core *core;
    struct pw_stream *stream;
    struct spa_hook core_listener;
    struct spa_hook stream_listener;

    struct spa_video_info_raw format;
    bool has_format;

    pthread_mutex_t mtx;
    pthread_cond_t cv;
    bool mtx_init;
    bool cv_init;

    bool ready;
    bool failed;
    bool disconnected;
    char err_msg[256];

    uint8_t *frame_bgra;
    size_t frame_cap;
    uint32_t frame_w;
    uint32_t frame_h;
    uint64_t frame_seq;

    uint64_t cursor_seq;
    uint64_t cursor_bitmap_seq;
    int32_t cursor_x;
    int32_t cursor_y;
    uint16_t cursor_w;
    uint16_t cursor_h;
    uint16_t cursor_hot_x;
    uint16_t cursor_hot_y;
    bool cursor_visible;
    bool cursor_has_pos;
    bool cursor_has_bmp;
    uint8_t cursor_rgba[AH_MAX_CURSOR_BYTES];
};

static pthread_once_t ah_pw_once = PTHREAD_ONCE_INIT;
static void ah_pw_init_lib(void) { pw_init(NULL, NULL); }

static void set_failure(struct ah_pw_capture *c, bool disconnected, const char *msg) {
    pthread_mutex_lock(&c->mtx);
    if (!c->failed) {
        c->failed = true;
        c->disconnected = disconnected;
        snprintf(c->err_msg, sizeof(c->err_msg), "%s", msg ? msg : "PipeWire stream error");
    }
    pthread_cond_broadcast(&c->cv);
    pthread_mutex_unlock(&c->mtx);
}

static void on_core_error(void *data, uint32_t id, int seq, int res, const char *message) {
    (void)seq;
    struct ah_pw_capture *c = data;
    if (id == PW_ID_CORE) {
        char buf[256];
        snprintf(buf, sizeof(buf), "PipeWire core error (%s): %s",
                 spa_strerror(res), message ? message : "");
        set_failure(c, res == -EPIPE || res == -ECONNRESET, buf);
    }
}

static const struct pw_core_events core_events = {
    .version = PW_VERSION_CORE_EVENTS,
    .error = on_core_error,
};

static void on_state_changed(void *data, enum pw_stream_state old,
                             enum pw_stream_state state, const char *error) {
    (void)old;
    struct ah_pw_capture *c = data;
    if (state == PW_STREAM_STATE_PAUSED || state == PW_STREAM_STATE_STREAMING) {
        pthread_mutex_lock(&c->mtx);
        c->ready = true;
        pthread_cond_broadcast(&c->cv);
        pthread_mutex_unlock(&c->mtx);
    } else if (state == PW_STREAM_STATE_ERROR) {
        char buf[256];
        snprintf(buf, sizeof(buf), "PipeWire stream error: %s", error ? error : "unknown");
        set_failure(c, false, buf);
    } else if (state == PW_STREAM_STATE_UNCONNECTED && old != PW_STREAM_STATE_CONNECTING) {
        set_failure(c, true, "PipeWire screen-cast stream ended");
    }
}

static void on_param_changed(void *data, uint32_t id, const struct spa_pod *param) {
    struct ah_pw_capture *c = data;
    if (!param || id != SPA_PARAM_Format) return;

    struct spa_video_info info;
    memset(&info, 0, sizeof(info));
    if (spa_format_video_raw_parse(param, &info.info.raw) < 0) return;

    c->format = info.info.raw;
    c->has_format = true;

    uint8_t meta_buf[1024];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(meta_buf, sizeof(meta_buf));
    const struct spa_pod *params[3];
    uint32_t n = 0;
    const int32_t cursor_min = (int32_t)sizeof(struct spa_meta_cursor);
    const int32_t cursor_max =
        (int32_t)(sizeof(struct spa_meta_cursor) + sizeof(struct spa_meta_bitmap) + AH_MAX_CURSOR_BYTES);

    params[n++] = spa_pod_builder_add_object(
        &b, SPA_TYPE_OBJECT_ParamMeta, SPA_PARAM_Meta,
        SPA_PARAM_META_type, SPA_POD_Id(SPA_META_Header),
        SPA_PARAM_META_size, SPA_POD_Int((int32_t)sizeof(struct spa_meta_header)));

    params[n++] = spa_pod_builder_add_object(
        &b, SPA_TYPE_OBJECT_ParamMeta, SPA_PARAM_Meta,
        SPA_PARAM_META_type, SPA_POD_Id(SPA_META_VideoCrop),
        SPA_PARAM_META_size, SPA_POD_Int((int32_t)sizeof(struct spa_meta_region)));

    params[n++] = spa_pod_builder_add_object(
        &b, SPA_TYPE_OBJECT_ParamMeta, SPA_PARAM_Meta,
        SPA_PARAM_META_type, SPA_POD_Id(SPA_META_Cursor),
        SPA_PARAM_META_size, SPA_POD_CHOICE_RANGE_Int(cursor_max, cursor_min, cursor_max));

    pw_stream_update_params(c->stream, params, n);
}

static uint8_t unpremul(uint8_t ch, uint8_t a) {
    if (a == 0) return 0;
    if (a == 255) return ch;
    uint32_t v = ((uint32_t)ch * 255u + (uint32_t)a / 2u) / (uint32_t)a;
    return (uint8_t)(v > 255u ? 255u : v);
}

static void convert_cursor_bitmap(struct ah_pw_capture *c, const struct spa_meta_cursor *mcs,
                                  const struct spa_meta_bitmap *bmp) {
    uint32_t w = bmp->size.width;
    uint32_t h = bmp->size.height;
    if (w == 0 || h == 0 || w > AH_MAX_CURSOR_DIM || h > AH_MAX_CURSOR_DIM || bmp->offset == 0) {
        c->cursor_visible = false;
        c->cursor_seq++;
        return;
    }
    const uint8_t *src_base = SPA_PTROFF(bmp, bmp->offset, const uint8_t);
    uint32_t stride = bmp->stride >= (int32_t)(w * 4) ? (uint32_t)bmp->stride : (w * 4);
    bool any_opaque = false;

    for (uint32_t y = 0; y < h; y++) {
        const uint8_t *srow = src_base + (size_t)y * stride;
        uint8_t *drow = c->cursor_rgba + (size_t)y * w * 4;
        for (uint32_t x = 0; x < w; x++) {
            const uint8_t *p = srow + x * 4;
            uint8_t r = 0, g = 0, b = 0, a = 255;
            switch (bmp->format) {
                case SPA_VIDEO_FORMAT_RGBA:
                    r = p[0]; g = p[1]; b = p[2]; a = p[3];
                    break;
                case SPA_VIDEO_FORMAT_RGBx:
                    r = p[0]; g = p[1]; b = p[2]; a = 255;
                    break;
                case SPA_VIDEO_FORMAT_ARGB:
                    a = p[0]; r = p[1]; g = p[2]; b = p[3];
                    break;
                case SPA_VIDEO_FORMAT_xRGB:
                    a = 255; r = p[1]; g = p[2]; b = p[3];
                    break;
                case SPA_VIDEO_FORMAT_ABGR:
                    a = p[0]; b = p[1]; g = p[2]; r = p[3];
                    break;
                case SPA_VIDEO_FORMAT_xBGR:
                    a = 255; b = p[1]; g = p[2]; r = p[3];
                    break;
                case SPA_VIDEO_FORMAT_BGRx:
                    b = p[0]; g = p[1]; r = p[2]; a = 255;
                    break;
                case SPA_VIDEO_FORMAT_BGRA:
                default:
                    b = p[0]; g = p[1]; r = p[2]; a = p[3];
                    break;
            }
            if (a != 0) any_opaque = true;
            drow[x * 4 + 0] = unpremul(r, a);
            drow[x * 4 + 1] = unpremul(g, a);
            drow[x * 4 + 2] = unpremul(b, a);
            drow[x * 4 + 3] = a;
        }
    }

    c->cursor_visible = any_opaque;
    if (any_opaque) {
        c->cursor_w = (uint16_t)w;
        c->cursor_h = (uint16_t)h;
        c->cursor_hot_x = mcs->hotspot.x < 0 ? 0 : (mcs->hotspot.x >= (int32_t)w ? (uint16_t)(w - 1) : (uint16_t)mcs->hotspot.x);
        c->cursor_hot_y = mcs->hotspot.y < 0 ? 0 : (mcs->hotspot.y >= (int32_t)h ? (uint16_t)(h - 1) : (uint16_t)mcs->hotspot.y);
        c->cursor_has_bmp = true;
        c->cursor_bitmap_seq++;
    }
    c->cursor_seq++;
}

static void copy_video_to_bgra(uint8_t *dst, const uint8_t *src, uint32_t w, uint32_t h,
                               uint32_t src_stride, enum spa_video_format fmt) {
    const size_t dst_row_bytes = (size_t)w * 4;
    for (uint32_t y = 0; y < h; y++) {
        const uint8_t *srow = src + (size_t)y * src_stride;
        uint8_t *drow = dst + (size_t)y * dst_row_bytes;
        switch (fmt) {
            case SPA_VIDEO_FORMAT_BGRA:
                memcpy(drow, srow, dst_row_bytes);
                break;
            case SPA_VIDEO_FORMAT_BGRx:
                memcpy(drow, srow, dst_row_bytes);
                for (uint32_t x = 0; x < w; x++) drow[x * 4 + 3] = 255;
                break;
            case SPA_VIDEO_FORMAT_RGBA:
                for (uint32_t x = 0; x < w; x++) {
                    drow[x * 4 + 0] = srow[x * 4 + 2];
                    drow[x * 4 + 1] = srow[x * 4 + 1];
                    drow[x * 4 + 2] = srow[x * 4 + 0];
                    drow[x * 4 + 3] = srow[x * 4 + 3];
                }
                break;
            case SPA_VIDEO_FORMAT_RGBx:
                for (uint32_t x = 0; x < w; x++) {
                    drow[x * 4 + 0] = srow[x * 4 + 2];
                    drow[x * 4 + 1] = srow[x * 4 + 1];
                    drow[x * 4 + 2] = srow[x * 4 + 0];
                    drow[x * 4 + 3] = 255;
                }
                break;
            default:
                memcpy(drow, srow, dst_row_bytes);
                break;
        }
    }
}

static void on_process(void *data) {
    struct ah_pw_capture *c = data;
    struct pw_buffer *pw_buf = NULL;

    while ((pw_buf = pw_stream_dequeue_buffer(c->stream)) != NULL) {
        struct spa_buffer *buf = pw_buf->buffer;
        struct spa_meta_header *hdr =
            spa_buffer_find_meta_data(buf, SPA_META_Header, sizeof(*hdr));
        bool corrupted = hdr && (hdr->flags & SPA_META_HEADER_FLAG_CORRUPTED);

        if (!corrupted && c->has_format) {
            pthread_mutex_lock(&c->mtx);

            struct spa_meta_cursor *mcs =
                spa_buffer_find_meta_data(buf, SPA_META_Cursor, sizeof(*mcs));
            if (mcs && spa_meta_cursor_is_valid(mcs)) {
                if (!c->cursor_has_pos || c->cursor_x != mcs->position.x || c->cursor_y != mcs->position.y) {
                    c->cursor_x = mcs->position.x;
                    c->cursor_y = mcs->position.y;
                    c->cursor_has_pos = true;
                    c->cursor_seq++;
                }
                if (mcs->bitmap_offset != 0) {
                    const struct spa_meta_bitmap *bmp =
                        SPA_PTROFF(mcs, mcs->bitmap_offset, const struct spa_meta_bitmap);
                    convert_cursor_bitmap(c, mcs, bmp);
                }
            }

            if (buf->n_datas > 0) {
                struct spa_data *d = &buf->datas[0];
                bool empty = (d->chunk == NULL) || (d->chunk->size == 0) ||
                             (d->chunk->flags & SPA_CHUNK_FLAG_CORRUPTED) || (d->data == NULL);
                if (!empty) {
                    uint32_t full_w = c->format.size.width;
                    uint32_t full_h = c->format.size.height;
                    uint32_t crop_x = 0, crop_y = 0, out_w = full_w, out_h = full_h;

                    struct spa_meta_region *crop =
                        spa_buffer_find_meta_data(buf, SPA_META_VideoCrop, sizeof(*crop));
                    if (crop && spa_meta_region_is_valid(crop) &&
                        crop->region.position.x >= 0 && crop->region.position.y >= 0 &&
                        crop->region.size.width > 0 && crop->region.size.height > 0 &&
                        (uint32_t)crop->region.position.x + crop->region.size.width <= full_w &&
                        (uint32_t)crop->region.position.y + crop->region.size.height <= full_h) {
                        crop_x = (uint32_t)crop->region.position.x;
                        crop_y = (uint32_t)crop->region.position.y;
                        out_w = crop->region.size.width;
                        out_h = crop->region.size.height;
                    }

                    uint32_t stride = d->chunk->stride > 0 ? (uint32_t)d->chunk->stride : full_w * 4;
                    uint32_t offset = d->chunk->offset < d->maxsize ? d->chunk->offset : 0;
                    size_t avail = d->maxsize - offset;
                    size_t needed_src = (size_t)(crop_y + out_h - 1) * stride + (size_t)(crop_x + out_w) * 4;
                    size_t out_bytes = (size_t)out_w * out_h * 4;

                    if (out_w > 0 && out_h > 0 && stride >= full_w * 4 && avail >= needed_src) {
                        if (c->frame_cap < out_bytes) {
                            uint8_t *nb = realloc(c->frame_bgra, out_bytes);
                            if (nb) {
                                c->frame_bgra = nb;
                                c->frame_cap = out_bytes;
                            }
                        }
                        if (c->frame_cap >= out_bytes) {
                            const uint8_t *src = (const uint8_t *)d->data + offset +
                                                 (size_t)crop_y * stride + (size_t)crop_x * 4;
                            copy_video_to_bgra(c->frame_bgra, src, out_w, out_h, stride, c->format.format);
                            c->frame_w = out_w;
                            c->frame_h = out_h;
                            c->frame_seq++;
                        }
                    }
                }
            }

            pthread_cond_broadcast(&c->cv);
            pthread_mutex_unlock(&c->mtx);
        }

        pw_stream_queue_buffer(c->stream, pw_buf);
    }
}

static const struct pw_stream_events stream_events = {
    .version = PW_VERSION_STREAM_EVENTS,
    .state_changed = on_state_changed,
    .param_changed = on_param_changed,
    .process = on_process,
};

void ah_pw_close(void *handle) {
    struct ah_pw_capture *c = handle;
    if (!c) return;
    if (c->loop) pw_thread_loop_stop(c->loop);
    if (c->stream) {
        spa_hook_remove(&c->stream_listener);
        pw_stream_destroy(c->stream);
    }
    if (c->core) {
        spa_hook_remove(&c->core_listener);
        pw_core_disconnect(c->core);
    }
    if (c->context) pw_context_destroy(c->context);
    if (c->loop) pw_thread_loop_destroy(c->loop);
    if (c->cv_init) pthread_cond_destroy(&c->cv);
    if (c->mtx_init) pthread_mutex_destroy(&c->mtx);
    free(c->frame_bgra);
    free(c);
}

static void add_timeout_ms(struct timespec *ts, uint32_t ms) {
    clock_gettime(CLOCK_MONOTONIC, ts);
    ts->tv_sec += ms / 1000;
    ts->tv_nsec += (long)(ms % 1000) * 1000000L;
    if (ts->tv_nsec >= 1000000000L) {
        ts->tv_sec += 1;
        ts->tv_nsec -= 1000000000L;
    }
}

void *ah_pw_open(int pw_fd, uint32_t node_id, char *error, size_t err_size) {
    pthread_once(&ah_pw_once, ah_pw_init_lib);

    struct ah_pw_capture *c = calloc(1, sizeof(*c));
    if (!c) {
        close(pw_fd);
        snprintf(error, err_size, "allocate PipeWire capture failed");
        return NULL;
    }

    if (pthread_mutex_init(&c->mtx, NULL) != 0) {
        close(pw_fd);
        free(c);
        snprintf(error, err_size, "pthread_mutex_init failed");
        return NULL;
    }
    c->mtx_init = true;

    pthread_condattr_t attr;
    pthread_condattr_init(&attr);
    pthread_condattr_setclock(&attr, CLOCK_MONOTONIC);
    int cv_rc = pthread_cond_init(&c->cv, &attr);
    pthread_condattr_destroy(&attr);
    if (cv_rc != 0) {
        close(pw_fd);
        ah_pw_close(c);
        snprintf(error, err_size, "pthread_cond_init failed");
        return NULL;
    }
    c->cv_init = true;

    c->loop = pw_thread_loop_new("airhand-pw-cap", NULL);
    if (!c->loop) {
        close(pw_fd);
        ah_pw_close(c);
        snprintf(error, err_size, "pw_thread_loop_new failed");
        return NULL;
    }

    c->context = pw_context_new(pw_thread_loop_get_loop(c->loop), NULL, 0);
    if (!c->context) {
        close(pw_fd);
        ah_pw_close(c);
        snprintf(error, err_size, "pw_context_new failed");
        return NULL;
    }

    if (pw_thread_loop_start(c->loop) < 0) {
        close(pw_fd);
        ah_pw_close(c);
        snprintf(error, err_size, "pw_thread_loop_start failed");
        return NULL;
    }

    pw_thread_loop_lock(c->loop);
    c->core = pw_context_connect_fd(c->context, pw_fd, NULL, 0);
    if (!c->core) {
        int err = errno;
        pw_thread_loop_unlock(c->loop);
        close(pw_fd);
        ah_pw_close(c);
        snprintf(error, err_size, "pw_context_connect_fd failed: %s", strerror(err));
        return NULL;
    }
    pw_core_add_listener(c->core, &c->core_listener, &core_events, c);

    struct pw_properties *props = pw_properties_new(
        PW_KEY_MEDIA_TYPE, "Video",
        PW_KEY_MEDIA_CATEGORY, "Capture",
        PW_KEY_MEDIA_ROLE, "Screen",
        NULL);
    c->stream = props ? pw_stream_new(c->core, "Airhand Screen Capture", props) : NULL;
    if (!c->stream) {
        pw_thread_loop_unlock(c->loop);
        ah_pw_close(c);
        snprintf(error, err_size, "pw_stream_new failed");
        return NULL;
    }
    pw_stream_add_listener(c->stream, &c->stream_listener, &stream_events, c);

    uint8_t pod_buf[1024];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(pod_buf, sizeof(pod_buf));
    struct spa_rectangle def_size = SPA_RECTANGLE(1920, 1080);
    struct spa_rectangle min_size = SPA_RECTANGLE(1, 1);
    struct spa_rectangle max_size = SPA_RECTANGLE(16384, 16384);
    struct spa_fraction def_fps = SPA_FRACTION(60, 1);
    struct spa_fraction min_fps = SPA_FRACTION(0, 1);
    struct spa_fraction max_fps = SPA_FRACTION(240, 1);

    const struct spa_pod *format = spa_pod_builder_add_object(
        &b, SPA_TYPE_OBJECT_Format, SPA_PARAM_EnumFormat,
        SPA_FORMAT_mediaType, SPA_POD_Id(SPA_MEDIA_TYPE_video),
        SPA_FORMAT_mediaSubtype, SPA_POD_Id(SPA_MEDIA_SUBTYPE_raw),
        SPA_FORMAT_VIDEO_format, SPA_POD_CHOICE_ENUM_Id(
            5,
            SPA_VIDEO_FORMAT_BGRx,
            SPA_VIDEO_FORMAT_BGRx,
            SPA_VIDEO_FORMAT_BGRA,
            SPA_VIDEO_FORMAT_RGBx,
            SPA_VIDEO_FORMAT_RGBA),
        SPA_FORMAT_VIDEO_size, SPA_POD_CHOICE_RANGE_Rectangle(&def_size, &min_size, &max_size),
        SPA_FORMAT_VIDEO_framerate, SPA_POD_CHOICE_RANGE_Fraction(&def_fps, &min_fps, &max_fps));

    int res = pw_stream_connect(
        c->stream,
        PW_DIRECTION_INPUT,
        node_id,
        PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS,
        &format,
        1);
    pw_thread_loop_unlock(c->loop);

    if (res < 0) {
        snprintf(error, err_size, "pw_stream_connect(node %u): %s", node_id, spa_strerror(res));
        ah_pw_close(c);
        return NULL;
    }

    struct timespec deadline;
    add_timeout_ms(&deadline, 3000);
    pthread_mutex_lock(&c->mtx);
    while (!c->ready && !c->failed) {
        if (pthread_cond_timedwait(&c->cv, &c->mtx, &deadline) == ETIMEDOUT) break;
    }
    bool ok = c->ready && !c->failed;
    if (!ok) {
        snprintf(error, err_size, "%s",
                 c->failed ? c->err_msg : "timed out waiting for PipeWire screen-cast stream");
    }
    pthread_mutex_unlock(&c->mtx);

    if (!ok) {
        ah_pw_close(c);
        return NULL;
    }
    return c;
}

// Wait up to `timeout_ms` for a frame newer than `*io_frame_seq` or cursor newer than `after_cursor_seq`.
// Returns:
//   0  - success (check `*out_has_frame` and `cursor_out->seq`)
//  -1  - stream error (`error` filled; `*out_disconnected = 1` if stopped/closed)
//  -2  - `dst_bgra` buffer is too small for `*out_w * *out_h * 4` (caller reallocates and calls again with timeout_ms=0)
int ah_pw_poll(void *handle, uint32_t timeout_ms,
               uint64_t *io_frame_seq, uint64_t after_cursor_seq,
               uint8_t *dst_bgra, size_t dst_cap,
               uint32_t *out_w, uint32_t *out_h, uint8_t *out_has_frame,
               struct ah_pw_cursor_out *cursor_out,
               uint8_t *dst_cursor_rgba, uint64_t after_bitmap_seq,
               uint8_t *out_disconnected, char *error, size_t err_size) {
    struct ah_pw_capture *c = handle;
    *out_has_frame = 0;
    *out_disconnected = 0;

    struct timespec deadline;
    add_timeout_ms(&deadline, timeout_ms);

    pthread_mutex_lock(&c->mtx);
    while (!c->failed && c->frame_seq <= *io_frame_seq && c->cursor_seq <= after_cursor_seq) {
        if (timeout_ms == 0) break;
        if (pthread_cond_timedwait(&c->cv, &c->mtx, &deadline) == ETIMEDOUT) break;
    }

    if (c->failed) {
        *out_disconnected = c->disconnected ? 1 : 0;
        snprintf(error, err_size, "%s", c->err_msg);
        pthread_mutex_unlock(&c->mtx);
        return -1;
    }

    if (c->frame_seq > *io_frame_seq && c->frame_bgra && c->frame_w > 0 && c->frame_h > 0) {
        *out_w = c->frame_w;
        *out_h = c->frame_h;
        size_t need = (size_t)c->frame_w * c->frame_h * 4;
        if (dst_cap < need) {
            pthread_mutex_unlock(&c->mtx);
            return -2;
        }
        memcpy(dst_bgra, c->frame_bgra, need);
        *io_frame_seq = c->frame_seq;
        *out_has_frame = 1;
    }

    cursor_out->seq = c->cursor_seq;
    cursor_out->bitmap_seq = c->cursor_bitmap_seq;
    cursor_out->x = c->cursor_x;
    cursor_out->y = c->cursor_y;
    cursor_out->width = c->cursor_w;
    cursor_out->height = c->cursor_h;
    cursor_out->hot_x = c->cursor_hot_x;
    cursor_out->hot_y = c->cursor_hot_y;
    cursor_out->visible = c->cursor_visible ? 1 : 0;
    cursor_out->has_position = c->cursor_has_pos ? 1 : 0;
    cursor_out->has_bitmap = 0;

    if (c->cursor_has_bmp && c->cursor_bitmap_seq > after_bitmap_seq &&
        c->cursor_w > 0 && c->cursor_h > 0) {
        size_t bytes = (size_t)c->cursor_w * c->cursor_h * 4;
        memcpy(dst_cursor_rgba, c->cursor_rgba, bytes);
        cursor_out->has_bitmap = 1;
    }

    pthread_mutex_unlock(&c->mtx);
    return 0;
}
