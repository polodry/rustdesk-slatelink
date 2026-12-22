package dev.slatelink.s9

import android.media.MediaCodec
import java.net.DatagramPacket
import java.net.DatagramSocket
import java.net.InetSocketAddress
import java.net.Socket
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Receives H.265 video over either:
 * - USB-C ADB reverse tunnel (TCP Annex-B byte-stream on 127.0.0.1:7420)
 * - Wi-Fi 6E (UDP RFC 7798 RTP/HEVC on 0.0.0.0:7420)
 * and dispatches complete Access Units directly to [VideoDecoderSurface].
 */
class VideoStreamClient(
    private val decoder: VideoDecoderSurface,
    private val useUsbTunnel: Boolean,
    private val selectedIp: () -> String,
    private val videoPort: Int = SlateLinkConst.VIDEO_PORT,
    private val onKeyframeRequest: (() -> Unit)? = null,
    private val onNack: ((baseSeq: Int, bits: Long) -> Unit)? = null,
    private val onStatus: (connected: Boolean, detail: String) -> Unit
) {
    private val running = AtomicBoolean(true)
    @Volatile
    private var tcpSocket: Socket? = null
    @Volatile
    private var udpSocket: DatagramSocket? = null
    private var worker: Thread? = null

    fun start() {
        worker = Thread({
            // Same urgency as the decoder threads: a late wake-up here delays every frame.
            runCatching { android.os.Process.setThreadPriority(android.os.Process.THREAD_PRIORITY_URGENT_DISPLAY) }
            if (useUsbTunnel) {
                runTcpLoop()
            } else {
                runUdpRtpLoop()
            }
        }, "SlateLink-VideoRx").apply {
            isDaemon = true
            start()
        }
    }

    fun stop() {
        running.set(false)
        runCatching { tcpSocket?.close() }
        runCatching { udpSocket?.close() }
        runCatching { worker?.interrupt() }
        // Never stall the UI thread waiting for a worker: closing the sockets unblocks it.
        if (android.os.Looper.myLooper() != android.os.Looper.getMainLooper()) {
            runCatching { worker?.join(400) }
        }
    }

    private fun runTcpLoop() {
        val readBuf = ByteArray(256 * 1024)
        while (running.get()) {
            decoder.resetStream()
            try {
                onStatus(false, "Video: Waiting for USB tunnel :$videoPort")
                val sock = Socket().apply {
                    tcpNoDelay = true
                    receiveBufferSize = 4 * 1024 * 1024
                    connect(InetSocketAddress("127.0.0.1", videoPort), 1_000)
                    // The host sends frames continuously (repeats on a still screen): 5 s of
                    // nothing is a dead tunnel/encoder -> reconnect instead of freezing forever.
                    soTimeout = 5_000
                }
                tcpSocket = sock
                onStatus(true, "Video: Connected (USB-C)")

                val input = java.io.BufferedInputStream(sock.getInputStream(), 512 * 1024)
                // Auto-detect the stream format from the first bytes:
                //  - RTP over TCP (RFC 4571): 2-byte length, then an RTP v2 header (0x80..0xBF).
                //    Frames complete on the RTP marker bit -> decoded the instant they arrive.
                //  - Legacy Annex-B byte stream (older host builds): 00 00 00 01 ...
                input.mark(4)
                val head = ByteArray(4)
                var got = 0
                while (got < 4) {
                    val n = input.read(head, got, 4 - got)
                    if (n <= 0) break
                    got += n
                }
                input.reset()
                val isRtp = got == 4 && (head[2].toInt() and 0xC0) == 0x80 &&
                    !(head[0].toInt() == 0 && head[1].toInt() == 0 && head[2].toInt() == 0 && head[3].toInt() == 1)
                if (isRtp) {
                    onStatus(true, "Video: Connected (USB-C, RTP)")
                    val data = java.io.DataInputStream(input)
                    // TCP delivers in order: no reorder slot (it would only delay or drop).
                    val depacketizer = RtpHevcDepacketizer(decoder, onKeyframeRequest, ordered = true)
                    val pkt = ByteArray(65_536)
                    while (running.get()) {
                        val len = data.readUnsignedShort()
                        data.readFully(pkt, 0, len)
                        depacketizer.pushRtpPacket(pkt, len)
                    }
                } else {
                    // Legacy Annex-B host: its 2 MB assembler only when actually used, not on
                    // every reconnect attempt while waiting for the tunnel.
                    val assembler = AnnexBAccessUnitAssembler(decoder)
                    while (running.get()) {
                        val n = input.read(readBuf)
                        if (n <= 0) break
                        assembler.pushBytes(readBuf, n)
                    }
                }
            } catch (_: Exception) {
                // Retry smoothly while waiting for slatelink-host to start
            } finally {
                runCatching { tcpSocket?.close() }
                tcpSocket = null
                onStatus(false, "Video: Reconnecting...")
            }

            if (running.get()) {
                runCatching { Thread.sleep(400) }
            }
        }
    }

    private fun runUdpRtpLoop() {
        val packetBuf = ByteArray(2048)
        var retryDelayMs = 0L
        while (running.get()) {
            try {
                val sock = DatagramSocket(null).apply {
                    reuseAddress = true // rebinding right after a restart must not fail
                    // Bound stale queued video after a Wi-Fi stall (~0.45 s at 9 Mbit/s) instead
                    // of letting the OS buffer up to a second of out-of-date frames.
                    receiveBufferSize = 512 * 1024
                    soTimeout = 1_500
                    bind(java.net.InetSocketAddress(videoPort))
                }
                udpSocket = sock
                retryDelayMs = 0L
                onStatus(false, "Video: Listening UDP :$videoPort")

                decoder.resetStream()
                val depacketizer = RtpHevcDepacketizer(decoder, onKeyframeRequest, onNack = onNack)
                val pkt = DatagramPacket(packetBuf, packetBuf.size)
                val source = MediaSource(selectedIp)
                var gotPackets = false
                var shortWait = false
                while (running.get()) {
                    pkt.length = packetBuf.size
                    // Packets held for a missing one: wake up within 2 ms to send a NACK and
                    // eventually declare it lost, instead of waiting for the next frame.
                    val wantShort = depacketizer.hasHeld()
                    if (wantShort != shortWait) {
                        sock.soTimeout = if (wantShort) 2 else 1_500
                        shortWait = wantShort
                    }
                    try {
                        sock.receive(pkt)
                        if (!source.accepts(pkt.address)) {
                            if (shortWait) depacketizer.flushExpired()
                            continue
                        }
                        if (!gotPackets) {
                            gotPackets = true
                            onStatus(true, "Video: Connected (Wi-Fi RTP)")
                        }
                        depacketizer.pushRtpPacket(packetBuf, pkt.length)
                    } catch (_: java.net.SocketTimeoutException) {
                        if (shortWait) {
                            depacketizer.flushExpired()
                            continue
                        }
                        if (gotPackets) {
                            gotPackets = false
                            onStatus(false, "Video: Waiting for host RTP...")
                        }
                    }
                }
            } catch (_: Exception) {
                if (running.get()) {
                    retryDelayMs = if (retryDelayMs == 0L) 100L else minOf(retryDelayMs * 2, 500L)
                    runCatching { Thread.sleep(retryDelayMs) }
                }
            } finally {
                runCatching { udpSocket?.close() }
                udpSocket = null
            }
        }
    }
}

