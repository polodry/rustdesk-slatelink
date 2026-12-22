package dev.slatelink.s9

internal class InputFilter {
    private var lastPenEdge = -1
    private var lastTouchActive = 0
    private var pendingTouch = false
    private var lastMouseButtons = 0

    /**
     * Decide whether a queued frame is worth sending now, and remember state changes that were
     * actually sent. Stale motion is dropped after a link stall instead of replaying old motion
     * (the host would otherwise receive 3 s of cursor/pen movement at once); state edges and key
     * events are never dropped.
     */
    fun keepFrame(frame: ByteArray, stale: Boolean): Boolean {
        if (frame.size < 24) return false
        when (frame[1].toInt().toChar()) {
            'K' -> return true
            'L' -> {
                val edge = frame[2].toInt() and 0x1F // range/tip/barrel/eraser state
                if (stale && edge == lastPenEdge) return false
                lastPenEdge = edge
                return true
            }
            'T' -> {
                val flags = frame[3].toInt() and 0xFF
                val slot = frame[12].toInt() and 0xFF
                if ((flags and 4) != 0) { // CANCEL_ALL
                    lastTouchActive = 0
                    pendingTouch = false
                    return true
                }
                if (slot !in 0..9) return !stale
                val bit = 1 shl slot
                val contact = (flags and 1) != 0
                val was = (lastTouchActive and bit) != 0
                val changed = contact != was
                val end = (flags and 2) != 0
                if (stale && !changed && !(end && pendingTouch)) return false
                pendingTouch = !end
                lastTouchActive = if (contact) lastTouchActive or bit else lastTouchActive and bit.inv()
                return true
            }
            'M' -> {
                val buttons = frame[3].toInt() and 0xFF
                val changed = buttons != lastMouseButtons
                val zeroMotion = (8..15).all { frame[it].toInt() == 0 }
                val refresh = buttons != 0 && zeroMotion
                if (stale && !changed && !refresh) return false
                lastMouseButtons = buttons
                return true
            }
            else -> return true // gamepad state is absolute and low-rate
        }
    }
}
