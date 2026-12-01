package app.airhand.android.ui.session

import org.junit.Assert.assertEquals
import org.junit.Test

class RefreshPolicyTest {
    private fun m(id: Int, hz: Float, w: Int = 2800, h: Int = 1840) = RefreshMode(id, w, h, hz)

    @Test fun uses120InsteadOf144ForEvenCadence() {
        assertEquals(2, RefreshPolicy.choose(listOf(m(1, 60f), m(2, 120f), m(3, 144f)), m(1, 60f), 120).id)
    }
    @Test fun accepts144When120IsUnavailable() {
        assertEquals(3, RefreshPolicy.choose(listOf(m(1, 60f), m(3, 144f)), m(1, 60f), 120).id)
    }
    @Test fun neverChangesResolutionToObtainHighRefresh() {
        assertEquals(1, RefreshPolicy.choose(listOf(m(1, 60f), m(2, 120f, 1920, 1080)), m(1, 60f), 120).id)
    }
    @Test fun usesHighestAvailableWhenRequestedRateIsUnsupported() {
        assertEquals(2, RefreshPolicy.choose(listOf(m(1, 60f), m(2, 90f)), m(1, 60f), 120).id)
    }
    @Test fun returnsTo60For30fps() {
        assertEquals(1, RefreshPolicy.choose(listOf(m(1, 60f), m(2, 120f)), m(2, 120f), 30).id)
    }
    @Test fun acceptsFractionalRefresh() {
        assertEquals(2, RefreshPolicy.choose(listOf(m(1, 59.94f), m(2, 119.88f)), m(1, 59.94f), 120).id)
    }
}