private class ByteVec(initialCapacity: Int) {
    var data = ByteArray(initialCapacity)
        private set
    var size = 0
        private set

    fun reset() {
        size = 0
    }

    fun write(b: Int) {
        ensure(1)
        data[size++] = b.toByte()
    }

    fun write(src: ByteArray, off: Int, len: Int) {
        if (len <= 0) return
        ensure(len)
        System.arraycopy(src, off, data, size, len)
        size += len
    }

    private fun ensure(extra: Int) {
        val need = size + extra
        if (need <= data.size) return
        data = data.copyOf(maxOf(data.size * 2, need))
    }
}

private class AnnexBAccessUnitAssembler(
    private val decoder: VideoDecoderSurface
) {
    // Growable receive buffer; `scanPos` remembers how far we've already searched so each byte
    // is scanned once (the old version re-copied and re-scanned everything on every read).
    private var buf = ByteArray(1 shl 20)
    private var len = 0
    private var scanPos = 0
    private var nalStart = -1

    private val auBuffer = ByteVec(1 shl 20)
    private val configBuffer = ByteVec(1024)
    private var auHasVcl = false
    private var auIsKeyFrame = false
    private var codecConfigSent = false
    private var frameCounter = 0L

    fun pushBytes(data: ByteArray, length: Int) {
        if (len + length > buf.size) {
            compact()
            if (len + length > buf.size) {
                if (len + length > MAX_BUFFER) {
                    // Garbage / no start codes for 32 MB: drop and resync.
                    len = 0; scanPos = 0; nalStart = -1
                    if (length > buf.size) return
                } else {
                    buf = buf.copyOf(maxOf(buf.size * 2, len + length))
                }
            }
        }
        System.arraycopy(data, 0, buf, len, length)
        len += length

        var i = maxOf(scanPos, if (nalStart >= 0) nalStart + 3 else 0)
        while (i + 3 <= len) {
            if (buf[i].toInt() == 0 && buf[i + 1].toInt() == 0 && buf[i + 2].toInt() == 1) {
                // 3-byte start code at i; include a leading zero (4-byte start code) if present.
                val sc = if (i > 0 && buf[i - 1].toInt() == 0) i - 1 else i
                if (nalStart >= 0 && sc > nalStart) {
                    handleNal(buf, nalStart, sc - nalStart)
                }
                nalStart = sc
                i += 3
            } else {
                i++
            }
        }
        scanPos = maxOf(len - 3, 0)
        if (nalStart < 0) {
            // No start code seen yet: keep only a possible partial start code.
            val keep = minOf(len, 3)
            System.arraycopy(buf, len - keep, buf, 0, keep)
            len = keep
            scanPos = 0
        }
    }

    private fun compact() {
        if (nalStart > 0) {
            System.arraycopy(buf, nalStart, buf, 0, len - nalStart)
            len -= nalStart
            scanPos = maxOf(scanPos - nalStart, 0)
            nalStart = 0
        }
    }

    private fun handleNal(b: ByteArray, offset: Int, nalLen: Int) {
        val scLen = if (nalLen >= 4 && b[offset + 2].toInt() == 0) 4 else 3
        if (nalLen <= scLen + 1) return
        val nalType = (b[offset + scLen].toInt() ushr 1) and 0x3F

        when (nalType) {
            32, 33 -> { // VPS, SPS
                if (nalType == 32) configBuffer.reset()
                configBuffer.write(b, offset, nalLen)
                auBuffer.write(b, offset, nalLen)
            }
            34 -> { // PPS
                configBuffer.write(b, offset, nalLen)
                auBuffer.write(b, offset, nalLen)
                decoder.submitAccessUnit(configBuffer.data, 0L, MediaCodec.BUFFER_FLAG_CODEC_CONFIG, configBuffer.size)
                codecConfigSent = true
            }
            35 -> flushAccessUnit() // AUD marks a new frame
            in 0..31 -> { // VCL slice
                val isFirstSlice = nalLen > scLen + 2 && (b[offset + scLen + 2].toInt() and 0x80) != 0
                if (isFirstSlice && auHasVcl) flushAccessUnit()
                auBuffer.write(b, offset, nalLen)
                auHasVcl = true
                if (nalType in 16..21) auIsKeyFrame = true
            }
            else -> auBuffer.write(b, offset, nalLen) // SEI etc.
        }
    }

    private fun flushAccessUnit() {
        if (auHasVcl && auBuffer.size > 0 && codecConfigSent) {
            val ptsUs = (frameCounter++) * 8_333L
            val flags = if (auIsKeyFrame) MediaCodec.BUFFER_FLAG_KEY_FRAME else 0
            decoder.submitAccessUnit(auBuffer.data, ptsUs, flags, auBuffer.size)
        }
        auBuffer.reset()
        auHasVcl = false
        auIsKeyFrame = false
    }

    private companion object { const val MAX_BUFFER = 32 shl 20 }
}

