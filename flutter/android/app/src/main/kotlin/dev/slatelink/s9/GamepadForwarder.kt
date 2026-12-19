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
import kotlin.math.max
import kotlin.math.roundToInt

/** roundToInt() throws on NaN (a misbehaving device can report one): use 0 instead. */
private fun Float.roundOrZero(): Int = if (isNaN()) 0 else roundToInt()

/**
 * Forwards game controllers (Bluetooth / USB) connected to the tablet. The PC side shows each
 * one as a virtual Xbox Series X|S controller.
 *
 * Every packet ('S','G') carries the controller's *complete* state (buttons, both sticks, both
 * triggers), sent the moment anything changes, on the same input link as pen / touch. Absolute
 * state means a lost Wi-Fi datagram is simply healed by the next one: nothing can get stuck.
 * While anything is held or tilted the state is re-sent every 100 ms, so the PC can centre the
 * controller if the link stalls (and a released button is repeated for 400 ms after the change).
 *
 * Layout: [3] pad index | 0x10 disconnect, [4..8] seq, [8..12] buttons, [12..20] LX LY RX RY
 * (i16, up/left negative), [20] LT, [21] RT (0..255), [22..24] CRC16. See protocol.rs.
 */
class GamepadForwarder(private val sink: (ByteArray) -> Unit) {
    /** Wi-Fi/UDP: button changes are sent twice; the host drops the duplicate. */
    @Volatile var redundantStateChanges = false

    private class Pad(val index: Int) {
        var keyButtons = 0 // from key events (derived from heldCodes)
        /** Controller keys held right now. Two codes can share a button (Select/Back,
         *  Start/Menu): the button stays down until both are up. */
        val heldCodes = HashSet<Int>()
        var hatButtons = 0 // d-pad reported as a hat axis
        var lx = 0; var ly = 0; var rx = 0; var ry = 0
        var analogLt = 0; var analogRt = 0
        var digitalLt = false; var digitalRt = false
        var lastChangeMs = 0L
        /** Right stick axes for this device (Z/RZ on most, RX/RY on some). */
        var rightAxes: Pair<Int, Int>? = null

        val buttons get() = keyButtons or hatButtons
        val lt get() = if (digitalLt) 255 else analogLt // digital-only triggers
        val rt get() = if (digitalRt) 255 else analogRt
        val neutral get() = buttons == 0 && lx == 0 && ly == 0 && rx == 0 && ry == 0 && lt == 0 && rt == 0
    }

    private val lock = Any()
    private val pads = HashMap<Int, Pad>() // Android device id -> pad
    private var seq = 0

    val connectedCount: Int get() = synchronized(lock) { pads.size }

    // ------------------------------------------------------------------ classification

    private fun isGamepadSource(source: Int) =
        (source and InputDevice.SOURCE_GAMEPAD) == InputDevice.SOURCE_GAMEPAD ||
            (source and InputDevice.SOURCE_JOYSTICK) == InputDevice.SOURCE_JOYSTICK

    private fun padFor(deviceId: Int): Pad? {
        pads[deviceId]?.let { return it }
        val used = pads.values.map { it.index }.toSet()
        val free = (0 until MAX_PADS).firstOrNull { it !in used } ?: return null
        return Pad(free).also { pads[deviceId] = it }
    }

    // ------------------------------------------------------------------ buttons

    /** Returns true if the event came from a controller and was forwarded (consumed). */
    fun onKey(ev: KeyEvent): Boolean {
        // D-pad / Back / Menu codes also come from keyboards: take those only from a controller
        // (some keyboards advertise gamepad sources too, so also require "not a real keyboard").
        if (!KeyEvent.isGamepadButton(ev.keyCode) &&
            (!isGamepadSource(ev.source) || ev.device?.keyboardType == InputDevice.KEYBOARD_TYPE_ALPHABETIC)
        ) return false
        val bit = BUTTON_MAP[ev.keyCode]
        if (bit == null && ev.keyCode != KeyEvent.KEYCODE_BUTTON_L2 && ev.keyCode != KeyEvent.KEYCODE_BUTTON_R2) {
            return isGamepadSource(ev.source) // unmapped controller key: swallow, don't act on it
        }
        val down = when (ev.action) {
            KeyEvent.ACTION_DOWN -> true
            KeyEvent.ACTION_UP -> false
            else -> return true
        }
        if (down && ev.repeatCount > 0) return true
        val isTriggerKey = ev.keyCode == KeyEvent.KEYCODE_BUTTON_L2 || ev.keyCode == KeyEvent.KEYCODE_BUTTON_R2
        // Analog triggers also send an L2/R2 key at some threshold: keep the analog value only
        // (the key would snap a half-pressed trigger to full). Digital-only triggers use the key.
        if (isTriggerKey && hasAnalogTriggers(ev.device)) return true
        synchronized(lock) {
            val pad = padFor(ev.deviceId) ?: return true
            when (ev.keyCode) {
                KeyEvent.KEYCODE_BUTTON_L2 -> pad.digitalLt = down
                KeyEvent.KEYCODE_BUTTON_R2 -> pad.digitalRt = down
                else -> {
                    if (down) pad.heldCodes.add(ev.keyCode) else pad.heldCodes.remove(ev.keyCode)
                    pad.keyButtons = pad.heldCodes.fold(0) { acc, c -> acc or (BUTTON_MAP[c] ?: 0) }
                }
            }
            sendLocked(pad, important = true)
        }
        return true
    }

