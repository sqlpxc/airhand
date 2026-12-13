package app.airhand.android.ui.session

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class TvAutoCropTest {
    private val size = TvCrop.FULL.right
    private val landscapeInPortrait = TvCrop(0, 72, size, 120)
    private val detector = TvCropDetector()

    private fun picture(area: TvCrop) = IntArray(size * size) { i ->
        if (i % size in area.left until area.right && i / size in area.top until area.bottom) {
            0xff30a0e0.toInt()
        } else {
            0xff080c05.toInt() // 解码出来的黑边不一定是纯黑
        }
    }

    @Test
    fun landscapeVideoInPortraitFillsTheTvWithoutStretching() {
        val pixels = picture(landscapeInPortrait)
        // 黑边里的亮点、手机底部的一条手势提示不影响边界。
        pixels[7 * size + 10] = -1
        pixels.fill(-1, 188 * size + 70, 188 * size + 122)
        assertEquals(TvCrop.FULL, detector.sample(pixels))
        val crop = detector.sample(pixels)
        assertEquals(landscapeInPortrait, crop)
        val frame = crop.frame(1080, 2400, 1920, 1080)
        assertEquals(frame.width / 1080, frame.height / 2400, 0.001f)
        assertTrue(frame.width >= 1920)
        // 黑边比取样结果每边厚半格也要铺满。
        assertEquals(0f, frame.top + frame.height * (crop.top + 0.5f) / size, 0.01f)
        assertEquals(1080f, frame.top + frame.height * (crop.bottom - 0.5f) / size, 0.01f)
    }

    @Test
    fun unequalSideBarsAndWindowboxingCenterTheContentNotTheSurface() {
        for (area in listOf(TvCrop(24, 0, 178, size), TvCrop(28, 20, 172, 164))) {
            val pixels = picture(area)
            detector.sample(pixels)
            val crop = detector.sample(pixels)
            assertEquals(area, crop)
            val frame = crop.frame(if (area.top == 0) 2400 else 1920, 1080, 1920, 1080)
            assertEquals(960f, frame.left + frame.width * (area.left + area.right) / (2 * size), 0.01f)
            assertEquals(540f, frame.top + frame.height * (area.top + area.bottom) / (2 * size), 0.01f)
            assertTrue(frame.width * (area.right - area.left) / size >= 1920f)
            assertTrue(frame.height * (area.bottom - area.top) / size >= 1080f)
        }
    }

    @Test
    fun videoCanBeAboveTheMiddleOfThePhone() {
        val area = TvCrop(0, 24, size, 72)
        val pixels = picture(area)
        detector.sample(pixels)
        val crop = detector.sample(pixels)
        assertEquals(area, crop)
        val frame = crop.frame(1080, 2400, 1920, 1080)
        assertEquals(540f, frame.top + frame.height / 4, 0.01f)
    }

    @Test
    fun intactPhoneAndPortraitInsideLandscapeAreNotCutToAStrip() {
        val full = TvCrop.FULL.frame(1080, 2400, 1920, 1080)
        assertEquals(486f, full.width, 0.01f)
        assertEquals(1080f, full.height, 0.01f)
        assertEquals(717f, full.left, 0.01f)
        val portrait = TvCrop(72, 0, 120, size)
        val pixels = picture(portrait)
        detector.sample(pixels)
        val frame = detector.sample(pixels).frame(1920, 1080, 1920, 1080)
        assertEquals(1080f, frame.height, 0.01f)
        assertEquals(0f, frame.top, 0.01f)
    }

    @Test
    fun ignoresBlackFramesLogosAndSingleDarkEdges() {
        for (pixels in listOf(
            IntArray(size * size),
            picture(TvCrop(68, 70, 124, 122)),
            picture(TvCrop(0, 0, size, 160)),
        )) {
            repeat(3) { assertEquals(TvCrop.FULL, detector.sample(pixels)) }
        }
    }

    @Test
    fun waitsForStableEdgesAndReleasesWhenBarsDisappearWithoutAResolutionChange() {
        val video = picture(landscapeInPortrait)
        val phone = picture(TvCrop.FULL)
        val dark = IntArray(size * size)
        assertEquals(TvCrop.FULL, detector.sample(video))
        assertEquals(TvCrop.FULL, detector.sample(dark))
        assertEquals(TvCrop.FULL, detector.sample(video))
        assertEquals(landscapeInPortrait, detector.sample(video))
        repeat(3) { assertEquals(landscapeInPortrait, detector.sample(dark)) }
        repeat(3) { assertEquals(landscapeInPortrait, detector.sample(picture(landscapeInPortrait.copy(top = 71)))) }
        assertEquals(landscapeInPortrait, detector.sample(phone))
        assertEquals(TvCrop.FULL, detector.sample(phone))
    }

    @Test
    fun sparseContentWithinTheVideoKeepsTheCropButTextAcrossThePhoneReleasesIt() {
        val video = picture(landscapeInPortrait)
        detector.sample(video)
        assertEquals(landscapeInPortrait, detector.sample(video))
        val credits = picture(TvCrop(60, 88, 132, 104))
        repeat(3) { assertEquals(landscapeInPortrait, detector.sample(credits)) }
        val darkUi = IntArray(size * size) { if (it % 23 == 0) -1 else 0 }
        detector.sample(darkUi)
        assertEquals(TvCrop.FULL, detector.sample(darkUi))
    }

    @Test
    fun failedCopiesFallBackToFitAndCanRecover() {
        val video = picture(landscapeInPortrait)
        detector.sample(video)
        assertEquals(landscapeInPortrait, detector.sample(video))
        assertEquals(landscapeInPortrait, detector.sample(null))
        assertEquals(TvCrop.FULL, detector.sample(null))
        detector.sample(video)
        assertEquals(landscapeInPortrait, detector.sample(video))
    }
}
