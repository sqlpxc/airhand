package app.airhand.android.controller

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class VideoFitTest {
    /** 常见的 4K 电视解码器：只认横着的 4096×2304 */
    private val landscape4k = { w: Int, h: Int -> w <= 4096 && h <= 2304 }

    /** 只到 1080p 的解码器：按宏块数算（1920×1088 = 8160 个） */
    private val blocks1080p = { w: Int, h: Int -> w <= 4096 && h <= 4096 && ((w + 15) / 16) * ((h + 15) / 16) <= 8160 }

    @Test
    fun keepsTheRequestWhenItFits() {
        assertEquals(1080, VideoFit.maxShort(1080, 2400, 1080) { _, _ -> true })
        assertEquals(0, VideoFit.maxShort(1080, 2400, 0) { _, _ -> true })
        assertEquals(720, VideoFit.maxShort(1080, 2400, 720, blocks1080p))
        // 横屏的 1080p 桌面正好放得下（编出来是 1920×1080，按宏块对齐是 1920×1088）
        assertEquals(1080, VideoFit.maxShort(1920, 1080, 1080) { w, h -> w <= 1920 && h <= 1088 })
        assertEquals(0, VideoFit.maxShort(2400, 1080, 0, landscape4k))
    }

    @Test
    fun shrinksAPortraitPhoneUntilTheDecoderTakesIt() {
        val s = VideoFit.maxShort(1080, 2400, 1080, landscape4k)
        assertTrue("got $s", s in 1000 until 1080)
        VideoFit.sizes(1080, 2400, s).forEach { (w, h) -> assertTrue("${w}x$h", landscape4k(w, h)) }

        // 原样（0 = 不限）和更高的画质也一样
        assertEquals(s, VideoFit.maxShort(1080, 2400, 0, landscape4k))
        assertEquals(s, VideoFit.maxShort(1080, 2400, 1440, landscape4k))

        val b = VideoFit.maxShort(1080, 2400, 1080, blocks1080p)
        assertTrue("got $b", b in 720 until 1080)
        VideoFit.sizes(1080, 2400, b).forEach { (w, h) -> assertTrue("${w}x$h", blocks1080p(w, h)) }
        // 尽量大：再大一档就放不下了
        assertTrue(VideoFit.sizes(1080, 2400, b + 8).any { (w, h) -> !blocks1080p(w, h) })
    }

    @Test
    fun shrinksA4kDesktopForA1080pDecoder() {
        val s = VideoFit.maxShort(3840, 2160, 1440, blocks1080p)
        assertTrue("got $s", s in 1000..1080)
        VideoFit.sizes(3840, 2160, s).forEach { (w, h) -> assertTrue("${w}x$h", blocks1080p(w, h)) }
    }

    @Test
    fun givesUpWhenNothingReasonableFits() {
        assertEquals(1080, VideoFit.maxShort(1080, 2400, 1080) { _, _ -> false })
        assertEquals(0, VideoFit.maxShort(0, 0, 0) { _, _ -> false })
    }

    @Test
    fun sizesMatchBothHosts() {
        // Android 被控端 16 对齐，桌面被控端取偶数
        assertEquals(listOf(1088 to 2400, 1080 to 2400), VideoFit.sizes(1080, 2400, 0))
        assertEquals(listOf(720 to 1600, 720 to 1600), VideoFit.sizes(1080, 2400, 720))
        assertEquals(listOf(1920 to 1088, 1920 to 1080), VideoFit.sizes(3840, 2160, 1080))
    }

    @Test
    fun stricter() {
        assertEquals(720, VideoFit.stricter(0, 720))
        assertEquals(720, VideoFit.stricter(720, 0))
        assertEquals(720, VideoFit.stricter(1080, 720))
        assertEquals(0, VideoFit.stricter(0, 0))
    }

    @Test
    fun looser() {
        assertEquals(0, VideoFit.looser(0, 720))
        assertEquals(0, VideoFit.looser(720, 0))
        assertEquals(1440, VideoFit.looser(1080, 1440))
        assertEquals(1440, VideoFit.looser(1440, 1080))
    }

    @Test
    fun zoomAsksForTheNextStepUpToNative() {
        // 4K 桌面在 2400×1080 的手机上完整显示是 1920×1080：1080p 就够
        assertEquals(1080, VideoFit.zoomMaxShort(3840, 2160, 1920f, 1080f))
        // 只放大了一点点（不到 4%）：不要更高的一档
        assertEquals(1080, VideoFit.zoomMaxShort(3840, 2160, 1920f * 1.03f, 1080f * 1.03f))
        assertEquals(1440, VideoFit.zoomMaxShort(3840, 2160, 1920f * 1.2f, 1080f * 1.2f))
        // 够到对方屏幕的短边：原始分辨率
        assertEquals(0, VideoFit.zoomMaxShort(3840, 2160, 1920f * 1.5f, 1080f * 1.5f))
        assertEquals(0, VideoFit.zoomMaxShort(2560, 1440, 3840f, 2160f))
        assertEquals(720, VideoFit.zoomMaxShort(2560, 1440, 1280f, 720f))
        // 竖屏手机放大两倍
        assertEquals(0, VideoFit.zoomMaxShort(1080, 2400, 2070f, 4600f))
        // 还不知道对方屏幕多大
        assertEquals(0, VideoFit.zoomMaxShort(0, 0, 100f, 100f))
    }

    @Test
    fun zoomNeverLowersTheChosenQuality() {
        // 画质设置是原始分辨率（0）或者比放大需要的还高：照原样
        assertEquals(0, VideoFit.looser(0, VideoFit.zoomMaxShort(3840, 2160, 2304f, 1296f)))
        assertEquals(2160, VideoFit.looser(2160, VideoFit.zoomMaxShort(3840, 2160, 2304f, 1296f)))
        assertEquals(1440, VideoFit.looser(1080, VideoFit.zoomMaxShort(3840, 2160, 2304f, 1296f)))
    }

    /** 和桌面控制台 client/tests/fit.test.ts、iOS 的 VideoFitTests 同样的用例 */
    @Test
    fun viewMaxShortAsksForWhatTheViewShows() {
        assertEquals(0, VideoFit.viewMaxShort(1920, 1080, 1920, 1080))
        assertEquals(0, VideoFit.viewMaxShort(1920, 1080, 2560, 1400))
        assertEquals(1079, VideoFit.viewMaxShort(1920, 1080, 1919, 1080))
        assertEquals(VideoFit.MIN_SHORT, VideoFit.viewMaxShort(2880, 1800, 320, 200))
        assertEquals(0, VideoFit.viewMaxShort(0, 0, 100, 100))
        assertEquals(0, VideoFit.viewMaxShort(1920, 1080, 0, 0))
        // 4K 的电脑在 3392×2400 的平板、2400×1080 的手机上横着看
        assertEquals(1908, VideoFit.viewMaxShort(3840, 2160, 3392, 2400))
        assertEquals(1080, VideoFit.viewMaxShort(3840, 2160, 2400, 1080))
    }

    /** 桌面被控端按要的短边上限编出来的画面放得进视图，而且和它差不多大：按 1:1 显示（不缩放第二次） */
    @Test
    fun requestedFrameFitsTheViewAndShowsOneToOne() {
        val screens = listOf(3840 to 2160, 2560 to 1440, 2560 to 1600, 3024 to 1964, 1920 to 1080, 5120 to 2880, 1080 to 2400)
        val views = listOf(3392 to 2400, 2400 to 3392, 2400 to 1080, 1080 to 2400, 2560 to 1600, 1920 to 1200)
        for ((w, h) in screens) {
            for ((vw, vh) in views) {
                val ms = VideoFit.viewMaxShort(w, h, vw, vh)
                if (ms == 0) {
                    assertTrue("${w}x$h in ${vw}x$vh", w <= vw && h <= vh)
                    continue
                }
                val (fw, fh) = VideoFit.sizes(w, h, ms)[1]
                assertTrue("${w}x$h in ${vw}x$vh: ${fw}x$fh", fw <= vw && fh <= vh)
                if (ms > VideoFit.MIN_SHORT) {
                    val s = minOf(vw.toFloat() / fw, vh.toFloat() / fh)
                    assertTrue("${w}x$h in ${vw}x$vh: ${fw}x$fh would be scaled by $s", s < VideoFit.SNAP)
                }
            }
        }
    }
}
