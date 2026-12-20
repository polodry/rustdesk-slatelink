package dev.slatelink.s9

import android.os.SystemClock
import android.view.InputDevice
import android.view.KeyEvent
import android.view.MotionEvent
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import kotlin.math.abs
import kotlin.math.roundToInt

/** roundToInt() throws on NaN (a misbehaving device can report one): use 0 instead. */
private fun Float.roundOrZero(): Int = if (isNaN()) 0 else roundToInt()

/**
 * Forwards finger touch, keyboard and mouse/touchpad input to the laptop using the same
 * 24-byte framing as the S-Pen packets ('S' + type, sequence, CRC16):
 *   'T' touch (one packet per finger, FRAME_END on the last), 'K' key (Linux KEY_* code),
 *   'M' mouse (relative motion, buttons, hi-res wheel).
 */
class InputForwarder(
    private val sink: (ByteArray) -> Unit,
) {
    /** Wi-Fi/UDP: state changes (key/button/touch up-down) are sent twice; host drops dupes. */
    @Volatile var redundantStateChanges = false

    /**
     * true: fingers drive a virtual touchpad on the PC (pointer moves relatively; tap = click,
     * 2-finger tap = right click, 2-finger scroll, 3/4-finger gestures...). false: direct
     * touchscreen (touch where you point). Switching lifts any fingers still down.
     */
    var touchpadMode: Boolean = true
        set(value) {
            if (field != value) synchronized(lock) { cancelTouchesLocked(); field = value }
        }
    private val padFlag get() = if (touchpadMode) 8 else 0

    private val lock = Any()
    private val seq = IntArray(3) // touch, key, mouse

    // ------------------------------------------------------------------ framing
    private fun frame(type: Char, seqIndex: Int, fill: (ByteBuffer) -> Unit): ByteArray {
        val out = ByteArray(24)
        val bb = ByteBuffer.wrap(out).order(ByteOrder.LITTLE_ENDIAN)
        bb.put(0x53.toByte()).put(type.code.toByte()).put(1.toByte()) // 'S', type, version
        fill(bb) // writes [3] and the sequence at [4..8] plus payload
        bb.putInt(4, ++seq[seqIndex])
        val crc = crc16(out, 22)
        out[22] = (crc and 0xFF).toByte()
        out[23] = ((crc ushr 8) and 0xFF).toByte()
        return out
    }

    private fun send(packet: ByteArray, important: Boolean) {
        sink(packet)
        // Wi-Fi: send state changes twice more (4 ms and 8 ms later) as separate datagrams, so a
        // short loss burst can't drop a stroke/key/button edge. The PC drops duplicates by
        // sequence number.
        if (important && redundantStateChanges) {
            runCatching { keepalive.schedule({ sink(packet) }, 4, TimeUnit.MILLISECONDS) }
            runCatching { keepalive.schedule({ sink(packet) }, 8, TimeUnit.MILLISECONDS) }
        }
    }

    // ------------------------------------------------------------------ touch
    private val activeIds = HashMap<Int, Int>() // Android pointer id -> slot
    private var lastFrame: List<IntArray> = emptyList() // [slot, x, y, major]
    private var lastTouchSentMs = 0L

    private fun slotFor(pointerId: Int): Int? {
        activeIds[pointerId]?.let { return it }
        val used = activeIds.values.toSet()
        val free = (0 until 10).firstOrNull { it !in used } ?: return null
        activeIds[pointerId] = free
        return free
    }

    /** Handle a finger MotionEvent (stylus pointers must already be filtered out). */
    fun onTouch(ev: MotionEvent, viewW: Float, viewH: Float) {
        if (viewW <= 0f || viewH <= 0f) return
        synchronized(lock) {
            val action = ev.actionMasked
            // Android's official palm signal: ACTION_CANCEL, or a pointer-up flagged CANCELED.
            // Cancel (not release) so a palm never turns into a click on the PC.
            if (action == MotionEvent.ACTION_CANCEL ||
                (ev.flags and MotionEvent.FLAG_CANCELED) != 0 && action != MotionEvent.ACTION_MOVE
            ) {
                cancelTouchesLocked()
                return
            }
            val liftIndex = when (action) {
                MotionEvent.ACTION_UP -> 0
                MotionEvent.ACTION_POINTER_UP -> ev.actionIndex
                else -> -1
            }
            // Samples Android batched into this move (rare with unbuffered dispatch): send them
            // in order first, so fast swipes keep every point.
            if (action == MotionEvent.ACTION_MOVE && ev.historySize > 0) {
                for (h in 0 until ev.historySize) {
                    val past = ArrayList<IntArray>(ev.pointerCount)
                    for (i in 0 until ev.pointerCount) {
                        val slot = activeIds[ev.getPointerId(i)] ?: continue
                        val x = (ev.getHistoricalX(i, h) / viewW).coerceIn(0f, 1f)
                        val y = (ev.getHistoricalY(i, h) / viewH).coerceIn(0f, 1f)
                        val major = (ev.getHistoricalTouchMajor(i, h) / 4f).roundOrZero().coerceIn(1, 255)
                        past.add(intArrayOf(slot, (x * 65535f).roundOrZero(), (y * 65535f).roundOrZero(), major))
                    }
                    if (past.isNotEmpty()) emitFrameLocked(past, emptyList(), important = false)
                }
            }
            val frame = ArrayList<IntArray>(ev.pointerCount)
            val lifted = ArrayList<Int>()
            for (i in 0 until ev.pointerCount) {
                val id = ev.getPointerId(i)
                val slot = slotFor(id) ?: continue
                if (i == liftIndex) {
                    activeIds.remove(id)
                    lifted.add(slot)
                    continue
                }
                val x = (ev.getX(i) / viewW).coerceIn(0f, 1f)
                val y = (ev.getY(i) / viewH).coerceIn(0f, 1f)
                val major = (ev.getTouchMajor(i) / 4f).roundOrZero().coerceIn(1, 255)
                frame.add(intArrayOf(slot, (x * 65535f).roundOrZero(), (y * 65535f).roundOrZero(), major))
            }
            emitFrameLocked(frame, lifted, important = action != MotionEvent.ACTION_MOVE)
        }
    }

    private fun emitFrameLocked(frame: List<IntArray>, lifted: List<Int>, important: Boolean) {
        val total = frame.size + lifted.size
        var n = 0
        for (f in frame) {
            n++
            send(touchPacket(f[0], true, n == total, f[1], f[2], f[3]), important)
        }
        for (slot in lifted) {
            n++
            send(touchPacket(slot, false, n == total, 0, 0, 0), true)
        }
        lastFrame = frame
        lastTouchSentMs = SystemClock.uptimeMillis()
    }

    private fun touchPacket(slot: Int, contact: Boolean, end: Boolean, x: Int, y: Int, major: Int) =
        frame('T', 0) { bb ->
            var flags = 0
            if (contact) flags = flags or 1
            if (end) flags = flags or 2
            bb.put(3, (flags or padFlag).toByte())
            bb.putShort(8, x.toShort()).putShort(10, y.toShort())
            bb.put(12, slot.toByte()).put(13, major.toByte())
        }

    private fun cancelTouchesLocked() {
        activeIds.clear()
        lastFrame = emptyList()
        send(frame('T', 0) { bb -> bb.put(3, (4 or 2 or padFlag).toByte()) }, true) // CANCEL_ALL | FRAME_END
    }

    fun cancelTouches() = synchronized(lock) { cancelTouchesLocked() }

    // ------------------------------------------------------------------ keyboard
    private val heldKeys = HashSet<Int>()

    /** Returns true if the key was forwarded. */
    fun onKey(ev: KeyEvent): Boolean {
        val code = linuxKeyCode(ev)
        if (code <= 0) return false
        synchronized(lock) {
            when (ev.action) {
                KeyEvent.ACTION_DOWN -> {
                    // The laptop generates its own key repeat; only forward the first press.
                    if (ev.repeatCount > 0 || !heldKeys.add(code)) return true
                    sendKeyLocked(code, true)
                }
                KeyEvent.ACTION_UP -> {
                    heldKeys.remove(code)
                    sendKeyLocked(code, false)
                }
                else -> return false
            }
        }
        return true
    }

    private var lastKeySentMs = 0L

    private fun sendKeyLocked(code: Int, down: Boolean, important: Boolean = true) {
        lastKeySentMs = SystemClock.uptimeMillis()
        send(frame('K', 1) { bb ->
            bb.put(3, (if (down) 1 else 0).toByte())
            bb.putShort(8, code.toShort())
        }, important)
    }

    // Typed text and key taps run in order on one thread, paced: a paste from the on-screen
    // keyboard used to go out as thousands of frames at once, overflowing the send queue (it
    // drops the oldest: half the text vanished) and, on Wi-Fi, landing each redundant copy
    // after newer frames, where the PC discards it as out of order (a lost frame = a lost
    // letter). With a gap longer than the 4 ms redundancy delay, every copy arrives in order.
    private val typist = Executors.newSingleThreadExecutor { r ->
        Thread(r, "SlateLink-Typist").apply { isDaemon = true }
    }

    private fun keyStep(code: Int, down: Boolean) {
        synchronized(lock) { sendKeyLocked(code, down) }
        Thread.sleep(if (redundantStateChanges) 6 else 1)
    }

    private fun onTypist(block: () -> Unit) {
        runCatching { typist.execute { runCatching(block) } } // (rejected once closed)
    }

    /** Bumped to abandon text still being typed (a long paste at ~12 ms a letter). */
    @Volatile private var typingGen = 0

    /** Stop typing queued text now (Esc, the app losing focus). Taps already queued stay. */
    fun cancelTyping() {
        typingGen++
    }

    /** Type text from the on-screen keyboard (US layout on the laptop side). */
    fun typeText(text: CharSequence) {
        val gen = typingGen
        onTypist { typeNow(text, gen) }
    }

    private fun typeNow(text: CharSequence, gen: Int) {
        for (ch in KeyMaps.plainText(text)) {
            if (typingGen != gen) return
            val (code, shift) = KeyMaps.charToKey(ch) ?: continue
            if (shift) keyStep(KeyMaps.KEY_LEFTSHIFT, true)
            keyStep(code, true)
            keyStep(code, false)
            if (shift) keyStep(KeyMaps.KEY_LEFTSHIFT, false)
        }
    }

    fun tapKeyWithMods(code: Int, shift: Boolean, ctrl: Boolean, alt: Boolean) {
        val mods = buildList {
            if (ctrl) add(29)
            if (alt) add(56)
            if (shift && code != KeyMaps.KEY_LEFTSHIFT) add(KeyMaps.KEY_LEFTSHIFT)
        }
        tapCombo(mods, code)
    }

    /** Hold [mods] (Linux key codes), tap [code], release in reverse: e.g. Ctrl+Alt+F2. */
    fun tapCombo(mods: List<Int>, code: Int) {
        if (code == KEY_ESC && mods.isEmpty()) cancelTyping() // Esc stops a runaway paste
        onTypist { tapNow(mods, code) }
    }

    private fun tapNow(mods: List<Int>, code: Int) {
        val held = mods.distinct().filter { it != code }
        held.forEach { keyStep(it, true) }
        keyStep(code, true)
        keyStep(code, false)
        held.asReversed().forEach { keyStep(it, false) }
    }

    fun tapKey(code: Int) = tapCombo(emptyList(), code)

    fun releaseAllKeys() = synchronized(lock) {
        heldKeys.clear()
        send(frame('K', 1) { bb -> bb.put(3, 2.toByte()) }, true) // RELEASE_ALL
    }

    private fun linuxKeyCode(ev: KeyEvent): Int {
        val dev = ev.device
        // Physical keyboards report the Linux evdev code directly as the scan code: exact for
        // every key and independent of the tablet's layout.
        if (dev != null && !dev.isVirtual && ev.scanCode in 1..767) return ev.scanCode
        return KeyMaps.androidToLinux(ev.keyCode)
    }

    // ------------------------------------------------------------------ mouse / touchpad
    private var buttons = 0
    private var accX = 0f
    private var accY = 0f
    private var accWheelV = 0f
    private var accWheelH = 0f
    private var lastAbsX = Float.NaN
    private var lastAbsY = Float.NaN

    // Touchpad (keyboard cover) state, when pointer capture reports absolute finger positions.
    private var padLastX = 0f
    private var padLastY = 0f
    private var padMaxFingers = 0
    private var padFingers = 0
    private var padDownMs = 0L
    private var padMoved = 0f

    private fun mouseButtons(state: Int): Int {
        var b = 0
        if (state and (MotionEvent.BUTTON_PRIMARY or MotionEvent.BUTTON_STYLUS_PRIMARY) != 0) b = b or 1
        if (state and MotionEvent.BUTTON_SECONDARY != 0) b = b or 2
        if (state and MotionEvent.BUTTON_TERTIARY != 0) b = b or 4
        if (state and MotionEvent.BUTTON_BACK != 0) b = b or 8
        if (state and MotionEvent.BUTTON_FORWARD != 0) b = b or 16
        return b
    }

    private var lastMouseSentMs = 0L
    private var lastButtonChangeMs = 0L

    private fun flushMouseLocked(newButtons: Int, refresh: Boolean = false) {
        val dx = accX.toInt().coerceIn(-32767, 32767)
        val dy = accY.toInt().coerceIn(-32767, 32767)
        val wv = accWheelV.toInt().coerceIn(-32767, 32767)
        val wh = accWheelH.toInt().coerceIn(-32767, 32767)
        val buttonChange = newButtons != buttons
        if (dx == 0 && dy == 0 && wv == 0 && wh == 0 && !buttonChange && !refresh) return
        accX -= dx; accY -= dy; accWheelV -= wv; accWheelH -= wh
        val now = SystemClock.uptimeMillis()
        lastMouseSentMs = now
        if (buttonChange) lastButtonChangeMs = now
        buttons = newButtons
        send(frame('M', 2) { bb ->
            bb.put(3, newButtons.toByte())
            bb.putShort(8, dx.toShort()).putShort(10, dy.toShort())
            bb.putShort(12, wv.toShort()).putShort(14, wh.toShort())
        }, buttonChange)
    }

    /**
     * Mouse events. With pointer capture (SOURCE_MOUSE_RELATIVE) X/Y are raw deltas; without it
     * they're absolute positions and we derive deltas. Wheel uses hi-res units (120 = notch).
     */
    fun onMouse(ev: MotionEvent): Boolean {
        synchronized(lock) {
            if (ev.isFromSource(InputDevice.SOURCE_TOUCHPAD) &&
                !ev.isFromSource(InputDevice.SOURCE_MOUSE_RELATIVE)
            ) return onTouchpadLocked(ev)
            val relative = ev.isFromSource(InputDevice.SOURCE_MOUSE_RELATIVE)
            when (ev.actionMasked) {
                MotionEvent.ACTION_SCROLL -> {
                    accWheelV += ev.getAxisValue(MotionEvent.AXIS_VSCROLL) * 120f
                    accWheelH += ev.getAxisValue(MotionEvent.AXIS_HSCROLL) * 120f
                }
                MotionEvent.ACTION_HOVER_EXIT -> { lastAbsX = Float.NaN; lastAbsY = Float.NaN }
                else -> {
                    if (relative) {
                        for (h in 0 until ev.historySize) {
                            accX += ev.getHistoricalX(h); accY += ev.getHistoricalY(h)
                        }
                        accX += ev.x; accY += ev.y
                    } else {
                        val x = ev.getAxisValue(MotionEvent.AXIS_RELATIVE_X)
                        val y = ev.getAxisValue(MotionEvent.AXIS_RELATIVE_Y)
                        if (x != 0f || y != 0f) {
                            accX += x; accY += y
                        } else if (!lastAbsX.isNaN()) {
                            accX += ev.rawX - lastAbsX; accY += ev.rawY - lastAbsY
                        }
                        lastAbsX = ev.rawX; lastAbsY = ev.rawY
                    }
                }
            }
            var state = mouseButtons(ev.buttonState)
            // Some mice/injectors report presses on the touch stream without a button state:
            // treat that as the primary button (held while the stream is down).
            if (state == 0 && !relative) {
                when (ev.actionMasked) {
                    MotionEvent.ACTION_DOWN, MotionEvent.ACTION_MOVE -> state = 1
                }
            }
            flushMouseLocked(state)
        }
        return true
    }

    private fun onTouchpadLocked(ev: MotionEvent): Boolean {
        val now = SystemClock.uptimeMillis()
        val fingers = ev.pointerCount
        val cx = (0 until fingers).sumOf { ev.getX(it).toDouble() }.toFloat() / fingers
        val cy = (0 until fingers).sumOf { ev.getY(it).toDouble() }.toFloat() / fingers
        when (ev.actionMasked) {
            MotionEvent.ACTION_DOWN -> { padDownMs = now; padMoved = 0f; padMaxFingers = 1 }
            MotionEvent.ACTION_MOVE -> {
                if (fingers == padFingers) {
                    val dx = cx - padLastX
                    val dy = cy - padLastY
                    padMoved += abs(dx) + abs(dy)
                    if (fingers >= 2) { accWheelV += dy * 4f; accWheelH -= dx * 4f } // natural: content follows fingers
                    else { accX += dx * 1.4f; accY += dy * 1.4f }
                }
            }
            MotionEvent.ACTION_UP -> {
                // Tap to click (short, almost no movement); two-finger tap = right click.
                if (now - padDownMs < 180 && padMoved < 12f && ev.buttonState == 0) {
                    // Fingers lift one by one: by ACTION_UP only one is left, so count the most
                    // that were down during the tap.
                    val tapButton = if (padMaxFingers >= 2) 2 else 1
                    flushMouseLocked(buttons or tapButton)
                    flushMouseLocked(buttons and tapButton.inv())
                }
            }
        }
        padMaxFingers = maxOf(padMaxFingers, fingers)
        if (ev.actionMasked == MotionEvent.ACTION_POINTER_UP && fingers > 1) {
            // Continue from where the remaining fingers are, not the centroid that included the
            // lifted one (the cursor jumped by half the finger spacing).
            val gone = ev.actionIndex
            var sx = 0f; var sy = 0f
            for (i in 0 until fingers) if (i != gone) { sx += ev.getX(i); sy += ev.getY(i) }
            padFingers = fingers - 1
            padLastX = sx / padFingers; padLastY = sy / padFingers
        } else {
            padFingers = fingers
            padLastX = cx; padLastY = cy
        }
        flushMouseLocked(mouseButtons(ev.buttonState))
        return true
    }

    /** One left click (e.g. to raise the PC's lock-screen password prompt). */
    fun clickPrimary() = synchronized(lock) {
        flushMouseLocked(buttons or 1)
        flushMouseLocked(buttons and 1.inv())
    }

    fun releaseMouseButtons() = synchronized(lock) {
        lastAbsX = Float.NaN; lastAbsY = Float.NaN
        accX = 0f; accY = 0f; accWheelV = 0f; accWheelH = 0f
        if (buttons != 0) flushMouseLocked(0)
    }

    /** Everything up: called when the app loses focus / pauses. */
    fun releaseAll() {
        cancelTyping()
        cancelTouches()
        releaseAllKeys()
        releaseMouseButtons()
    }

    // ------------------------------------------------------------------ touch keepalive
    private val keepalive = Executors.newSingleThreadScheduledExecutor { r ->
        Thread(r, "SlateLink-TouchKeepalive").apply { isDaemon = true }
    }.also { ex ->
        ex.scheduleAtFixedRate({
            synchronized(lock) {
                // A finger held still produces no events; refresh it so the host watchdog
                // (600 ms) doesn't lift it during long-press / drag-and-hold.
                val now = SystemClock.uptimeMillis()
                if (lastFrame.isNotEmpty() && now - lastTouchSentMs >= 140) {
                    emitFrameLocked(lastFrame, emptyList(), important = false)
                }
                // Held keys: re-send DOWN, so a key-up lost on Wi-Fi heals (the PC releases a key
                // that stops being refreshed) and a lost key-down is recovered.
                if (heldKeys.isNotEmpty() && now - lastKeySentMs >= 140) {
                    for (code in heldKeys) sendKeyLocked(code, true, important = false)
                }
                // Mouse buttons: the packet carries the whole button state, so re-sending it
                // heals a lost press or release (while held, and briefly after a change).
                if ((buttons != 0 || now - lastButtonChangeMs < 600) && now - lastMouseSentMs >= 140) {
                    flushMouseLocked(buttons, refresh = true)
                }
            }
        }, 150, 150, TimeUnit.MILLISECONDS)
    }

    fun close() {
        keepalive.shutdownNow()
        typist.shutdownNow()
    }

    private fun crc16(bytes: ByteArray, length: Int): Int {
        var crc = 0xFFFF
        for (i in 0 until length) {
            crc = crc xor ((bytes[i].toInt() and 0xFF) shl 8)
            repeat(8) {
                crc = if ((crc and 0x8000) != 0) ((crc shl 1) xor 0x1021) and 0xFFFF
                else (crc shl 1) and 0xFFFF
            }
        }
        return crc
    }
}

/** Linux evdev code of Esc. */
private const val KEY_ESC = 1