    private fun hasAnalogTriggers(dev: InputDevice?): Boolean = dev != null && listOf(
        MotionEvent.AXIS_LTRIGGER, MotionEvent.AXIS_RTRIGGER, MotionEvent.AXIS_BRAKE, MotionEvent.AXIS_GAS,
    ).any { dev.getMotionRange(it) != null }

    // ------------------------------------------------------------------ sticks / triggers / hat

    private fun centered(ev: MotionEvent, axis: Int): Float {
        val v = ev.getAxisValue(axis)
        // Android's recommended dead zone: the device's own "flat" (rest noise) range.
        val flat = ev.device?.getMotionRange(axis, ev.source)?.flat ?: 0f
        return if (abs(v) > flat) v else 0f
    }

    private fun stick(v: Float) = (v * 32767f).roundOrZero().coerceIn(-32768, 32767)
    private fun trigger(v: Float) = (v * 255f).roundOrZero().coerceIn(0, 255)

    private fun rightAxesFor(ev: MotionEvent): Pair<Int, Int> {
        val dev = ev.device
        fun has(axis: Int) = dev?.getMotionRange(axis, ev.source) != null
        val zIsStick = has(MotionEvent.AXIS_Z) &&
            (!has(MotionEvent.AXIS_RX) || (dev?.getMotionRange(MotionEvent.AXIS_Z, ev.source)?.min ?: -1f) < -0.5f)
        return if (zIsStick) MotionEvent.AXIS_Z to MotionEvent.AXIS_RZ
        else MotionEvent.AXIS_RX to MotionEvent.AXIS_RY
    }

    /** Joystick motion (sticks, analog triggers, hat d-pad). Returns true if consumed. */
    fun onMotion(ev: MotionEvent): Boolean {
        if ((ev.source and InputDevice.SOURCE_JOYSTICK) != InputDevice.SOURCE_JOYSTICK ||
            ev.actionMasked != MotionEvent.ACTION_MOVE
        ) return false
        synchronized(lock) {
            val pad = padFor(ev.deviceId) ?: return true
            val (rxAxis, ryAxis) = pad.rightAxes ?: rightAxesFor(ev).also { pad.rightAxes = it }
            val lx = stick(centered(ev, MotionEvent.AXIS_X))
            val ly = stick(centered(ev, MotionEvent.AXIS_Y))
            val rx = stick(centered(ev, rxAxis))
            val ry = stick(centered(ev, ryAxis))
            val analogLt = trigger(max(ev.getAxisValue(MotionEvent.AXIS_LTRIGGER), ev.getAxisValue(MotionEvent.AXIS_BRAKE)))
            val analogRt = trigger(max(ev.getAxisValue(MotionEvent.AXIS_RTRIGGER), ev.getAxisValue(MotionEvent.AXIS_GAS)))
            val hx = ev.getAxisValue(MotionEvent.AXIS_HAT_X)
            val hy = ev.getAxisValue(MotionEvent.AXIS_HAT_Y)
            var hat = 0
            if (hx < -0.5f) hat = hat or DPAD_LEFT
            if (hx > 0.5f) hat = hat or DPAD_RIGHT
            if (hy < -0.5f) hat = hat or DPAD_UP
            if (hy > 0.5f) hat = hat or DPAD_DOWN
            val hatChanged = hat != pad.hatButtons
            val axisChanged = lx != pad.lx || ly != pad.ly || rx != pad.rx || ry != pad.ry ||
                analogLt != pad.analogLt || analogRt != pad.analogRt
            if (!hatChanged && !axisChanged) return true
            pad.lx = lx; pad.ly = ly; pad.rx = rx; pad.ry = ry
            pad.analogLt = analogLt; pad.analogRt = analogRt
            pad.hatButtons = hat
            sendLocked(pad, important = hatChanged)
        }
        return true
    }

    // ------------------------------------------------------------------ lifecycle

    /** Controller unplugged / switched off: remove it on the PC too. */
    fun onDeviceRemoved(deviceId: Int) = synchronized(lock) {
        val pad = pads.remove(deviceId) ?: return@synchronized
        val pkt = packet(pad, disconnect = true)
        sink(pkt)
        sendAgainSoon(pkt)
    }

