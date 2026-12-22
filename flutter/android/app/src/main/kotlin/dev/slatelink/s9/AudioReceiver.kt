package dev.slatelink.s9

import android.media.AudioAttributes
import android.media.AudioDeviceInfo
import android.media.AudioFormat
import android.media.AudioRouting
import android.media.AudioTrack
import android.os.Handler
import android.os.Looper
import android.os.Process
import android.os.SystemClock
import android.util.Log
import java.net.DatagramPacket
import java.net.DatagramSocket
import java.net.InetSocketAddress
import java.net.Socket
import java.util.concurrent.atomic.AtomicBoolean
import kotlin.math.max
import kotlin.math.min

/**
 * Plays the PC's audio (48 kHz stereo 16-bit, no codec) without pops:
 *  - USB: raw little-endian stream over TCP (adb reverse, in order, little jitter)
 *  - Wi-Fi: RTP/L16 (big-endian) over UDP, sequence-numbered
 *
 * A jitter buffer sits between the network and the speaker:
 *  - Its target size adapts to how irregularly packets actually arrive (Wi-Fi: 30-120 ms,
 *    USB: 15-60 ms); every underrun makes it a bit more cautious.
 *  - The PC's and tablet's audio clocks never match exactly; instead of letting the buffer run
 *    dry or overflow (each a pop), playback is sped up / slowed down by under 1 % when the buffer
 *    drifts from its target (linear resampling, inaudible).
 *  - Lost packets are concealed (last sound repeated while fading out), late ones dropped, and
 *    every start / stop / skip is faded, so there are no hard edges in the waveform.
 */