private class RtpHevcDepacketizer(
    private val decoder: VideoDecoderSurface,
    private val onKeyframeRequest: (() -> Unit)? = null,
    private val ordered: Boolean = false,
    private val onNack: ((baseSeq: Int, bits: Long) -> Unit)? = null,
) {
    private val auBuffer = ByteVec(262_144)
    private val configBuffer = ByteVec(1024)
    private val tmpNalBuffer = ByteVec(2048)
    private var codecConfigSent = false
    private var inFragmentedNal = false
    private var lastSeq = -1
    /** RTP timestamp of the last packet (all packets of one frame share it). */
    private var lastTs = 0
    /** Parameter sets collected so far for the next CODEC_CONFIG, in order: 1 VPS, 2 +SPS, 3 +PPS. */
    private var configStage = 0
    private var lostPackets = 0L
    private var lossEvents = 0L
    private var retransmitRequests = 0L
    private var packets = 0L
    private var statsAtMs = android.os.SystemClock.uptimeMillis()

    /** Every 5 s: how much of the stream Wi-Fi lost (each unrecovered loss = freeze until keyframe). */
    private fun logStats() {
        packets++
        val now = android.os.SystemClock.uptimeMillis()
        if (now - statsAtMs < 5_000) return
        if (reorder.duplicates > 0) {
            android.util.Log.i("SlateLinkVideo", "Ignored ${reorder.duplicates} duplicate/late video packets in ${(now - statsAtMs) / 1000} s")
            reorder.duplicates = 0
        }
        if (retransmitRequests > 0) {
            android.util.Log.i("SlateLinkVideo", "Requested $retransmitRequests video packet retransmissions in ${(now - statsAtMs) / 1000} s")
        }
        if (lossEvents > 0) {
            android.util.Log.w("SlateLinkVideo", "Wi-Fi video loss: $lossEvents unrecovered losses, $lostPackets of " +
                "${packets + lostPackets} packets in ${(now - statsAtMs) / 1000} s; frozen frames so far ${decoder.frozenFrames}")
        }
        packets = 0; lostPackets = 0; lossEvents = 0; retransmitRequests = 0; statsAtMs = now
    }
    private var framePtsUs = 0L
    private var prevFrameTs = -1
    private var auIsKeyFrame = false
    /** After a loss: the rest of the current frame is incomplete; skip up to its last packet. */
    private var skipUntilAuEnd = false

    // Reorder slot in front of the depacketizer (see RtpReorder): swapped or duplicated Wi-Fi
    // packets no longer count as loss, and short losses are repaired by NACK.
    private val reorder = RtpReorder(
        deliver = ::processPacket,
        onMissing = { baseSeq, bits ->
            retransmitRequests++
            onNack?.invoke(baseSeq, bits)
        },
    )

    fun hasHeld(): Boolean = reorder.hasHeld()

    fun flushExpired() = reorder.flushExpired()

    fun pushRtpPacket(buf: ByteArray, len: Int) {
        if (len < 14 || ((buf[0].toInt() ushr 6) and 0x03) != 2) return
        if (ordered) processPacket(buf, len) else reorder.push(buf, len)
    }

    private fun processPacket(buf: ByteArray, len: Int) {

        val hasPadding = (buf[0].toInt() and 0x20) != 0
        val hasExt = (buf[0].toInt() and 0x10) != 0
        val csrcCount = buf[0].toInt() and 0x0F
        val marker = (buf[1].toInt() and 0x80) != 0
        val seq = ((buf[2].toInt() and 0xFF) shl 8) or (buf[3].toInt() and 0xFF)
        val ts = ((buf[4].toInt() and 0xFF) shl 24) or ((buf[5].toInt() and 0xFF) shl 16) or
            ((buf[6].toInt() and 0xFF) shl 8) or (buf[7].toInt() and 0xFF)
        val prevTs = lastTs
        lastTs = ts

        if (lastSeq >= 0 && ((lastSeq + 1) and 0xFFFF) != seq) {
            val gap = (seq - lastSeq - 1) and 0xFFFF
            if (gap < 1000) { // a bigger jump is the PC restarting the stream, not Wi-Fi loss
                lostPackets += gap
                lossEvents++
            }
            // Packet loss: drop the partial frame AND wait for the next keyframe. Decoding the
            // following P-frames without the lost data is exactly what produces ghost trails.
            auBuffer.reset()
            configBuffer.reset() // a VPS/SPS/PPS set cut by the loss must not mix with the next
            configStage = 0
            inFragmentedNal = false
            auIsKeyFrame = false
            // The packets after the gap may be the middle of a frame (even a keyframe with
            // slices missing): drop everything up to the frame's last packet (RTP marker),
            // unless this packet visibly starts a new frame (new timestamp, and it opens with an
            // access-unit delimiter or VPS): then the loss ended exactly at a frame boundary and
            // this frame (possibly the keyframe that fixes everything) is complete.
            skipUntilAuEnd = !(ts != prevTs && startsAccessUnit(buf, len))
            decoder.resetStream()
            onKeyframeRequest?.invoke()
        } else if (!codecConfigSent) {
            // Stream joined mid-GOP before seeing VPS/SPS/PPS: ask host for an immediate IDR.
            onKeyframeRequest?.invoke()
        }
        lastSeq = seq
        logStats()
        if (skipUntilAuEnd) {
            if (marker) skipUntilAuEnd = false // the next packet starts a fresh frame
            return
        }

        var offset = 12 + csrcCount * 4
        var end = len
        if (hasPadding && end > offset) {
            end -= (buf[end - 1].toInt() and 0xFF)
        }
        if (hasExt && offset + 4 <= end) {
            val extWords = ((buf[offset + 2].toInt() and 0xFF) shl 8) or (buf[offset + 3].toInt() and 0xFF)
            offset += 4 + extWords * 4
        }
        if (offset + 2 >= end) return

        val hdr0 = buf[offset].toInt() and 0xFF
        val hdr1 = buf[offset + 1].toInt() and 0xFF
        val nalType = (hdr0 ushr 1) and 0x3F

        when (nalType) {
            in 0..47 -> {
                appendNal(buf, offset, end - offset, nalType)
                inFragmentedNal = false
            }
            48 -> { // Aggregation Packet (AP)
                var pos = offset + 2
                while (pos + 2 < end) {
                    val nalSize = ((buf[pos].toInt() and 0xFF) shl 8) or (buf[pos + 1].toInt() and 0xFF)
                    pos += 2
                    if (nalSize <= 0 || pos + nalSize > end) break
                    val subType = (buf[pos].toInt() ushr 1) and 0x3F
                    appendNal(buf, pos, nalSize, subType)
                    pos += nalSize
                }
                inFragmentedNal = false
            }
            49 -> { // Fragmentation Unit (FU)
                if (offset + 3 >= end) return
                val fuHeader = buf[offset + 2].toInt() and 0xFF
                val startBit = (fuHeader and 0x80) != 0
                val endBit = (fuHeader and 0x40) != 0
                val fuType = fuHeader and 0x3F

                if (startBit) {
                    val reconstructedHdr0 = (hdr0 and 0x81) or (fuType shl 1)
                    if (fuType in 32..34) { // fragmented parameter set (never seen in practice)
                        tmpNalBuffer.reset()
                        tmpNalBuffer.write(reconstructedHdr0)
                        tmpNalBuffer.write(hdr1)
                        tmpNalBuffer.write(buf, offset + 3, end - (offset + 3))
                        appendNal(tmpNalBuffer.data, 0, tmpNalBuffer.size, fuType)
                    } else {
                        // Slice data: straight into the access unit (no allocation per frame part).
                        writeStartCode(auBuffer)
                        auBuffer.write(reconstructedHdr0)
                        auBuffer.write(hdr1)
                        auBuffer.write(buf, offset + 3, end - (offset + 3))
                        if (fuType in 16..21) auIsKeyFrame = true
                    }
                    inFragmentedNal = !endBit
                } else if (inFragmentedNal) {
                    auBuffer.write(buf, offset + 3, end - (offset + 3))
                    if (endBit) inFragmentedNal = false
                }
            }
        }

        if (marker && !codecConfigSent) {
            // Joined mid-stream: until the decoder is configured, each frame boundary drops
            // what was collected, so pre-join slices never get glued onto the first keyframe.
            auBuffer.reset()
            auIsKeyFrame = false
            inFragmentedNal = false
        }
        if (marker && auBuffer.size > 0 && !inFragmentedNal && codecConfigSent) {
            val ptsUs = nextFramePtsUs(ts)
            val flags = if (auIsKeyFrame) MediaCodec.BUFFER_FLAG_KEY_FRAME else 0
            decoder.submitAccessUnit(auBuffer.data, ptsUs, flags, auBuffer.size)
            auBuffer.reset()
            auIsKeyFrame = false
        }
    }

    /**
     * Presentation time from the real RTP 90 kHz timestamp instead of assuming 120 fps. Real
     * cadence keeps decoder latency/statistics and frame ordering accurate at 60, 90 or 120 Hz.
     */
    private fun nextFramePtsUs(ts: Int): Long {
        val prev = prevFrameTs
        if (prev >= 0) {
            val delta = (ts.toLong() - prev.toLong()) and 0xFFFF_FFFFL
            framePtsUs += when {
                // Normal frame spacing is 750..3000 ticks (8.3..33 ms); tolerate up to 5 s.
                delta in 1..450_000L -> (delta * 1000L + 45L) / 90L
                else -> 16_667L // duplicate timestamp / stream jump: keep PTS strictly advancing
            }
        }
        prevFrameTs = ts
        return framePtsUs
    }

    /** First NAL of this RTP packet is an AUD (35) or VPS (32): the start of an access unit. */
    private fun startsAccessUnit(buf: ByteArray, len: Int): Boolean {
        val csrc = buf[0].toInt() and 0x0F
        var off = 12 + csrc * 4
        if ((buf[0].toInt() and 0x10) != 0 && off + 4 <= len) {
            off += 4 + (((buf[off + 2].toInt() and 0xFF) shl 8) or (buf[off + 3].toInt() and 0xFF)) * 4
        }
        if (off + 2 >= len) return false
        var type = (buf[off].toInt() ushr 1) and 0x3F
        if (type == 48 && off + 4 < len) type = (buf[off + 4].toInt() ushr 1) and 0x3F // AP: its first NAL
        if (type == 49 && off + 2 < len) { // FU: only its start fragment opens a NAL
            val fu = buf[off + 2].toInt() and 0xFF
            type = if ((fu and 0x80) != 0) fu and 0x3F else -1
        }
        return type == 35 || type == 32
    }

    private fun appendNal(data: ByteArray, offset: Int, length: Int, type: Int) {
        if (type in 32..34) {
            // Only a complete VPS -> SPS -> PPS run in order becomes a CODEC_CONFIG: joining or
            // losing packets mid-run must never configure the decoder with a partial set.
            configStage = when {
                type == 32 -> { configBuffer.reset(); 1 }
                type == 33 && configStage == 1 -> 2
                type == 34 && configStage == 2 -> 3
                else -> { configBuffer.reset(); 0 }
            }
            if (configStage > 0) {
                writeStartCode(configBuffer)
                configBuffer.write(data, offset, length)
            }
            if (configStage == 3) {
                configStage = 0
                decoder.submitAccessUnit(
                    configBuffer.data,
                    0L,
                    MediaCodec.BUFFER_FLAG_CODEC_CONFIG,
                    configBuffer.size,
                )
                codecConfigSent = true
            }
            // Keep the parameter sets in the access unit as well: the decoder is configured with
            // csd-0, but Samsung's Qualcomm decoder only starts cleanly when the keyframe that
            // follows also carries VPS/SPS/PPS in-band.
        }

        writeStartCode(auBuffer)
        auBuffer.write(data, offset, length)
        if (type in 16..21) auIsKeyFrame = true
    }

    private fun writeStartCode(out: ByteVec) {
        out.write(0)
        out.write(0)
        out.write(0)
        out.write(1)
    }
}
