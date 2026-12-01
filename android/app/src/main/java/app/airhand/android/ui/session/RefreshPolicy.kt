package app.airhand.android.ui.session

/** Only choose modes at the current physical resolution; never resize the tablet UI. */
internal data class RefreshMode(val id: Int, val width: Int, val height: Int, val hz: Float)

internal object RefreshPolicy {
    fun choose(modes: List<RefreshMode>, current: RefreshMode, fps: Int): RefreshMode {
        val sameSize = modes.filter { it.width == current.width && it.height == current.height && it.hz > 0f }
        val fastEnough = sameSize.filter { it.hz + 0.5f >= fps }
        // Prefer exact cadence (120 Hz for 120 fps, 60 Hz for 30 fps) over 144 Hz.
        val multiples = fastEnough.filter {
            val ratio = it.hz / fps.coerceAtLeast(1)
            kotlin.math.abs(ratio - kotlin.math.round(ratio)) < 0.02f
        }
        return (multiples.ifEmpty { fastEnough }).minByOrNull { it.hz }
            ?: sameSize.maxByOrNull { it.hz } ?: current
    }
}