class AudioReceiver(
    private val useUsbTunnel: Boolean,
    private val selectedIp: () -> String,
    /** Game mode: smaller buffers and lone network spikes concealed (lower delay, an occasional
     *  audible click is accepted). Off: buffers sized so the sound never breaks up. */
    private val gameMode: Boolean = false,
    private val port: Int = SlateLinkConst.AUDIO_PORT,
    private val onNack: ((baseSeq: Int, bits: Long) -> Unit)? = null,
) {
    private val running = AtomicBoolean(false)
    private var netThread: Thread? = null
    private var playThread: Thread? = null
    @Volatile private var tcpSocket: Socket? = null
    @Volatile private var udpSocket: DatagramSocket? = null
    private var lastNetError = ""

    // ------------------------------------------------------------------ jitter buffer (frames)
    private val lock = Object()
    private val ring = ShortArray(RATE * CH) // 1 s
    private var readPos = 0   // in samples
    private var writePos = 0
    private var level = 0     // frames buffered

    // Normal keeps its full jitter margins (quality first); only game mode runs tighter.
    private val minTarget = if (useUsbTunnel) ms(if (gameMode) 8 else 15) else ms(if (gameMode) 16 else 30)
    // Normal: the largest gap per second + 10 ms (no dropouts). Game: the 2nd-largest + 4 ms.
    private val drainBandMs = if (gameMode) 1 else 3
    private val maxTarget = if (useUsbTunnel) ms(if (gameMode) 36 else 60) else ms(if (gameMode) 60 else 120)
    @Volatile private var target = minTarget
    @Volatile private var bluetoothRouted = false
    private var lastArrivalMs = 0L
    private var windowMaxGapMs = 0L
    private var windowSecondGapMs = 0L // 2nd-largest gap: one isolated spike doesn't set the buffer
    private var windowStartMs = 0L

    // stats
    private var underruns = 0
    private var concealed = 0
    private var lateDropped = 0
    private var resyncs = 0

    fun start() {
        if (running.getAndSet(true)) return
        playThread = Thread({ playLoop() }, "SlateLink-AudioOut").apply { isDaemon = true; start() }
        netThread = Thread({ netLoop() }, "SlateLink-AudioIn").apply { isDaemon = true; start() }
    }

    fun stop() {
        if (!running.getAndSet(false)) return
        runCatching { tcpSocket?.close() }
        runCatching { udpSocket?.close() }
        // Wake them from sleeps/waits; on the main thread don't wait for the joins (both loops
        // check `running` within a few ms and only old-generation callbacks could arrive).
        runCatching { netThread?.interrupt(); playThread?.interrupt() }
        if (android.os.Looper.myLooper() != android.os.Looper.getMainLooper()) {
            runCatching { netThread?.join(500) }
            runCatching { playThread?.join(500) }
        }
        netThread = null
        playThread = null
    }

    // ------------------------------------------------------------------ network side

    private fun netLoop() {
        Process.setThreadPriority(Process.THREAD_PRIORITY_URGENT_AUDIO)
        while (running.get()) {
            try {
                if (useUsbTunnel) runTcp() else runUdp()
            } catch (e: Exception) {
                // Host not running yet / tunnel closed: retry (logged once per kind of error).
                val msg = "${e.javaClass.simpleName}: ${e.message}"
                if (msg != lastNetError) Log.w(TAG, "Audio link: $msg")
                lastNetError = msg
            }
            if (running.get()) runCatching { Thread.sleep(500) }
        }
    }

    private fun runTcp() {
        val sock = Socket().apply {
            tcpNoDelay = true
            receiveBufferSize = 64 * 1024
            connect(InetSocketAddress("127.0.0.1", this@AudioReceiver.port), 1_000)
            soTimeout = 5_000 // audio flows continuously (silence too): a stall means a dead tunnel
        }
        tcpSocket = sock
        lastArrivalMs = 0L // the reconnect pause is not network jitter
        Log.i(TAG, "Audio connected (USB)")
        val input = sock.getInputStream()
        val buf = ByteArray(8192)
        val samples = ShortArray(buf.size / 2)
        var carry = 0 // bytes of an incomplete frame kept at the start of buf
        sock.use {
            while (running.get()) {
                val n = input.read(buf, carry, buf.size - carry)
                if (n <= 0) break
                val total = carry + n
                val whole = total - (total % 4)
                for (i in 0 until whole / 2) {
                    samples[i] = ((buf[2 * i].toInt() and 0xFF) or (buf[2 * i + 1].toInt() shl 8)).toShort()
                }
                noteArrival()
                push(samples, whole / 2)
                carry = total - whole
                if (carry > 0) System.arraycopy(buf, whole, buf, 0, carry)
            }
        }
        tcpSocket = null
    }

    private fun runUdp() {
        val sock = DatagramSocket(null).apply {
            reuseAddress = true
            receiveBufferSize = 256 * 1024
            soTimeout = 1_000
            bind(InetSocketAddress(this@AudioReceiver.port)) // (plain `port` = the socket's own)
        }
        udpSocket = sock
        lastArrivalMs = 0L
        Log.i(TAG, "Audio listening (Wi-Fi RTP :$port)")
        val buf = ByteArray(2048)
        val pkt = DatagramPacket(buf, buf.size)
        val samples = ShortArray(2048)
        var expected = -1
        var lastSsrc = -1L
        var consecutiveLate = 0

        fun handlePacket(data: ByteArray, len: Int) {
            if (len < 12 || (data[0].toInt() and 0xC0) != 0x80) return // not RTP v2
            val csrc = data[0].toInt() and 0x0F
            val hasExt = (data[0].toInt() and 0x10) != 0
            var off = 12 + 4 * csrc
            if (hasExt && len >= off + 4) {
                off += 4 + 4 * (((data[off + 2].toInt() and 0xFF) shl 8) or (data[off + 3].toInt() and 0xFF))
            }
            val payload = len - off
            if (payload <= 0 || payload % 4 != 0 || payload / 2 > samples.size) return
            val ssrc = ((data[8].toLong() and 0xFF) shl 24) or
                ((data[9].toLong() and 0xFF) shl 16) or
                ((data[10].toLong() and 0xFF) shl 8) or
                (data[11].toLong() and 0xFF)
            if (lastSsrc != -1L && ssrc != lastSsrc) {
                // Host audio stream restarted with a new SSRC: resync cleanly instead of
                // dropping packets for tens of seconds if the new sequence wraps behind.
                resync()
                expected = -1
                consecutiveLate = 0
            }
            lastSsrc = ssrc
            val seq = ((data[2].toInt() and 0xFF) shl 8) or (data[3].toInt() and 0xFF)
            if (expected >= 0) {
                val diff = (seq - expected) and 0xFFFF
                if (diff >= 0x8000) { // older than expected: late or host restarted without new SSRC
                    if (++consecutiveLate >= 10) {
                        resync()
                        expected = (seq + 1) and 0xFFFF
                        consecutiveLate = 0
                    } else {
                        lateDropped++
                        return
                    }
                } else {
                    consecutiveLate = 0
                    if (diff in 1..20) conceal(diff, payload / 4) // lost packets
                    else if (diff > 20) resync()                   // long gap: start over
                }
            } else {
                consecutiveLate = 0
            }
            expected = (seq + 1) and 0xFFFF
            val count = payload / 2
            for (i in 0 until count) { // L16 is big-endian
                samples[i] = (((data[off + 2 * i].toInt() and 0xFF) shl 8) or (data[off + 2 * i + 1].toInt() and 0xFF)).toShort()
            }
            noteArrival()
            push(samples, count)
        }

        // Reorder small audio jitter, and ask for retransmission of missing packets while they
        // can still arrive before playback. A gap that cannot be recovered is passed to
        // handlePacket(), which conceals it cleanly.
        val reorder = RtpReorder(
            slots = 128,
            waitNs = 2_000_000L,
            // The playout ring holds at least 30 ms in normal mode: waiting longer than the
            // jitter buffer for a retransmit would itself cause an underrun. Recover fast or
            // fall back to smooth concealment well before playback catches up.
            recoverNs = 22_000_000L,
            retryNs = 8_000_000L,
            deliver = { data, length -> handlePacket(data, length) },
            onMissing = { base, bits -> onNack?.invoke(base, bits) },
        )
        var shortWait = false
        val source = MediaSource(selectedIp)
        sock.use {
            while (running.get()) {
                // While a packet is held for a gap, wake within 2 ms so the NACK and timeout
                // are timely even when no new packets arrive (e.g. during a short stall).
                val wantShort = reorder.hasHeld()
                if (wantShort != shortWait) {
                    sock.soTimeout = if (wantShort) 1 else 1_000
                    shortWait = wantShort
                }
                pkt.length = buf.size
                try {
                    sock.receive(pkt)
                    if (!source.accepts(pkt.address)) {
                        if (shortWait) reorder.flushExpired()
                        continue
                    }
                } catch (_: java.net.SocketTimeoutException) {
                    if (shortWait) reorder.flushExpired()
                    continue
                }
                val len = pkt.length
                if (len >= 12 && (buf[0].toInt() and 0xC0) == 0x80) reorder.push(buf, len)
            }
        }
        udpSocket = null
    }

    /** Arrival jitter -> buffer target, per 1 s window. Normal: the largest gap between packets
     *  (+10 ms), so no gap is ever heard. Game mode: the second-largest (+5 ms): a lone spike is
     *  concealed once instead of raising the delay for seconds; repeated spikes still raise it. */
    private fun noteArrival() {
        val now = SystemClock.uptimeMillis()
        if (lastArrivalMs != 0L) {
            val gap = now - lastArrivalMs
            if (gap > windowMaxGapMs) {
                windowSecondGapMs = windowMaxGapMs
                windowMaxGapMs = gap
            } else if (gap > windowSecondGapMs) {
                windowSecondGapMs = gap
            }
        }
        lastArrivalMs = now
        if (now - windowStartMs >= 1_000) {
            val gap = if (gameMode) windowSecondGapMs.toInt() + 4 else windowMaxGapMs.toInt() + 10
            val wanted = ms(gap).coerceIn(minTarget, maxTarget)
            // Grow at once on real jitter. Normal shrinks slowly (5 ms per clean second: a quiet
            // period doesn't mean the next spike won't come). Game mode halves the excess per
            // clean second, so one isolated spike doesn't pin latency high for seconds.
            target = if (wanted > target) {
                wanted
            } else {
                val decay = if (gameMode) max(ms(5), (target - wanted) / 2) else ms(5)
                max(wanted, target - decay)
            }
            windowMaxGapMs = 0
            windowSecondGapMs = 0
            windowStartMs = now
        }
    }

    private fun push(src: ShortArray, count: Int) = synchronized(lock) {
        val free = ring.size - level * CH
        if (count > free) { // way too much buffered (burst after a stall): keep the newest
            val drop = (count - free + CH - 1) / CH
            readPos = (readPos + drop * CH) % ring.size
            level -= drop
            resyncs++
        }
        var w = writePos
        var srcPos = 0
        var left = count
        while (left > 0) {
            val chunk = minOf(left, ring.size - w)
            System.arraycopy(src, srcPos, ring, w, chunk)
            srcPos += chunk
            left -= chunk
            w = (w + chunk) % ring.size
        }
        writePos = w
        level += count / CH
    }

    /** Fill [packets] lost packets: repeat the last sound while fading it out. */
    private fun conceal(packets: Int, framesPerPacket: Int) = synchronized(lock) {
        concealed += packets
        val frames = min(packets * framesPerPacket, ring.size / CH - level)
        if (frames <= 0 || level == 0) return
        var w = writePos
        var src = (writePos - framesPerPacket * CH + ring.size) % ring.size
        for (f in 0 until frames) {
            val gain = 1f - (f + 1).toFloat() / frames
            for (c in 0 until CH) {
                ring[w] = (ring[src] * gain).toInt().toShort()
                w = (w + 1) % ring.size
                src = (src + 1) % ring.size
            }
        }
        writePos = w
        level += frames
    }

    private fun resync() {
        synchronized(lock) {
            readPos = writePos
            level = 0
            resyncs++
        }
        lastArrivalMs = 0L // the gap that caused the resync must not count as jitter
    }

    // ------------------------------------------------------------------ playback side

    private fun isBluetoothDevice(device: AudioDeviceInfo?): Boolean = when (device?.type) {
        AudioDeviceInfo.TYPE_BLUETOOTH_A2DP,
        AudioDeviceInfo.TYPE_BLUETOOTH_SCO,
        AudioDeviceInfo.TYPE_BLE_HEADSET,
        AudioDeviceInfo.TYPE_BLE_SPEAKER,
        AudioDeviceInfo.TYPE_BLE_BROADCAST -> true
        else -> false
    }

    private fun applyTrackBuffer(track: AudioTrack, minTrackFrames: Int) {
        val lowLatency = track.performanceMode == AudioTrack.PERFORMANCE_MODE_LOW_LATENCY
        val bt = isBluetoothDevice(track.routedDevice)
        bluetoothRouted = bt || !lowLatency
        val wanted = if (lowLatency && !bt) {
            // Fast-mixer output (speakers / wired): whole HAL bursts, 4 = 16 ms in normal mode
            // (no less than the 15 ms it had), 2 = 8 ms in game mode; the ring buffer in front
            // of it absorbs network jitter.
            if (gameMode) CHUNK * 2 else CHUNK * 4
        } else {
            // Bluetooth A2DP/LE mixers pull larger chunks (~20 ms+) with higher write jitter;
            // a 15 ms track buffer is smaller than one mixer cycle and continuously underruns.
            max(minTrackFrames, ms(BT_TRACK_BUFFER_MS)).coerceAtMost(track.bufferCapacityInFrames)
        }
        runCatching { track.setBufferSizeInFrames(wanted) }
        Log.i(TAG, "Audio track ready: buffer ${track.bufferSizeInFrames}/${track.bufferCapacityInFrames} frames, " +
            "low-latency=$lowLatency, bluetooth=$bt")
    }

    private fun buildTrack(): Pair<AudioTrack, AudioRouting.OnRoutingChangedListener> {
        val minBytes = AudioTrack.getMinBufferSize(
            RATE, AudioFormat.CHANNEL_OUT_STEREO, AudioFormat.ENCODING_PCM_16BIT,
        ).coerceAtLeast(ms(40) * CH * 2)
        val minTrackFrames = minBytes / (CH * 2)
        val capacityBytes = max(minBytes, ms(TRACK_CAPACITY_MS) * CH * 2)
        val track = AudioTrack.Builder()
            .setAudioAttributes(
                AudioAttributes.Builder()
                    // Game mode uses USAGE_GAME (bypasses Dolby SFX and selects FAST|RAW output
                    // on Tab S9); Normal keeps USAGE_MEDIA so full Dolby audio stage stays intact.
                    .setUsage(if (gameMode) AudioAttributes.USAGE_GAME else AudioAttributes.USAGE_MEDIA)
                    .setContentType(if (gameMode) AudioAttributes.CONTENT_TYPE_SONIFICATION else AudioAttributes.CONTENT_TYPE_MUSIC)
                    .build()
            )
            .setAudioFormat(
                AudioFormat.Builder()
                    .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                    .setSampleRate(RATE)
                    .setChannelMask(AudioFormat.CHANNEL_OUT_STEREO)
                    .build()
            )
            .setPerformanceMode(AudioTrack.PERFORMANCE_MODE_LOW_LATENCY)
            .setTransferMode(AudioTrack.MODE_STREAM)
            .setBufferSizeInBytes(capacityBytes)
            .build()
        val routingListener = AudioRouting.OnRoutingChangedListener { router ->
            // Runs on the main thread, possibly just after the track was released by playOnce:
            // its getters then throw, which must not crash the app.
            if (router === track) runCatching { applyTrackBuffer(track, minTrackFrames) }
        }
        track.addOnRoutingChangedListener(routingListener, Handler(Looper.getMainLooper()))
        track.play()
        applyTrackBuffer(track, minTrackFrames)
        return track to routingListener
    }

    private fun playLoop() {
        Process.setThreadPriority(Process.THREAD_PRIORITY_URGENT_AUDIO)
        // Like the network loop, playback is supervised: a track that can't be built or dies
        // (audioserver restart, HAL hiccup) is rebuilt instead of leaving the session silent.
        var failures = 0
        while (running.get()) {
            if (playOnce()) return
            failures++
            try {
                Thread.sleep(minOf(500L * failures, 5_000L))
            } catch (_: InterruptedException) {
                return
            }
        }
    }

    /** Plays until stopped (true) or the track fails (false). */
    private fun playOnce(): Boolean {
        var track: AudioTrack? = null
        var routingListener: AudioRouting.OnRoutingChangedListener? = null
        try {
            val built = buildTrack()
            track = built.first
            routingListener = built.second
            val out = ShortArray(CHUNK * CH)
            val tmp = ShortArray((CHUNK + 8) * CH)
            var playing = false
            var fadeIn = false
            var statsAt = SystemClock.uptimeMillis()
            while (running.get()) {
                var produced = false
                synchronized(lock) {
                    if (!playing) {
                        if (level >= target) {
                            playing = true
                            fadeIn = true
                        }
                    } else if (level < CHUNK) {
                        // Ran dry: play what's left fading out, then rebuild the cushion.
                        val n = level
                        read(tmp, n)
                        out.fill(0)
                        for (f in 0 until n) for (c in 0 until CH) {
                            out[f * CH + c] = (tmp[f * CH + c] * (1f - f.toFloat() / max(n, 1))).toInt().toShort()
                        }
                        produced = true
                        playing = false
                        underruns++
                        target = min(maxTarget, target + ms(10))
                    }
                    if (playing && !produced) {
                        val err = level - target
                        val skipLimit = if (bluetoothRouted) max(target + ms(80), ms(120)) else target + ms(40)
                        val take = when {
                            err > skipLimit -> { // far too much (e.g. after a stall): skip ahead
                                val drop = err - ms(5)
                                readPos = (readPos + drop * CH) % ring.size
                                level -= drop
                                resyncs++
                                fadeIn = true
                                CHUNK
                            }
                            err > ms(10) -> CHUNK + 2   // ~0.8 % faster
                            err > ms(drainBandMs) -> CHUNK + 1    // ~0.4 %: drains small surplus too
                            err < -ms(10) -> CHUNK - 2  // ~0.8 % slower
                            err < -ms(drainBandMs) -> CHUNK - 1
                            else -> CHUNK
                        }
                        read(tmp, take)
                        resample(tmp, take, out)
                        if (fadeIn) {
                            for (f in 0 until CHUNK) for (c in 0 until CH) {
                                out[f * CH + c] = (out[f * CH + c] * (f.toFloat() / CHUNK)).toInt().toShort()
                            }
                            fadeIn = false
                        }
                        produced = true
                    }
                }
                if (!produced) out.fill(0) // building the cushion: keep the track fed with silence
                val written = track.write(out, 0, out.size, AudioTrack.WRITE_BLOCKING)
                if (written < 0) throw IllegalStateException("AudioTrack.write failed ($written)") // dead track: rebuild

                val now = SystemClock.uptimeMillis()
                if (now - statsAt >= 10_000) {
                    statsAt = now
                    if (underruns + concealed + lateDropped + resyncs > 0) {
                        Log.i(TAG, "Audio: buffer target ${target * 1000 / RATE} ms, underruns $underruns, " +
                            "concealed $concealed, late $lateDropped, resyncs $resyncs")
                    }
                    underruns = 0; concealed = 0; lateDropped = 0; resyncs = 0
                }
            }
            return true
        } catch (e: Exception) {
            Log.w(TAG, "Audio playback failed; rebuilding the audio track", e)
            return false
        } finally {
            routingListener?.let { l -> runCatching { track?.removeOnRoutingChangedListener(l) } }
            runCatching { track?.pause(); track?.flush(); track?.release() }
        }
    }

    /** Caller holds the lock and has checked [level] >= frames. */
    private fun read(dst: ShortArray, frames: Int) {
        val n = min(frames, level)
        var r = readPos
        for (i in 0 until n * CH) {
            dst[i] = ring[r]
            r++
            if (r == ring.size) r = 0
        }
        readPos = r
        level -= n
    }

    /** Linear resampling of [frames] input frames to exactly CHUNK output frames. */
    private fun resample(src: ShortArray, frames: Int, dst: ShortArray) {
        if (frames == CHUNK) {
            System.arraycopy(src, 0, dst, 0, CHUNK * CH)
            return
        }
        val step = (frames - 1).toFloat() / (CHUNK - 1)
        for (f in 0 until CHUNK) {
            val pos = f * step
            val i = pos.toInt().coerceAtMost(frames - 2)
            val t = pos - i
            for (c in 0 until CH) {
                val a = src[i * CH + c]
                val b = src[(i + 1) * CH + c]
                dst[f * CH + c] = (a + (b - a) * t).toInt().toShort()
            }
        }
    }

    private companion object {
        const val TAG = "SlateLinkAudio"
        const val RATE = 48_000
        const val CH = 2
        // 192 frames = 4.0 ms: matches Samsung Tab S9 AudioOut_1D fast-mixer HAL period exactly.
        const val CHUNK = 192
        const val BT_TRACK_BUFFER_MS = 80
        const val TRACK_CAPACITY_MS = 120
        fun ms(v: Int) = RATE * v / 1000
    }
}
