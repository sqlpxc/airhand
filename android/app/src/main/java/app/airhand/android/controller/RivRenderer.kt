package app.airhand.android.controller

import android.graphics.SurfaceTexture
import android.media.MediaCodec
import android.media.MediaFormat
import android.opengl.EGL14
import android.opengl.EGLSurface
import android.opengl.GLES20
import android.os.Handler
import android.view.Surface
import app.airhand.android.core.Codec
import app.airhand.android.core.Egl
import app.airhand.android.core.Native
import app.airhand.android.core.TextureBlit

/**
 * The decode Handler owns all three references (Core, GL desktop, OES video).
 * Keep at most one uncommitted composite. The bounded VideoQueue retains later
 * compressed messages, never a queue of 4K bitmaps. A desktop-only edit can
 * reuse the hardware picture, and removing it needs no readback or repaint.
 */
internal class RivRenderer(
    private val target: Surface,
    private val handler: Handler,
    private val sync: AvSync,
    private val width: Int,
    private val height: Int,
    private val presented: (Codec?, Long, Boolean) -> Unit,
    private val failed: (Codec?, Boolean, String) -> Unit,
) {
    private val egl = Egl(recordable = false)
    private val window: EGLSurface
    private val screen: TextureBlit

    init {
        // 只改 EGL 即将提交的缓冲区。setFixedSize 会先改变 SurfaceView 的裁剪和缩放，
        // 放大换分辨率时，旧帧会按新尺寸显示，直到新画布的第一帧到达。
        var created: EGLSurface? = null
        try {
            check(Native.rivSetBufferSize(target, width, height)) { "cannot size RIV buffers" }
            created = egl.windowSurface(target)
            window = created
            egl.makeCurrent(window)
            val w = egl.dimension(window, EGL14.EGL_WIDTH)
            val h = egl.dimension(window, EGL14.EGL_HEIGHT)
            check(w == width && h == height) { "RIV surface ${w}x$h, expected ${width}x$height" }
            screen = TextureBlit(external = false, filter = GLES20.GL_NEAREST)
        } catch (e: Exception) {
            created?.let(egl::destroy)
            releaseEgl()
            throw e
        }
    }

    private val flip = floatArrayOf(1f,0f,0f,0f, 0f,-1f,0f,0f, 0f,0f,1f,0f, 0f,1f,0f,1f)
    private val matrix = FloatArray(16)
    private val u = IntArray(12)
    private var allocated = false
    private var video: TextureBlit? = null
    private var oes: SurfaceTexture? = null
    private var surface: Surface? = null
    private var mc: MediaCodec? = null
    private val inputs = ArrayDeque<Int>()
    private var packet: VideoPacket? = null
    private var unit: VideoPacket? = null
    private var layer: Codec? = null
    private var start = 0L
    private var pts = 0L
    private var key = false
    private val timeout = Runnable { failed(layer, key, "video output timed out") }
    var busy = false
        private set

    fun submit(p: VideoPacket, mask: Int) {
        start = System.nanoTime()
        packet = p
        key = p.key
        pts = p.ptsUs
        layer = null
        try {
            check(p.width == width && p.height == height &&
                Native.rivDecode(p.data, p.offset, p.length, key, width, height, mask, u)) { "invalid RIV record" }
            if (u[2] != 0) {
                GLES20.glBindTexture(GLES20.GL_TEXTURE_2D, screen.texture)
                if (!allocated) {
                    GLES20.glTexImage2D(GLES20.GL_TEXTURE_2D, 0, GLES20.GL_RGBA, width, height, 0,
                        GLES20.GL_RGBA, GLES20.GL_UNSIGNED_BYTE, null)
                    allocated = true
                }
                GLES20.glTexSubImage2D(GLES20.GL_TEXTURE_2D, 0, u[0], u[1], u[2], u[3],
                    GLES20.GL_RGBA, GLES20.GL_UNSIGNED_BYTE, checkNotNull(Native.rivPixels()))
                check(GLES20.glGetError() == GLES20.GL_NO_ERROR) { "desktop texture upload failed" }
            }
            layer = Codec.fromId(u[8])
            if (u[11] == 0) {
                if (layer == null) closeVideo()
                packet = null
                p.finish()
                draw(false)
                return
            }
            busy = true
            val inner = p.layer(checkNotNull(layer), u)
            if (inner.key) openVideo(inner)
            unit = inner
            handler.postDelayed(timeout, 1500)
            queueInput()
        } catch (e: Exception) {
            failed(layer, key, e.toString())
        }
    }

    private fun draw(async: Boolean) {
        if (u[6] != width || u[7] != height) {
            check(allocated)
            screen.draw(width, height, flip)
        }
        if (layer != null) {
            checkNotNull(video).draw(u[6], u[7], matrix, u[4], height - u[5] - u[7])
        }
        val now = System.nanoTime()
        egl.swap(window, if (sync.enabled) sync.renderTimeNs(pts, now) else now)
        if (async) handler.removeCallbacks(timeout)
        busy = false
        presented(layer, now - start, async)
    }

    private fun openVideo(p: VideoPacket) {
        closeVideo()
        val output = TextureBlit()
        video = output
        val texture = SurfaceTexture(output.texture)
        oes = texture
        texture.setDefaultBufferSize(p.width, p.height)
        texture.setOnFrameAvailableListener({ source ->
            if (source === oes && busy) {
                try {
                    source.updateTexImage()
                    source.getTransformMatrix(matrix)
                    draw(true)
                } catch (e: Exception) {
                    failed(layer, key, e.toString())
                }
            }
        }, handler)
        surface = Surface(texture)
        val name = VideoDecoder.decoderInfo(p.codec)?.name
        val (fast, basic) = VideoDecoder.formats(p)
        for (format in listOf(fast, basic)) {
            val decoder = name?.let { MediaCodec.createByCodecName(it) }
                ?: MediaCodec.createDecoderByType(p.codec.mime)
            try {
                decoder.setCallback(callback, handler)
                decoder.configure(format, surface, null, 0)
                decoder.start()
                mc = decoder
                return
            } catch (e: Exception) {
                decoder.release()
                if (format === basic) throw e
            }
        }
    }

    private fun queueInput() {
        val p = unit ?: return
        val idx = inputs.removeFirstOrNull() ?: return
        val decoder = checkNotNull(mc)
        checkNotNull(decoder.getInputBuffer(idx)).apply { clear(); put(p.data, p.offset, p.length) }
        decoder.queueInputBuffer(idx, 0, p.length, p.ptsUs, if (p.key) MediaCodec.BUFFER_FLAG_KEY_FRAME else 0)
        unit = null
        packet?.finish()
        packet = null
    }

    private val callback = object : MediaCodec.Callback() {
        override fun onInputBufferAvailable(codec: MediaCodec, index: Int) {
            if (codec !== mc) return
            inputs.addLast(index)
            try { queueInput() } catch (e: Exception) { failed(layer, key, e.toString()) }
        }

        override fun onOutputBufferAvailable(codec: MediaCodec, index: Int, info: MediaCodec.BufferInfo) {
            if (codec !== mc) return
            try {
                codec.releaseOutputBuffer(index, busy && info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG == 0)
            } catch (e: Exception) { failed(layer, key, e.toString()) }
        }

        override fun onOutputFormatChanged(codec: MediaCodec, format: MediaFormat) {
            if (codec !== mc) return
            fun size(axis: String, from: String, to: String) =
                if (format.containsKey(to) && format.containsKey(from)) format.getInteger(to) - format.getInteger(from) + 1
                else format.getInteger(axis)
            if (size("width", "crop-left", "crop-right") != u[6] || size("height", "crop-top", "crop-bottom") != u[7]) {
                failed(layer, key, "unexpected video dimensions")
            }
        }

        override fun onError(codec: MediaCodec, e: MediaCodec.CodecException) {
            if (codec === mc) failed(layer, key, e.diagnosticInfo)
        }
    }

    private fun closeVideo() {
        val decoder = mc
        mc = null
        inputs.clear()
        runCatching { decoder?.release() }
        surface?.release()
        surface = null
        oes?.release()
        oes = null
        video?.release()
        video = null
    }

    fun release(confirm: Boolean) {
        handler.removeCallbacks(timeout)
        packet?.finish(confirm)
        packet = null
        unit = null
        closeVideo()
        screen.release()
        egl.destroy(window)
        releaseEgl()
        Native.rivReset()
    }

    private fun releaseEgl() {
        egl.release()
        // 后续可能直接由 MediaCodec 输出到同一个 Surface。
        if (target.isValid) Native.rivSetBufferSize(target, 0, 0)
    }
}
