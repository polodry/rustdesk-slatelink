package dev.slatelink.s9

import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaCodecList
import android.media.MediaFormat
import android.os.Build
import android.util.Log
import android.view.Surface
import java.io.ByteArrayOutputStream
import java.nio.ByteBuffer
import java.util.Arrays
import java.util.concurrent.ArrayBlockingQueue
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Hardware MediaCodec low-latency HEVC decoder for the Galaxy Tab S9.
 *
 * Integrity rules (these are what prevent "ghost / shadow" artifacts):
 *  - An access unit is never silently dropped. Inter (P) frames reference the previous frame,
 *    so losing one corrupts every following frame until the next keyframe.
 *  - If frames must be skipped (decoder overloaded, oversized unit, codec error), everything
 *    is discarded until the next keyframe, so the picture freezes briefly but stays clean.
 *  - On a codec error the decoder is recreated on the same Surface instead of stopping forever.
 */
class VideoDecoderSurface(
    private val surface: Surface,
    private val width: Int = 2560,
    private val height: Int = 1600,
    private val refreshHz: Int = 120,
    private val mimeType: String = MediaFormat.MIMETYPE_VIDEO_HEVC,
    private val onVideoSizeChanged: ((Int, Int) -> Unit)? = null,
    private val onKeyframeRequest: (() -> Unit)? = null,
    private val onKeyframeAccepted: (() -> Unit)? = null,
) {
    private class AccessUnit(
        var data: ByteArray,
        var len: Int = 0,
        var ptsUs: Long = 0L,
        var flags: Int = 0,
    )

    private val running = AtomicBoolean(false)
    // Small on purpose: a stall must never pile up stale frames (8 = ~66 ms at 120 fps). A
    // keyframe supersedes everything still queued, so it flushes the backlog (see submit).
    // Room for a decoder start-up (~70-150 ms of frames at 120 fps); once the decoder runs, more
    // than QUEUE_FRAMES waiting counts as falling behind (see enqueue).
    private val queue = ArrayBlockingQueue<AccessUnit>(32)
    /** The codec is configured and started (until then frames may queue past QUEUE_FRAMES). */
    @Volatile private var codecReady = false
    // Pool reusable frame buffers so 120 Hz streaming doesn't allocate/GC megabytes per second.
    private val freeUnits = ArrayBlockingQueue<AccessUnit>(40) // >= queue capacity: every unit can be recycled
    private var worker: Thread? = null

    @Volatile private var codecConfig: ByteArray? = null
    @Volatile private var waitForKeyframe = true
    @Volatile private var waitSinceNs = 0L
    @Volatile private var codecHealthy = true
    @Volatile private var forceDefaultDecoder = false
    /** The current codec is the low-latency one (only its failures count toward the fallback). */
    @Volatile private var usingLowLatency = false
    /** Low-latency decoder runs that ended without ever showing a frame, back to back. */
    private var lowLatencyFailures = 0
    private var inputUnits = 0L
    @Volatile private var decodedFrames = 0L
    /** Frames skipped while waiting for a keyframe (each = one frame the picture stood still). */
    @Volatile var frozenFrames = 0L

    // Decode-latency measurement: input time per presentation timestamp slot.
    private val inputTimes = LongArray(512)
    private val latSamplesNs = LongArray(320)
    private var latSumNs = 0L
    private var latMaxNs = 0L
    private var latCount = 0

    fun start() {
        if (running.getAndSet(true)) return
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            runCatching {
                surface.setFrameRate(refreshHz.toFloat(), Surface.FRAME_RATE_COMPATIBILITY_FIXED_SOURCE)
            }
        }
        worker = Thread({ runDecoderLoop() }, "SlateLink-Decoder").apply {
            isDaemon = true
            priority = Thread.MAX_PRIORITY
            start()
        }
    }

    /** Called from the network thread. Never blocks: reuses pooled buffers and requests an IDR on overflow. */
    fun submitAccessUnit(
        nalUnit: ByteArray,
        presentationTimeUs: Long,
        flags: Int = 0,
        length: Int = nalUnit.size,
    ) {
        if (!running.get() || length <= 0) return
        val isConfig = (flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG) != 0
        val isKey = (flags and MediaCodec.BUFFER_FLAG_KEY_FRAME) != 0

        if (isConfig) {
            val prev = codecConfig
            if (prev == null || prev.size != length || !buffersEqual(prev, nalUnit, length)) {
                // The decoder is about to be recreated: frames may queue past QUEUE_FRAMES
                // until it runs again (or the new stream's keyframe would be flushed). All of
                // this before publishing the new config, so the decoder thread never starts the
                // new codec and then sees it marked not-ready or its first frames cleared.
                codecReady = false
                waitForKeyframe = true
                waitSinceNs = System.nanoTime()
                clearQueue()
                codecConfig = nalUnit.copyOf(length)
            }
            return // fed to the codec right before the keyframe it belongs to
        }
        if (waitForKeyframe) {
            if (!isKey) {
                frozenFrames++ // picture frozen: waiting for a keyframe after a loss/reset
                val now = System.nanoTime()
                if (waitSinceNs == 0L) waitSinceNs = now
                else if (now - waitSinceNs > 35_000_000L) {
                    waitSinceNs = now
                    onKeyframeRequest?.invoke()
                }
                return
            }
            waitForKeyframe = false
            waitSinceNs = 0L
        }
        if (isKey) onKeyframeAccepted?.invoke()
        val unit = acquireUnit(length).apply {
            System.arraycopy(nalUnit, 0, data, 0, length)
            len = length
            ptsUs = presentationTimeUs
            this.flags = flags
        }
        if (isKey && queue.isNotEmpty()) {
            // Everything still waiting is older than this self-contained picture: skip it.
            clearQueue()
        }
        // Full queue: give the decoder one more frame interval before declaring it overloaded
        // (a brief codec/SurfaceFlinger hiccup used to drop into a freeze until the next keyframe).
        if (!enqueue(unit)) {
            // Decoder can't keep up: flush stale frames cleanly and request an immediate IDR.
            clearQueue()
            if (isKey) {
                waitForKeyframe = false
                waitSinceNs = 0L
                if (!queue.offer(unit)) releaseUnit(unit)
            } else {
                releaseUnit(unit)
                waitForKeyframe = true
                waitSinceNs = System.nanoTime()
                Log.w(TAG, "Decoder backlog overflow; resyncing at next keyframe")
                onKeyframeRequest?.invoke()
            }
        }
    }

    /** Queue [unit] without blocking the video receive thread; overload falls back to a clean
     *  keyframe resync instead of stalling UDP draining. While the codec starts, the larger queue
     *  absorbs startup frames. */
    private fun enqueue(unit: AccessUnit): Boolean =
        (!codecReady || queue.size < QUEUE_FRAMES) && queue.offer(unit)

    private fun acquireUnit(minBytes: Int): AccessUnit {
        val recycled = freeUnits.poll()
        if (recycled != null) {
            if (recycled.data.size < minBytes) {
                recycled.data = ByteArray(maxOf(minBytes, recycled.data.size * 2))
            }
            return recycled
        }
        return AccessUnit(ByteArray(maxOf(minBytes, 65_536)))
    }

    private fun releaseUnit(unit: AccessUnit) {
        freeUnits.offer(unit)
    }

    private fun clearQueue() {
        while (true) {
            val stale = queue.poll() ?: break
            releaseUnit(stale)
        }
    }

    private fun buffersEqual(a: ByteArray, b: ByteArray, bLen: Int): Boolean {
        if (a.size != bLen) return false
        for (i in 0 until bLen) if (a[i] != b[i]) return false
        return true
    }

    private fun selectLowLatencyDecoder(w: Int, h: Int): String? {
        val infos = runCatching { MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos }.getOrNull() ?: return null
        for (info in infos) {
            if (info.isEncoder) continue
            if (info.isSoftwareOnly || info.name.startsWith("OMX.google.", true) || info.name.startsWith("c2.android.", true)) continue
            val caps = runCatching { info.getCapabilitiesForType(mimeType) }.getOrNull() ?: continue
            if (!caps.isFeatureSupported(MediaCodecInfo.CodecCapabilities.FEATURE_LowLatency)) continue
            val vcaps = caps.videoCapabilities
            if (vcaps != null && !vcaps.isSizeSupported(w, h)) continue
            return info.name
        }
        return null
    }

    private fun createCodec(config: ByteArray): MediaCodec {
        val parameterSets = splitHevcParameterSets(config)
        require(parameterSets.size == 3) { "Expected HEVC VPS/SPS/PPS, got ${parameterSets.size} parameter sets" }
        // Android requires HEVC codec-specific data as a single "csd-0" buffer holding
        // VPS + SPS + PPS in that order ("csd-1"/"csd-2" are only defined for AVC, not HEVC).
        val csd = buildHevcCsd(parameterSets)
        // Configure for the stream's real size (from its SPS). With a fixed guess, a portrait
        // stream (1600x2560) got landscape-sized buffers and was drawn squeezed into part of the
        // screen.
        val (w, h) = HevcSps.size(parameterSets[1]) ?: (width to height)
        fun configureAndStart(codecName: String?, lowLatencyKey: Boolean): MediaCodec {
            val format = MediaFormat.createVideoFormat(mimeType, w, h).apply {
                setInteger(MediaFormat.KEY_PRIORITY, 0) // real-time
                setInteger(MediaFormat.KEY_OPERATING_RATE, Short.MAX_VALUE.toInt())
                setInteger(MediaFormat.KEY_FRAME_RATE, refreshHz)
                // Samsung's Qualcomm decoder rejects standalone BUFFER_FLAG_CODEC_CONFIG input
                // buffers, so the parameter sets must arrive in the configure() format instead.
                setByteBuffer("csd-0", ByteBuffer.wrap(csd))
                // State what the host actually sends (BT.709, limited range, SDR) when unset.
                setInteger(MediaFormat.KEY_COLOR_STANDARD, MediaFormat.COLOR_STANDARD_BT709)
                setInteger(MediaFormat.KEY_COLOR_RANGE, MediaFormat.COLOR_RANGE_LIMITED)
                setInteger(MediaFormat.KEY_COLOR_TRANSFER, MediaFormat.COLOR_TRANSFER_SDR_VIDEO)
                // Only set KEY_LOW_LATENCY on a codec declaring FEATURE_LowLatency (e.g.
                // c2.qti.hevc.decoder.low_latency). Non-low-latency c2.qti.hevc.decoder holds inputs
                // when forced into low-latency mode.
                if (lowLatencyKey) {
                    setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
                    if (codecName?.startsWith("c2.qti.") == true) {
                        // Qualcomm's own switches (as Moonlight uses): low-latency mode, and output
                        // in decode order. The stream has no B-frames, but without a VUI reorder
                        // limit the decoder may otherwise hold a frame for reordering.
                        // Unsupported vendor keys are ignored by Codec2.
                        setInteger("vendor.qti-ext-dec-low-latency.enable", 1)
                        setInteger("vendor.qti-ext-dec-picture-order.enable", 1)
                    }
                }
            }
            val codec = if (codecName != null) {
                MediaCodec.createByCodecName(codecName)
            } else {
                MediaCodec.createDecoderByType(mimeType)
            }
            try {
                codec.configure(format, surface, null, 0)
                codec.start()
                return codec
            } catch (e: Exception) {
                runCatching { codec.release() }
                throw e
            }
        }

        val lowLatName = if (!forceDefaultDecoder) selectLowLatencyDecoder(w, h) else null
        val codec = if (lowLatName != null) {
            try {
                configureAndStart(lowLatName, lowLatencyKey = true).also { usingLowLatency = true }
            } catch (e: Exception) {
                Log.w(TAG, "Low-latency decoder $lowLatName failed ($e); falling back to default")
                forceDefaultDecoder = true
                usingLowLatency = false
                configureAndStart(null, lowLatencyKey = false)
            }
        } else {
            usingLowLatency = false
            configureAndStart(null, lowLatencyKey = false)
        }
        Log.i(
            TAG,
            "Decoder ${codec.name} configured: csd-0=${csd.size} B (VPS ${parameterSets[0].size} / " +
                "SPS ${parameterSets[1].size} / PPS ${parameterSets[2].size}), ${w}x$h@$refreshHz, " +
                "lowLatency=$usingLowLatency"
        )
        Log.i(TAG, "csd-0 hex: ${csd.joinToString("") { "%02x".format(it) }}")
        return codec
    }

    /** Concatenate VPS/SPS/PPS payloads (no start codes) into one Annex-B csd-0 buffer. */
    private fun buildHevcCsd(parameterSets: List<ByteArray>): ByteArray {
        val out = ByteArrayOutputStream(parameterSets.sumOf { it.size } + 12)
        for (ps in parameterSets) {
            out.write(0); out.write(0); out.write(0); out.write(1)
            out.write(ps, 0, ps.size)
        }
        return out.toByteArray()
    }

    private fun runDecoderLoop() {
        val info = MediaCodec.BufferInfo()
        while (running.get()) {
            val config = codecConfig
            if (config == null) {
                sleepQuietly(20)
                continue
            }
            codecReady = false // frames keep queueing (past QUEUE_FRAMES) while it starts
            val codec = try {
                createCodec(config)
            } catch (e: Exception) {
                Log.e(TAG, "Failed to create decoder; retrying", e)
                sleepQuietly(500)
                continue
            }
            // Only "ready" if the stream didn't change while this codec was being created (then
            // it's torn down right away and frames must keep queueing for the next one).
            codecReady = codecConfig === config
            codecHealthy = true
            inputUnits = 0L
            decodedFrames = 0L
            // Dedicated output thread: blocks on the decoder and renders each frame the instant
            // it is ready (no polling interval between "decoded" and "on screen").
            val outputActive = AtomicBoolean(true)
            val outThread = Thread({
                val outInfo = MediaCodec.BufferInfo()
                try {
                    while (outputActive.get()) drainOutput(codec, outInfo, 10_000, outputActive)
                } catch (e: Exception) {
                    if (outputActive.get()) {
                        Log.w(TAG, "Decoder output error", e)
                        codecHealthy = false
                    }
                }
            }, "SlateLink-DecoderOut").apply {
                priority = Thread.MAX_PRIORITY
                isDaemon = true
                start()
            }
            try {
                // A new VPS/SPS/PPS (PC changed the resolution / refresh of the virtual display)
                // ends this loop so the decoder is recreated for the new stream.
                while (running.get() && codecHealthy && codecConfig === config) {
                    val unit = queue.poll(20, TimeUnit.MILLISECONDS) ?: continue
                    // A resync started after this frame was queued (the network thread checked
                    // waitForKeyframe just before it was set): a P-frame now would reference a
                    // picture the decoder never got.
                    if (waitForKeyframe && (unit.flags and MediaCodec.BUFFER_FLAG_KEY_FRAME) == 0) {
                        releaseUnit(unit)
                        continue
                    }
                    val ok = queueInput(
                        codec, info, unit.data, unit.len, unit.ptsUs,
                        unit.flags and MediaCodec.BUFFER_FLAG_KEY_FRAME
                    )
                    releaseUnit(unit)
                    if (!ok) {
                        // Unit couldn't be submitted intact -> skip cleanly to next keyframe.
                        clearQueue()
                        waitForKeyframe = true
                        waitSinceNs = System.nanoTime()
                        onKeyframeRequest?.invoke()
                    }
                }
            } catch (e: Exception) {
                if (running.get()) Log.w(TAG, "Decoder error; recreating decoder", e)
            } finally {
                codecReady = false // being torn down: frames queue for the next codec
                outputActive.set(false)
                // The output thread checks outputActive at least every 10 ms (its dequeue
                // timeout): never stop/release the codec while it may still be inside it.
                // stop() may have interrupted this thread: clear that first, or join() would
                // throw at once and the codec be released under the output thread.
                val wasInterrupted = Thread.interrupted()
                val joinDeadline = System.nanoTime() + 400_000_000L
                while (outThread.isAlive) {
                    val left = (joinDeadline - System.nanoTime()) / 1_000_000L
                    if (left <= 0) break
                    try { outThread.join(left) } catch (_: InterruptedException) { }
                }
                if (wasInterrupted) Thread.currentThread().interrupt()
                runCatching { codec.stop() }
                runCatching { codec.release() }
            }
            // Give up on the low-latency decoder only when it itself is the problem: it ran on an
            // unchanged stream and never produced a frame, twice in a row. A new VPS/SPS/PPS, a
            // stop or reconnect, or an error after it has worked doesn't count.
            if (usingLowLatency && !forceDefaultDecoder && running.get() && codecConfig === config) {
                if (decodedFrames == 0L) {
                    lowLatencyFailures++
                    if (lowLatencyFailures >= 2) {
                        Log.w(TAG, "Low-latency decoder never produced a frame (twice); using the default decoder")
                        forceDefaultDecoder = true
                    }
                } else {
                    lowLatencyFailures = 0
                }
            }
            if (codecConfig === config) {
                // Codec error: resync on the next keyframe.
                clearQueue()
                waitForKeyframe = true
                waitSinceNs = System.nanoTime()
                onKeyframeRequest?.invoke()
            } // else: new stream parameters; the queue already starts with its keyframe, keep it
        }
    }

    /** Split Annex-B VPS/SPS/PPS into NAL payloads (start codes stripped). */
    private fun splitHevcParameterSets(data: ByteArray): List<ByteArray> {
        val found = mutableMapOf<Int, ByteArray>()
        var start = findStartCode(data, 0)
        while (start >= 0) {
            val codeSize = if (start + 3 < data.size && data[start + 2] == 0.toByte()) 4 else 3
            val nalStart = start + codeSize
            val next = findStartCode(data, nalStart)
            val nalEnd = if (next >= 0) next else data.size
            if (nalStart + 1 < nalEnd) {
                val type = (data[nalStart].toInt() ushr 1) and 0x3f
                if (type in 32..34) found[type] = data.copyOfRange(nalStart, nalEnd)
            }
            start = next
        }
        return listOfNotNull(found[32], found[33], found[34])
    }

    private fun findStartCode(data: ByteArray, from: Int): Int {
        var i = from
        while (i + 3 <= data.size) {
            if (data[i] == 0.toByte() && data[i + 1] == 0.toByte() &&
                (data[i + 2] == 1.toByte() || (i + 3 < data.size && data[i + 2] == 0.toByte() && data[i + 3] == 1.toByte()))
            ) return i
            i++
        }
        return -1
    }

    /** Waits (bounded) for an input buffer while still draining output, so we never drop a unit
     *  just because the codec was momentarily busy. */
    private fun queueInput(
        codec: MediaCodec,
        info: MediaCodec.BufferInfo,
        data: ByteArray,
        len: Int,
        ptsUs: Long,
        flags: Int,
    ): Boolean {
        val deadline = System.nanoTime() + 250_000_000L
        while (running.get() && System.nanoTime() < deadline) {
            val idx = codec.dequeueInputBuffer(5_000)
            if (idx >= 0) {
                val buf = codec.getInputBuffer(idx) ?: return false
                if (len > buf.capacity()) {
                    codec.queueInputBuffer(idx, 0, 0, 0L, 0)
                    Log.w(TAG, "Access unit $len B exceeds input buffer ${buf.capacity()} B")
                    return false
                }
                buf.clear()
                buf.put(data, 0, len)
                inputTimes[((ptsUs / 8_333L) and 511L).toInt()] = System.nanoTime()
                codec.queueInputBuffer(idx, 0, len, ptsUs, flags)
                if (inputUnits++ < 3L) {
                    Log.i(
                        TAG,
                        "AU $len B / buffer ${buf.capacity()} B, key=${(flags and MediaCodec.BUFFER_FLAG_KEY_FRAME) != 0}, " +
                            "nals=[${describeNals(data, len)}]"
                    )
                }
                return true
            }
        }
        return false
    }

    private fun drainOutput(codec: MediaCodec, info: MediaCodec.BufferInfo, timeoutUs: Long, active: AtomicBoolean) {
        while (active.get()) {
            val outIndex = codec.dequeueOutputBuffer(info, timeoutUs)
            when {
                outIndex >= 0 -> {
                    codec.releaseOutputBuffer(outIndex, true)
                    decodedFrames++
                    val t0 = inputTimes[((info.presentationTimeUs / 8_333L) and 511L).toInt()]
                    if (t0 != 0L) {
                        val d = System.nanoTime() - t0
                        latSumNs += d
                        if (latCount < latSamplesNs.size) latSamplesNs[latCount] = d
                        latCount++
                        if (d > latMaxNs) latMaxNs = d
                    }
                    if (decodedFrames == 1L || decodedFrames % 300L == 0L) {
                        val n = minOf(latCount, latSamplesNs.size)
                        val avg = if (latCount > 0) latSumNs / latCount / 1e6 else 0.0
                        val p95 = if (n > 0) {
                            Arrays.sort(latSamplesNs, 0, n)
                            latSamplesNs[(n - 1) * 95 / 100] / 1e6
                        } else 0.0
                        Log.i(TAG, "Decoded $decodedFrames frames; decode latency avg %.2f ms p95 %.2f ms max %.2f ms (frozen=%d)"
                            .format(avg, p95, latMaxNs / 1e6, frozenFrames))
                        latSumNs = 0L; latMaxNs = 0L; latCount = 0
                    }
                }
                outIndex == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED -> reportFormat(codec)
                else -> return // INFO_TRY_AGAIN_LATER (or deprecated buffers-changed)
            }
        }
    }

    private fun reportFormat(codec: MediaCodec) {
        runCatching {
            val fmt = codec.outputFormat
            val w = if (fmt.containsKey("crop-right") && fmt.containsKey("crop-left")) {
                fmt.getInteger("crop-right") - fmt.getInteger("crop-left") + 1
            } else fmt.getInteger(MediaFormat.KEY_WIDTH)
            val h = if (fmt.containsKey("crop-bottom") && fmt.containsKey("crop-top")) {
                fmt.getInteger("crop-bottom") - fmt.getInteger("crop-top") + 1
            } else fmt.getInteger(MediaFormat.KEY_HEIGHT)
            fun key(k: String) = if (fmt.containsKey(k)) fmt.getInteger(k).toString() else "-"
            Log.i(TAG, "Output colour: standard=${key(MediaFormat.KEY_COLOR_STANDARD)} " +
                "range=${key(MediaFormat.KEY_COLOR_RANGE)} transfer=${key(MediaFormat.KEY_COLOR_TRANSFER)}")
            if (w > 0 && h > 0) {
                Log.i(TAG, "Video size changed: ${w}x$h")
                onVideoSizeChanged?.invoke(w, h)
            }
        }
    }

    /** Called when the network stream reconnects: old references are meaningless now. */
    fun resetStream() {
        clearQueue()
        waitForKeyframe = true
        waitSinceNs = System.nanoTime()
    }

    fun stop() {
        if (!running.getAndSet(false)) return
        // Wake the decoder thread from its queue wait so it tears the codec down now: the
        // Surface is about to go away and must not be rendered to after this returns.
        worker?.let { runCatching { it.interrupt(); it.join(600) } }
        worker = null
        clearQueue()
    }

    private fun sleepQuietly(ms: Long) = runCatching { Thread.sleep(ms) }

    /** Compact ordered "35:3,32:23,33:45,..." description of the NALs inside one access unit. */
    private fun describeNals(data: ByteArray, size: Int): String {
        val parts = mutableListOf<String>()
        var i = 0
        while (i + 3 < size) {
            if (data[i] == 0.toByte() && data[i + 1] == 0.toByte() && data[i + 2] == 1.toByte()) {
                val nalStart = i + 3
                val type = (data[nalStart].toInt() ushr 1) and 0x3F
                var j = nalStart + 1
                while (j + 2 < size &&
                    !(data[j] == 0.toByte() && data[j + 1] == 0.toByte() && data[j + 2] == 1.toByte())
                ) j++
                val end = when {
                    j + 2 >= size -> size
                    // A 4-byte start code is seen here as "00 00 01"; the leading 00 is padding.
                    data[j - 1] == 0.toByte() -> j - 1
                    else -> j
                }
                parts.add("$type:${end - nalStart}")
                i = j
            } else i++
        }
        return parts.joinToString(",")
    }

    private companion object {
        const val TAG = "SlateLinkVideo"
        /** Frames that may wait for a running decoder before it counts as falling behind. */
        const val QUEUE_FRAMES = 8
    }
}
