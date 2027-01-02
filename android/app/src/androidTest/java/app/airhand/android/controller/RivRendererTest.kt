package app.airhand.android.controller

import android.graphics.PixelFormat
import android.media.ImageReader
import android.os.Handler
import android.os.Looper
import android.util.Base64
import app.airhand.android.core.Codec
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Assert.fail
import org.junit.Test
import java.util.concurrent.Semaphore
import java.util.concurrent.TimeUnit

class RivRendererTest {
    /** 模拟竖屏手机放大、缩回静止桌面。接收端的尺寸不变，每个画布只提交一帧。 */
    @Test fun resizeKeepsTheSurfaceAndSubmitsAtCanvasResolution() {
        // riv-hybrid Sender::submit_framed，Session(1, size, 60, None)，纯色 RGB(123, 123, 123)。
        val small = Triple(64, 40, "AAAAAAAAAAEAQAAoADwAAlT3OwAAAAEAAAAAAQAAAAEBANmTR/wE+v/5UgF7e3tXNcA4")
        val large = Triple(128, 80, "AAAAAAAAAAEAgABQADwAvTdh/AAAAAEAAAAAAQAAAAEBAL7T2vgEolV76gF7e3vI6rSs")
        ImageReader.newInstance(360, 800, PixelFormat.RGBA_8888, 2).use { reader ->
            val target = reader.surface
            val handler = Handler(Looper.getMainLooper())
            val ready = Semaphore(0)
            reader.setOnImageAvailableListener({ ready.release() }, handler)
            for ((w, h, data) in listOf(small, large, small)) {
                val renderer = RivRenderer(target, handler, AvSync(), w, h, { _, _, _ -> }, { _, _, why -> fail(why) })
                try {
                    val bytes = Base64.decode(data, Base64.DEFAULT)
                    val header = Media.Video(1, true, Codec.RIV, w, h, 1L)
                    renderer.submit(VideoPacket(header, bytes, bytes.size, null, null, offset = 0), mask = 0)
                    assertTrue(ready.tryAcquire(2, TimeUnit.SECONDS))
                    checkNotNull(reader.acquireNextImage()).use { frame ->
                        assertEquals(w, frame.width)
                        assertEquals(h, frame.height)
                        assertEquals(123, frame.planes[0].buffer.get(0).toInt())
                    }
                } finally {
                    renderer.release(confirm = false)
                }
            }
            // 不带 RIV 尺寸的下一个生产者仍能使用原来的默认尺寸。
            val canvas = target.lockCanvas(null)
            try {
                assertEquals(reader.width, canvas.width)
                assertEquals(reader.height, canvas.height)
            } finally {
                target.unlockCanvasAndPost(canvas)
            }
        }
    }
}
