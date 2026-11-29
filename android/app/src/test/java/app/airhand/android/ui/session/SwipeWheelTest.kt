package app.airhand.android.ui.session

import android.view.MotionEvent.ACTION_CANCEL
import android.view.MotionEvent.ACTION_DOWN
import android.view.MotionEvent.ACTION_MOVE
import android.view.MotionEvent.ACTION_POINTER_DOWN
import android.view.MotionEvent.ACTION_UP
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

/** 被系统改成单指滑动的外接鼠标滚轮（华为平板）：认出来换成滚轮格数，别的触摸照常交给手势 */
class SwipeWheelTest {
    /** 一格 144 像素（64 dp，2.25 倍） */
    private val notch = 144f
    private val out = ArrayList<Pair<Int, Int>>()
    private val w = SwipeWheel(notch) { h, v, _ -> out += h to v }

    private fun ev(action: Int, x: Float, y: Float, swipeLike: Boolean = true) = w.touch(action, x, y, 0L, swipeLike)

    /** 系统合成的一格：从 (x, y) 按下，分两次各移一半，抬起 */
    private fun notch(x: Float, y: Float, dx: Float, dy: Float) {
        assertTrue(ev(ACTION_DOWN, x, y))
        assertTrue(ev(ACTION_MOVE, x + dx / 2, y + dy / 2))
        assertTrue(ev(ACTION_MOVE, x + dx, y + dy))
        assertTrue(ev(ACTION_UP, x + dx, y + dy))
    }

    /** 内容跟着手指走：手指往上滑一格 = 往下滚一格，往下滑 = 往上滚；一格只发一次 */
    @Test
    fun oneNotchIsOneWheelStep() {
        w.pointerAt(500f, 300f)
        assertTrue(ev(ACTION_DOWN, 500f, 300f))
        assertTrue(ev(ACTION_MOVE, 500f, 228f))
        assertEquals(emptyList<Pair<Int, Int>>(), out)
        assertTrue(ev(ACTION_MOVE, 500f, 156f))
        assertTrue(ev(ACTION_UP, 500f, 156f))
        assertEquals(listOf(0 to -1), out)

        out.clear()
        notch(500f, 300f, 0f, notch)
        assertEquals(listOf(0 to 1), out)
    }

    /** 往左滑 = 往右滚 */
    @Test
    fun horizontal() {
        w.pointerAt(500f, 300f)
        notch(500f, 300f, -notch, 0f)
        notch(500f, 300f, notch, 0f)
        assertEquals(listOf(1 to 0, -1 to 0), out)
    }

    /** 不是从鼠标指针那里开始的（或者还没见过鼠标）：照常交给手势 */
    @Test
    fun mustStartAtTheMousePointer() {
        assertFalse(ev(ACTION_DOWN, 500f, 300f))
        assertFalse(ev(ACTION_MOVE, 500f, 156f))
        assertFalse(ev(ACTION_UP, 500f, 156f))
        w.pointerAt(100f, 100f)
        assertFalse(ev(ACTION_DOWN, 500f, 300f))
        assertFalse(ev(ACTION_MOVE, 500f, 156f))
        assertFalse(ev(ACTION_UP, 500f, 156f))
        // 差不到 1 像素算在指针那里
        w.pointerAt(500.5f, 299.5f)
        notch(500f, 300f, 0f, -notch)
        assertEquals(listOf(0 to -1), out)
    }

    /** 真的手指、触控笔、鼠标按键（不像滚轮）就算按在指针那里也照常交给手势 */
    @Test
    fun fingersPassThrough() {
        w.pointerAt(500f, 300f)
        assertFalse(ev(ACTION_DOWN, 500f, 300f, swipeLike = false))
        assertFalse(ev(ACTION_MOVE, 500f, 156f, swipeLike = false))
        assertFalse(ev(ACTION_UP, 500f, 156f, swipeLike = false))
        assertTrue(out.isEmpty())
    }

    /** 中途不像滚轮了：到抬起为止都吃掉（手势不会收到没头的一串），也不再滚；下一串重新认 */
    @Test
    fun aBrokenSequenceIsSwallowedUntilItEnds() {
        w.pointerAt(500f, 300f)
        assertTrue(ev(ACTION_DOWN, 500f, 300f))
        assertTrue(ev(ACTION_POINTER_DOWN, 500f, 300f, swipeLike = false))
        assertTrue(ev(ACTION_MOVE, 500f, 0f, swipeLike = false))
        assertTrue(ev(ACTION_MOVE, 500f, 156f))
        assertTrue(ev(ACTION_CANCEL, 500f, 156f))
        assertTrue(out.isEmpty())
        assertFalse(ev(ACTION_DOWN, 500f, 300f, swipeLike = false))
        assertFalse(ev(ACTION_UP, 500f, 300f, swipeLike = false))
    }

    /** 原地按下抬起（没移动）也吃掉：不会变成点击 */
    @Test
    fun noClickWithoutMovement() {
        w.pointerAt(500f, 300f)
        assertTrue(ev(ACTION_DOWN, 500f, 300f))
        assertTrue(ev(ACTION_UP, 500f, 300f))
        assertTrue(out.isEmpty())
    }

    /** 一格滑得短一些的机器（48 dp）：不够一格的留到下一次，4 格滚 3 格，不会一直滚不动 */
    @Test
    fun shorterNotchesAddUp() {
        w.pointerAt(500f, 300f)
        repeat(4) { notch(500f, 300f, 0f, -notch * 0.75f) }
        assertEquals(listOf(0 to -1, 0 to -1, 0 to -1), out)
    }

    /** 换算差一点点也算一格；换方向时丢掉反方向攒着的 */
    @Test
    fun roundingAndChangingDirection() {
        w.pointerAt(500f, 300f)
        notch(500f, 300f, 0f, -notch + 0.5f)
        assertEquals(listOf(0 to -1), out)

        out.clear()
        assertTrue(ev(ACTION_DOWN, 500f, 300f))
        assertTrue(ev(ACTION_MOVE, 500f, 228f))
        assertTrue(ev(ACTION_MOVE, 500f, 372f))
        assertTrue(ev(ACTION_UP, 500f, 372f))
        assertEquals(listOf(0 to 1), out)
    }
}
