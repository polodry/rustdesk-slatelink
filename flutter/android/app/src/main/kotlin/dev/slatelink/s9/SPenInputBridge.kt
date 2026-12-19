package dev.slatelink.s9

import android.os.SystemClock
import android.util.Log
import android.view.MotionEvent
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.concurrent.Executors
import java.util.concurrent.ScheduledFuture
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import kotlin.math.PI
import kotlin.math.atan2
import kotlin.math.cos
import kotlin.math.roundToInt
import kotlin.math.sin

/**
 * Extracts full-fidelity Samsung Galaxy Tab S9 Wacom EMR S-Pen samples
 * (including 240Hz batched historical events) and encodes them into the
 * exact 24-byte little-endian SlateLink wire format.
 */
class SPenInputBridge(
    @Volatile var palmRejection: Boolean = true,
    private val hoverCutoffMm: Float = 14.0f,
    private val onEncodedPacket: (ByteArray) -> Unit
) {
    private val lock = Any()
    private var sequence: Int = 0
    private val packetBuf = ByteArray(24)
    private val bb = ByteBuffer.wrap(packetBuf).order(ByteOrder.LITTLE_ENDIAN)

    private var lastSample: Sample? = null
    private var lastSentUptimeMs: Long = 0L
    private var lastRealEventUptimeMs: Long = 0L
    /** Last time any real stylus event arrived (for finger palm rejection). */
    @Volatile var lastPenEventUptimeMs: Long = 0L
        private set

    /** True while the S-Pen is hovering or touching. */
    fun isPenNear(): Boolean = synchronized(lock) { lastSample?.inRange == true }
    // ACTION_BUTTON_PRESS / ACTION_BUTTON_RELEASE are emitted while the S-Pen is hovering as
    // well as while it is touching the display.  They must never be treated as a new tip-down
    // event: doing so leaves a virtual BTN_TOUCH down on Linux and Electron canvases (notably
    // Excalidraw) retain pointer capture, so later mouse clicks appear to stop working.
    private var tipDown: Boolean = false
    private val loggedFirstSample = AtomicBoolean(false)

    private val keepaliveExecutor = Executors.newSingleThreadScheduledExecutor { r ->
        Thread(r, "SlateLink-SPenKeepalive").apply { isDaemon = true }
    }
    private val keepaliveTask: ScheduledFuture<*> = keepaliveExecutor.scheduleAtFixedRate(
        { maybeSendKeepalive() },
        150L,
        150L,
        TimeUnit.MILLISECONDS
    )

    private data class Sample(
        val xNorm: Float,
        val yNorm: Float,
        val pressure: Float,
        val tiltRad: Float,
        val orientRad: Float,
        val distance: Float,
        val buttonState: Int,
        val timestampUs: Int,
        val inRange: Boolean,
        val tipContact: Boolean,
        val eraser: Boolean,
        val hoverOnly: Boolean
    )

    fun handleMotionEvent(event: MotionEvent, viewWidth: Float, viewHeight: Float): Boolean {
        if (viewWidth <= 0f || viewHeight <= 0f) return false

        var pointerIndex = findStylusPointerIndex(event)
        var isTouchFallback = false
        if (pointerIndex < 0) {
            if (palmRejection) {
                return true // swallow palm/finger touches when palm rejection is enabled
            }
            if (event.pointerCount <= 0) return false
            pointerIndex = 0
            isTouchFallback = true
        }

        val toolType = event.getToolType(pointerIndex)
        val isEraser = !isTouchFallback && toolType == MotionEvent.TOOL_TYPE_ERASER
        val action = event.actionMasked

        val isPointerUp = action == MotionEvent.ACTION_UP ||
            action == MotionEvent.ACTION_CANCEL ||
            (action == MotionEvent.ACTION_POINTER_UP && event.actionIndex == pointerIndex)
        val isHover = !isTouchFallback && (
            action == MotionEvent.ACTION_HOVER_ENTER ||
                action == MotionEvent.ACTION_HOVER_MOVE ||
                action == MotionEvent.ACTION_HOVER_EXIT
            )
        val inRange = if (isTouchFallback) {
            !isPointerUp
        } else {
            action != MotionEvent.ACTION_HOVER_EXIT && action != MotionEvent.ACTION_CANCEL
        }
        val isPointerDown = action == MotionEvent.ACTION_DOWN ||
            (action == MotionEvent.ACTION_POINTER_DOWN && event.actionIndex == pointerIndex)

        synchronized(lock) {
            // Keep contact as explicit state. In particular, do not infer contact from an
            // action that merely changes the barrel-button state. Android reports those actions
            // even when the pen is in hover range, and the old `!isHover && !isPointerUp` rule
            // turned each one into a stuck stylus press on the desktop. This lives under the
            // same lock as the keepalive/release paths so they cannot race it.
            when {
                isPointerUp || isHover -> tipDown = false
                isPointerDown -> tipDown = true
                action == MotionEvent.ACTION_MOVE && !tipDown && event.getPressure(pointerIndex) > 0f -> {
                    // Be resilient if the app starts receiving an in-progress stroke after an
                    // Activity/surface transition and misses its ACTION_DOWN.
                    tipDown = true
                }
            }
            val tipContact = tipDown
            lastRealEventUptimeMs = SystemClock.uptimeMillis()
            if (!isTouchFallback) lastPenEventUptimeMs = lastRealEventUptimeMs
            for (h in 0 until event.historySize) {
                val rawPressure = if (isTouchFallback) {
                    if (tipContact) 0.5f else 0f
                } else if (tipContact) {
                    event.getHistoricalPressure(pointerIndex, h)
                } else {
                    0f
                }
                emitSampleLocked(
                    Sample(
                        xNorm = sanitizeUnit(event.getHistoricalX(pointerIndex, h) / viewWidth),
                        yNorm = sanitizeUnit(event.getHistoricalY(pointerIndex, h) / viewHeight),
                        pressure = sanitizeUnit(rawPressure),
                        tiltRad = if (isTouchFallback) 0f else finiteOrZero(event.getHistoricalAxisValue(MotionEvent.AXIS_TILT, pointerIndex, h)),
                        orientRad = if (isTouchFallback) 0f else finiteOrZero(event.getHistoricalOrientation(pointerIndex, h)),
                        distance = if (isTouchFallback) 0f else finiteOrZero(event.getHistoricalAxisValue(MotionEvent.AXIS_DISTANCE, pointerIndex, h)),
                        buttonState = if (isTouchFallback) 0 else event.buttonState,
                        timestampUs = ((event.getHistoricalEventTime(h) * 1000L) and 0xFFFF_FFFFL).toInt(),
                        inRange = inRange,
                        tipContact = tipContact,
                        eraser = isEraser,
                        hoverOnly = isHover
                    )
                )
            }

            val rawPressure = if (isTouchFallback) {
                if (tipContact) 0.5f else 0f
            } else if (tipContact) {
                event.getPressure(pointerIndex)
            } else {
                0f
            }
            emitSampleLocked(
                Sample(
                    xNorm = sanitizeUnit(event.getX(pointerIndex) / viewWidth),
                    yNorm = sanitizeUnit(event.getY(pointerIndex) / viewHeight),
                    pressure = sanitizeUnit(rawPressure),
                    tiltRad = if (isTouchFallback) 0f else finiteOrZero(event.getAxisValue(MotionEvent.AXIS_TILT, pointerIndex)),
                    orientRad = if (isTouchFallback) 0f else finiteOrZero(event.getOrientation(pointerIndex)),
                    distance = if (isTouchFallback) 0f else finiteOrZero(event.getAxisValue(MotionEvent.AXIS_DISTANCE, pointerIndex)),
                    buttonState = if (isTouchFallback) 0 else event.buttonState,
                    timestampUs = ((event.eventTime * 1000L) and 0xFFFF_FFFFL).toInt(),
                    inRange = inRange,
                    tipContact = tipContact,
                    eraser = isEraser,
                    hoverOnly = isHover
                )
            )
        }
        return true
    }

    fun close() {
        releasePen()
        keepaliveTask.cancel(false)
        keepaliveExecutor.shutdownNow()
    }

    /**
     * Explicitly leave stylus proximity. Call this whenever the streaming activity loses focus
     * or is stopped; relying only on Android's eventual HOVER_EXIT leaves the remote desktop
     * with a stale pen device when the app is backgrounded mid-stroke.
     */
    fun releasePen() {
        synchronized(lock) {
            tipDown = false
            val sample = lastSample ?: return
            val now = SystemClock.uptimeMillis()
            emitSampleLocked(
                sample.copy(
                    inRange = false,
                    tipContact = false,
                    hoverOnly = false,
                    buttonState = 0,
                    pressure = 0f,
                    timestampUs = ((now * 1000L) and 0xFFFF_FFFFL).toInt()
                )
            )
        }
    }

    private fun findStylusPointerIndex(event: MotionEvent): Int {
        for (i in 0 until event.pointerCount) {
            val type = event.getToolType(i)
            if (type == MotionEvent.TOOL_TYPE_STYLUS || type == MotionEvent.TOOL_TYPE_ERASER) {
                return i
            }
        }
        return -1
    }

    private fun maybeSendKeepalive() {
        synchronized(lock) {
            val sample = lastSample ?: return
            if (!sample.inRange) return
            val now = SystemClock.uptimeMillis()
            if (!sample.tipContact && now - lastRealEventUptimeMs >= HOVER_IDLE_PROX_OUT_MS) {
                // Hovering with no real motion for a while (pen set down beside the tablet, or a
                // missed HOVER_EXIT): leave proximity explicitly so the desktop never keeps the
                // pen as the "active" pointer and mouse clicks keep working.
                emitSampleLocked(
                    sample.copy(
                        inRange = false,
                        tipContact = false,
                        hoverOnly = false,
                        buttonState = 0,
                        pressure = 0f,
                        timestampUs = ((now * 1000L) and 0xFFFF_FFFFL).toInt()
                    )
                )
                return
            }
            if (now - lastSentUptimeMs >= 140L) {
                val refreshed = sample.copy(
                    timestampUs = ((now * 1000L) and 0xFFFF_FFFFL).toInt()
                )
                emitSampleLocked(refreshed)
            }
        }
    }

    private companion object {
        const val HOVER_IDLE_PROX_OUT_MS = 1_500L
    }

    /** Wi-Fi: send pen state changes (tip down/up, buttons, eraser, in/out of range) twice more,
     *  4 ms and 8 ms later in separate datagrams, so a short loss burst can't drop a stroke edge. */
    @Volatile var redundantEdges = false
    private var lastEdgeState = -1

    private fun edgeState(s: Sample): Int =
        (if (s.tipContact) 1 else 0) or (if (s.inRange) 2 else 0) or (if (s.eraser) 4 else 0) or (s.buttonState shl 3)

    private fun emitSampleLocked(sample: Sample) {
        lastSample = if (sample.inRange) sample else null
        lastSentUptimeMs = SystemClock.uptimeMillis()

        val clampedTilt = sample.tiltRad.coerceIn(0f, (PI / 2.0 - 0.001).toFloat())
        val sinT = sin(clampedTilt.toDouble())
        val cosT = cos(clampedTilt.toDouble())
        val dx = sin(sample.orientRad.toDouble()) * sinT
        val dy = -cos(sample.orientRad.toDouble()) * sinT
        val tiltX = (atan2(dx, cosT) * 180.0 / PI).roundToInt().coerceIn(-90, 90)
        val tiltY = (atan2(dy, cosT) * 180.0 / PI).roundToInt().coerceIn(-90, 90)

        var flags = (1 shl 6) // protocol version 1
        if (sample.inRange) flags = flags or (1 shl 0)
        if (sample.tipContact) flags = flags or (1 shl 1)
        if ((sample.buttonState and MotionEvent.BUTTON_STYLUS_PRIMARY) != 0) flags = flags or (1 shl 2)
        if ((sample.buttonState and MotionEvent.BUTTON_STYLUS_SECONDARY) != 0) flags = flags or (1 shl 3)
        if (sample.eraser) flags = flags or (1 shl 4)
        if (sample.hoverOnly) flags = flags or (1 shl 5)

        val distByte = if (sample.tipContact) {
            0
        } else {
            ((sample.distance / hoverCutoffMm) * 255f).roundToInt().coerceIn(0, 255)
        }
        val twistDeg = (((sample.orientRad * 180.0 / PI) % 360.0 + 360.0) % 360.0)
            .roundToInt()
            .coerceIn(0, 359)

        bb.clear()
        bb.put(0x53.toByte()) // 'S'
        bb.put(0x4C.toByte()) // 'L'
        bb.put(flags.toByte())
        bb.put(distByte.toByte())
        bb.putInt(++sequence)
        bb.putInt(sample.timestampUs)
        bb.putShort((sample.xNorm * 65535f).roundToInt().coerceIn(0, 65535).toShort())
        bb.putShort((sample.yNorm * 65535f).roundToInt().coerceIn(0, 65535).toShort())
        bb.putShort((sample.pressure * 4095f).roundToInt().coerceIn(0, 4095).toShort())
        bb.put(tiltX.toByte())
        bb.put(tiltY.toByte())
        bb.putShort(twistDeg.toShort())

        val crc = crc16Ccitt(packetBuf, 22)
        bb.putShort(crc.toShort())

        if (loggedFirstSample.compareAndSet(false, true)) {
            Log.i(
                "SlateLinkPen",
                "First pen packet seq=$sequence x=${sample.xNorm} y=${sample.yNorm} p=${sample.pressure} tip=${sample.tipContact}"
            )
        }
        val pkt = packetBuf.copyOf()
        onEncodedPacket(pkt)
        val edge = edgeState(sample)
        if (edge != lastEdgeState) {
            lastEdgeState = edge
            if (redundantEdges) {
                runCatching { keepaliveExecutor.schedule({ onEncodedPacket(pkt) }, 4, TimeUnit.MILLISECONDS) }
                runCatching { keepaliveExecutor.schedule({ onEncodedPacket(pkt) }, 8, TimeUnit.MILLISECONDS) }
            }
        }
    }

    private fun finiteOrZero(v: Float): Float = if (v.isFinite()) v else 0f

    private fun sanitizeUnit(v: Float): Float = if (v.isFinite()) v.coerceIn(0f, 1f) else 0f

    private fun crc16Ccitt(bytes: ByteArray, length: Int): Int {
        var crc = 0xFFFF
        for (i in 0 until length) {
            crc = crc xor ((bytes[i].toInt() and 0xFF) shl 8)
            repeat(8) {
                crc = if ((crc and 0x8000) != 0) {
                    ((crc shl 1) xor 0x1021) and 0xFFFF
                } else {
                    (crc shl 1) and 0xFFFF
                }
            }
        }
        return crc
    }
}