    /** App lost focus: centre everything (the controllers stay connected on the PC). */
    fun releaseAll() = synchronized(lock) {
        for (pad in pads.values) {
            if (pad.neutral) continue
            pad.keyButtons = 0; pad.hatButtons = 0; pad.heldCodes.clear()
            pad.lx = 0; pad.ly = 0; pad.rx = 0; pad.ry = 0
            pad.analogLt = 0; pad.analogRt = 0; pad.digitalLt = false; pad.digitalRt = false
            sendLocked(pad, important = true)
        }
    }

    // ------------------------------------------------------------------ wire

    private fun sendLocked(pad: Pad, important: Boolean) {
        pad.lastChangeMs = SystemClock.uptimeMillis()
        val pkt = packet(pad, disconnect = false)
        sink(pkt)
        if (important && redundantStateChanges) sendAgainSoon(pkt)
    }

    /** Wi-Fi safety copies, as separate datagrams 4 ms and 8 ms later (sent right away, copies
     *  were batched into one datagram and lost together). The PC drops duplicates by sequence. */
    private fun sendAgainSoon(pkt: ByteArray) {
        runCatching { keepalive.schedule({ sink(pkt) }, 4, TimeUnit.MILLISECONDS) }
        runCatching { keepalive.schedule({ sink(pkt) }, 8, TimeUnit.MILLISECONDS) }
    }

    private fun packet(pad: Pad, disconnect: Boolean): ByteArray {
        val out = ByteArray(24)
        val bb = ByteBuffer.wrap(out).order(ByteOrder.LITTLE_ENDIAN)
        bb.put(0, 0x53).put(1, 'G'.code.toByte()).put(2, 1)
        bb.put(3, (pad.index or if (disconnect) 0x10 else 0).toByte())
        bb.putInt(4, ++seq)
        if (!disconnect) {
            bb.putInt(8, pad.buttons)
            bb.putShort(12, pad.lx.toShort()).putShort(14, pad.ly.toShort())
            bb.putShort(16, pad.rx.toShort()).putShort(18, pad.ry.toShort())
            bb.put(20, pad.lt.toByte()).put(21, pad.rt.toByte())
        }
        val crc = crc16(out, 22)
        out[22] = (crc and 0xFF).toByte()
        out[23] = ((crc ushr 8) and 0xFF).toByte()
        return out
    }

    private val keepalive = Executors.newSingleThreadScheduledExecutor { r ->
        Thread(r, "SlateLink-PadKeepalive").apply { isDaemon = true }
    }.also { ex ->
        ex.scheduleAtFixedRate({
            synchronized(lock) {
                val now = SystemClock.uptimeMillis()
                for (pad in pads.values) {
                    // Held / tilted: refresh so the PC's stall guard keeps it. Just released:
                    // repeat a little so a lost "released" datagram can't leave it held.
                    if (!pad.neutral || now - pad.lastChangeMs < 400) sink(packet(pad, disconnect = false))
                }
            }
        }, 100, 100, TimeUnit.MILLISECONDS)
    }

    fun close() = keepalive.shutdownNow()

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

    companion object {
        const val MAX_PADS = 4
        private const val DPAD_UP = 1 shl 11
        private const val DPAD_DOWN = 1 shl 12
        private const val DPAD_LEFT = 1 shl 13
        private const val DPAD_RIGHT = 1 shl 14

        private val BUTTON_MAP = mapOf(
            KeyEvent.KEYCODE_BUTTON_A to (1 shl 0),
            KeyEvent.KEYCODE_BUTTON_B to (1 shl 1),
            KeyEvent.KEYCODE_BUTTON_X to (1 shl 2),
            KeyEvent.KEYCODE_BUTTON_Y to (1 shl 3),
            KeyEvent.KEYCODE_BUTTON_L1 to (1 shl 4),
            KeyEvent.KEYCODE_BUTTON_R1 to (1 shl 5),
            KeyEvent.KEYCODE_BUTTON_SELECT to (1 shl 6),
            KeyEvent.KEYCODE_BACK to (1 shl 6), // some controllers' View/Select button
            KeyEvent.KEYCODE_BUTTON_START to (1 shl 7),
            KeyEvent.KEYCODE_MENU to (1 shl 7),
            KeyEvent.KEYCODE_BUTTON_MODE to (1 shl 8),
            KeyEvent.KEYCODE_BUTTON_THUMBL to (1 shl 9),
            KeyEvent.KEYCODE_BUTTON_THUMBR to (1 shl 10),
            KeyEvent.KEYCODE_DPAD_UP to DPAD_UP,
            KeyEvent.KEYCODE_DPAD_DOWN to DPAD_DOWN,
            KeyEvent.KEYCODE_DPAD_LEFT to DPAD_LEFT,
            KeyEvent.KEYCODE_DPAD_RIGHT to DPAD_RIGHT,
            KeyEvent.KEYCODE_MEDIA_RECORD to (1 shl 15), // Xbox Series Share button
        )
    }
}
