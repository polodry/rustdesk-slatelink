package dev.slatelink.s9

import android.os.Process
import android.util.Log
import java.io.OutputStream
import java.net.DatagramPacket
import java.net.DatagramSocket
import java.net.InetAddress
import java.net.InetSocketAddress
import java.net.Socket
import java.util.Arrays
import java.util.concurrent.ArrayBlockingQueue
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger

/**
 * Sends the tablet's input (24-byte pen/touch/key/mouse frames) to one destination:
 *  - USB: TCP through the adb reverse tunnel (127.0.0.1)
 *  - Wi-Fi: UDP datagrams to [targetIp]
 * One instance per destination; a new destination = a new instance (the old one is closed), so
 * two senders can never run at once. Frames are batched: one syscall per burst.
 * Video/audio retransmission requests (NACK) travel on a separate control socket/thread so they
 * can neither delay pen/touch packets nor be delayed by a burst of input frames.
 */
class InputSender(
    private val useUsb: Boolean,
    private val targetIp: String,
    private val onConnectedChanged: (Boolean) -> Unit,
) {
    private class QueuedFrame(val data: ByteArray, val atNs: Long)

    private val alive = AtomicBoolean(true)
    private val queue = ArrayBlockingQueue<QueuedFrame>(1024)
    private val controlQueue = ArrayBlockingQueue<ByteArray>(64)
    @Volatile var connected = false
        private set
    @Volatile private var tcpSocket: Socket? = null
    @Volatile private var controlSocket: DatagramSocket? = null
    private val worker = Thread({ run() }, "SlateLink-InputTx").apply {
        isDaemon = true
        priority = Thread.MAX_PRIORITY
        start()
    }
    private val controlWorker: Thread? = if (useUsb) null else
        Thread({ runControlUdp() }, "SlateLink-ControlTx").apply {
            isDaemon = true
            priority = Thread.MAX_PRIORITY
            start()
        }

    /** Called from input threads; never blocks. Drops the oldest frame if the link stalls. */
    fun send(frame: ByteArray) {
        if (!queue.offer(QueuedFrame(frame, System.nanoTime()))) {
            queue.poll()
            queue.offer(QueuedFrame(frame, System.nanoTime()))
        }
    }

    /** Request an immediate H.265 IDR frame from the host after packet loss or decoder resync. */
    fun sendKeyframeRequest() {
        if (!alive.get()) return
        val seq = keyframeSeq.incrementAndGet()
        val out = ByteArray(24)
        out[0] = 0x53
        out[1] = 'F'.code.toByte()
        out[2] = 1
        out[4] = (seq and 0xFF).toByte()
        out[5] = ((seq ushr 8) and 0xFF).toByte()
        out[6] = ((seq ushr 16) and 0xFF).toByte()
        out[7] = ((seq ushr 24) and 0xFF).toByte()
        crc16Into(out)
        sendControl(out)
    }

    /**
     * Ask the host to re-send missing video RTP packets: [baseSeq] + bit i (0..63) in [bits].
     */
    fun sendNack(baseSeq: Int, bits: Long) {
        if (bits == 0L) return
        sendControl(controlFrame('N'.code.toByte(), nackSeq.incrementAndGet(), baseSeq, bits))
    }

    /** Ask the host's audio relay to re-send missing PC-audio RTP packets. */
    fun sendAudioNack(baseSeq: Int, bits: Long) {
        if (bits == 0L) return
        sendControl(controlFrame('A'.code.toByte(), audioNackSeq.incrementAndGet(), baseSeq, bits))
    }

    private fun controlFrame(kind: Byte, seq: Int, baseSeq: Int, bits: Long): ByteArray {
        val out = ByteArray(24)
        out[0] = 0x53
        out[1] = kind
        out[2] = 1
        out[4] = (seq and 0xFF).toByte()
        out[5] = ((seq ushr 8) and 0xFF).toByte()
        out[6] = ((seq ushr 16) and 0xFF).toByte()
        out[7] = ((seq ushr 24) and 0xFF).toByte()
        out[8] = (baseSeq and 0xFF).toByte()
        out[9] = ((baseSeq ushr 8) and 0xFF).toByte()
        for (i in 0 until 8) {
            out[10 + i] = ((bits ushr (i * 8)) and 0xFFL).toByte()
        }
        crc16Into(out)
        return out
    }

    private fun crc16Into(out: ByteArray) {
        val crc = crc16(out, 22)
        out[22] = (crc and 0xFF).toByte()
        out[23] = ((crc ushr 8) and 0xFF).toByte()
    }

    /** USB uses the input TCP tunnel for control frames; Wi-Fi uses its own UDP socket/thread. */
    private fun sendControl(frame: ByteArray) {
        if (!alive.get()) return
        if (useUsb) {
            send(frame)
            return
        }
        if (!controlQueue.offer(frame)) {
            controlQueue.poll()
            controlQueue.offer(frame)
        }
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

    fun close() {
        alive.set(false)
        worker.interrupt()
        controlWorker?.interrupt()
        // A write blocked on a full USB tunnel ignores interrupts: closing the socket ends it.
        runCatching { tcpSocket?.close() }
        runCatching { controlSocket?.close() }
    }

    private fun setConnected(value: Boolean) {
        if (connected != value) {
            connected = value
            if (alive.get()) onConnectedChanged(value)
        }
    }

    private fun runControlUdp() {
        Process.setThreadPriority(Process.THREAD_PRIORITY_URGENT_DISPLAY)
        val sock = runCatching { DatagramSocket().apply { trafficClass = 0xB8 } }.getOrNull() ?: return
        controlSocket = sock
        try {
            var addr: InetAddress? = null
            val pkt = DatagramPacket(ByteArray(0), 0)
            while (alive.get()) {
                val frame = controlQueue.poll(500, TimeUnit.MILLISECONDS) ?: continue
                if (addr == null) {
                    addr = runCatching { InetAddress.getByName(targetIp) }.getOrNull() ?: continue
                    pkt.address = addr
                    pkt.port = SlateLinkConst.INPUT_PORT
                }
                pkt.setData(frame, 0, frame.size)
                runCatching { sock.send(pkt) }
            }
        } catch (_: InterruptedException) {
            // closing
        } finally {
            runCatching { sock.close() }
            if (controlSocket === sock) controlSocket = null
        }
    }

    private fun run() {
        Process.setThreadPriority(Process.THREAD_PRIORITY_URGENT_DISPLAY)
        while (alive.get()) {
            try {
                if (useUsb) runTcp() else runUdp()
            } catch (_: InterruptedException) {
                break
            } catch (e: Exception) {
                if (!alive.get()) break
                Log.w(TAG, "Input link error (${if (useUsb) "USB" else targetIp}): ${e.message}")
                setConnected(false)
                try {
                    Thread.sleep(400)
                } catch (_: InterruptedException) {
                    break
                }
            }
        }
        setConnected(false)
    }

    private fun runTcp() {
        Socket().use { sock ->
            sock.tcpNoDelay = true
            sock.keepAlive = true
            sock.connect(InetSocketAddress("127.0.0.1", SlateLinkConst.INPUT_PORT), 1_000)
            tcpSocket = sock
            if (!alive.get()) return // closed while connecting
            val out: OutputStream = sock.getOutputStream()
            Log.i(TAG, "Input connected (USB tunnel)")
            setConnected(true)
            pump(64) { buf, n -> out.write(buf, 0, n) } // TCP_NODELAY sends it now
        }
    }

    private fun runUdp() {
        DatagramSocket().use { udp ->
            udp.trafficClass = 0xB8 // DSCP EF (voice priority on Wi-Fi)
            val addr = InetAddress.getByName(targetIp)
            // Unconnected on purpose: a connected UDP socket turns an ICMP "port unreachable"
            // (PC input receiver restarting) into an exception on the next send, which would
            // drop the batch and reconnect. The packet carries the address instead.
            Log.i(TAG, "Input sending to $targetIp:${SlateLinkConst.INPUT_PORT} (Wi-Fi)")
            setConnected(true)
            val pkt = DatagramPacket(ByteArray(0), 0, addr, SlateLinkConst.INPUT_PORT)
            // 56 frames = 1344 B: fits one Wi-Fi frame without per-packet allocations.
            pump(56) { buf, n ->
                pkt.setData(buf, 0, n)
                udp.send(pkt)
            }
        }
    }

    private var lastPenEdge = -1
    private var lastTouchActive = 0
    private var lastMouseButtons = 0

    /**
     * Decide whether a queued frame is worth sending now, and remember state changes that were
     * actually sent. Stale motion is dropped after a link stall instead of replaying old motion
     * (the host would otherwise receive 3 s of cursor/pen movement at once); state edges and key
     * events are never dropped.
     */
    private fun keepFrame(frame: ByteArray, stale: Boolean): Boolean {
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
                    if (!stale || lastTouchActive != 0) lastTouchActive = 0
                    return true
                }
                if (slot !in 0..9) return !stale
                val bit = 1 shl slot
                val contact = (flags and 1) != 0
                val was = (lastTouchActive and bit) != 0
                val changed = contact != was
                if (stale && !changed) return false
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

    private inline fun pump(maxFrames: Int, write: (ByteArray, Int) -> Unit) {
        val batch = ArrayList<QueuedFrame>(maxFrames)
        val buf = ByteArray(24 * maxFrames)
        val samplesUs = IntArray(500)
        var sampleIdx = 0
        var sumUs = 0L
        var maxUs = 0
        var droppedStale = 0
        while (alive.get()) {
            val first = queue.poll(500, TimeUnit.MILLISECONDS) ?: continue
            val now = System.nanoTime()
            batch.add(first)
            queue.drainTo(batch, maxFrames - 1)
            var n = 0
            for (q in batch) {
                val stale = now - q.atNs > STALE_FRAME_NS
                if (!keepFrame(q.data, stale)) {
                    if (stale) droppedStale++
                    continue
                }
                System.arraycopy(q.data, 0, buf, n, 24)
                n += 24
            }
            batch.clear()
            if (n == 0) continue
            val t0 = System.nanoTime()
            write(buf, n)
            val us = ((System.nanoTime() - t0) / 1000L).toInt().coerceAtLeast(0)
            sumUs += us
            if (us > maxUs) maxUs = us
            samplesUs[sampleIdx++] = us
            if (sampleIdx == samplesUs.size) {
                Arrays.sort(samplesUs)
                val p95 = samplesUs[(samplesUs.size - 1) * 95 / 100]
                Log.i(TAG, "Input TX syscall avg %.1f us p95 %d us max %d us (%d bursts, %d stale dropped)"
                    .format(sumUs.toDouble() / samplesUs.size, p95, maxUs, samplesUs.size, droppedStale))
                sampleIdx = 0; sumUs = 0L; maxUs = 0; droppedStale = 0
            }
        }
    }

    private companion object {
        const val TAG = "SlateLinkInputTx"
        /** Queued motion older than this after a link stall is not worth replaying. */
        const val STALE_FRAME_NS = 120_000_000L
        /** Process-wide: a new sender (reconnect) keeps counting instead of restarting at 1. */
        val keyframeSeq = AtomicInteger(0)
        val nackSeq = AtomicInteger(0)
        val audioNackSeq = AtomicInteger(0)
    }
}
