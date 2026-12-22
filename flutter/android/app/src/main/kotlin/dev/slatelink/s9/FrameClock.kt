package dev.slatelink.s9

internal class FrameClock {
    private var framePtsUs = 0L
    private var prevFrameTs = -1L

    /**
     * Presentation time from the real RTP 90 kHz timestamp instead of assuming 120 fps. Real
     * cadence keeps decoder latency/statistics and frame ordering accurate at 60, 90 or 120 Hz.
     */
    fun nextFramePtsUs(ts: Int): Long {
        val current = ts.toLong() and 0xFFFF_FFFFL
        val prev = prevFrameTs
        if (prev >= 0) {
            val delta = (current - prev) and 0xFFFF_FFFFL
            framePtsUs += when {
                // Normal frame spacing is 750..3000 ticks (8.3..33 ms); tolerate up to 5 s.
                delta in 1..450_000L -> (delta * 1000L + 45L) / 90L
                else -> 16_667L // duplicate timestamp / stream jump: keep PTS strictly advancing
            }
        }
        prevFrameTs = current
        return framePtsUs
    }
}
