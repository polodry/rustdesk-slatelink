package dev.slatelink.s9

/**
 * RTP reorder + short-loss recovery slot in front of the depacketizer (plain Kotlin, no
 * Android types).
 *
 * Wi-Fi occasionally swaps two packets, delivers one twice, or drops a few. Reordering is
 * held briefly ([waitNs]); after that a missing sequence is reported through [onMissing] so the
 * host can replay it from its packet cache (NACK) instead of the tablet freezing until the next
 * keyframe. Packets after the gap are held for up to [recoverNs] and delivered in order once
 * the retransmissions arrive. If recovery fails, the gap is passed through to [deliver] just as
 * before, so the depacketizer still drops the damaged frame cleanly and waits for a keyframe.
 */
class RtpReorder(
    private val slots: Int = 256,
    private val waitNs: Long = 5_000_000L, // reorder grace before asking for a retransmit
    private val recoverNs: Long = 150_000_000L, // how long a gap may wait for retransmitted packets
    private val retryNs: Long = 45_000_000L, // repeat NACK only after a Wi-Fi RTT has elapsed
    private val maxNackMissing: Int = MAX_DISTANCE, // above this, flush instead of NACK-storming
    private val playoutBudgetNs: (() -> Long)? = null,
    private val adaptiveRetry: Boolean = false,
    private val nanoTime: () -> Long = System::nanoTime,
    private val deliver: (buf: ByteArray, len: Int) -> Unit,
    private val onMissing: ((baseSeq: Int, bits: Long) -> Unit)? = null,
) {
    init {
        require(slots > 0) { "slots must be positive" }
        require(maxNackMissing > 0) { "maxNackMissing must be positive" }
    }

    private val held = Array(slots) { ByteArray(MAX_PACKET) }
    private val heldLen = IntArray(slots)
    private val heldSeq = IntArray(slots) { -1 }
    private val heldAtNs = LongArray(slots)
    // Direct-mapped index for held sequences: every held packet satisfies
    // 1 <= (seq - lastSeq) <= MAX_DISTANCE (192) <= 256, so (seq and 0xFF) is collision-free.
    private val seqToSlot = IntArray(SEQ_INDEX_SIZE) { -1 }
    private val freeSlots = IntArray(slots) { it }
    private var freeTop = slots
    private var heldCount = 0
    private var highest = -1
    private var oldest = -1
    private var sampleSeq = -1
    private var responseNs = retryNs
    private var lastNackNs = 0L
    private var nackedUntilSeq = -1
    private var hasNewGap = false
    private var newGapSinceNs = 0L
    private var lastSeq = -1
    private var source: Int? = null
    private var prevSource: Int? = null
    private var sourceSwitchedAtNs = 0L

    /** Duplicate / too-late packets dropped since the last read (the caller resets it). */
    var duplicates = 0

    fun push(buf: ByteArray, len: Int) {
        if (len < 4 || len > buf.size) return
        // A restarted sender may reuse a sequence in the late-packet window. Ignore brief
        // stragglers from the previous SSRC so one delayed UDP packet cannot wipe held state.
        if (len >= 12) {
            var id = 0
            for (i in 8..11) id = (id shl 8) or (buf[i].toInt() and 255)
            if (source != id) {
                val t = nanoTime()
                if (source != null && prevSource == id && t - sourceSwitchedAtNs < OLD_SOURCE_GRACE_NS) {
                    duplicates++
                    return
                }
                if (source != null) {
                    prevSource = source
                    sourceSwitchedAtNs = t
                }
                clearHeld()
                lastSeq = -1
                source = id
            }
        }
        val seq = seqOf(buf)
        if (lastSeq < 0) {
            forward(buf, len, seq)
            return
        }
        var diff = (seq - lastSeq - 1) and 0xFFFF
        if (adaptiveRetry && seq == sampleSeq) {
            // NACK-to-delivery time includes both network directions and host queueing.
            val elapsed = (nanoTime() - lastNackNs).coerceIn(1L, recoverNs)
            responseNs = (responseNs * 3 + elapsed) / 4
            sampleSeq = -1
        }
        if (diff == 0) {
            forward(buf, len, seq)
            drainHeld()
            return
        }
        if (diff >= 0x10000 - LATE_DISTANCE) {
            duplicates++ // late copy / duplicate: drop
            return
        }
        // A high-rate burst while waiting for an early gap can push `diff` past MAX_DISTANCE;
        // if `seq` continues the held run, flush oldest gaps instead of discarding held packets.
        if (diff >= MAX_DISTANCE && heldCount > 0) {
            val highSeq = maxHeldSeq()
            if (highSeq >= 0 && ((seq - highSeq - 1) and 0xFFFF) < MAX_DISTANCE) {
                while (heldCount > 0 && ((seq - lastSeq - 1) and 0xFFFF) >= MAX_DISTANCE) {
                    flushOneGap()
                }
                diff = (seq - lastSeq - 1) and 0xFFFF
                if (diff == 0) {
                    forward(buf, len, seq)
                    drainHeld()
                    return
                }
            }
        }
        if (diff >= MAX_DISTANCE) { // huge jump: the PC restarted the stream
            clearHeld()
            forward(buf, len, seq)
            return
        }
        if (len > MAX_PACKET) { // early but too big to hold: give up on the gap
            flushHeld(all = true)
            forward(buf, len, seq)
            return
        }
        if (slotOf(seq) >= 0) {
            duplicates++
            flushExpiredAt(nanoTime())
            return
        }
        if (heldCount >= slots) {
            flushHeld(all = false)
            val nowDiff = (seq - lastSeq - 1) and 0xFFFF
            when {
                nowDiff == 0 -> {
                    forward(buf, len, seq)
                    drainHeld()
                    return
                }
                nowDiff >= 0x10000 - LATE_DISTANCE -> {
                    duplicates++
                    return
                }
                nowDiff >= MAX_DISTANCE -> {
                    clearHeld()
                    forward(buf, len, seq)
                    return
                }
            }
        }
        if (freeTop > 0) {
            val slot = freeSlots[--freeTop]
            val t = nanoTime()
            System.arraycopy(buf, 0, held[slot], 0, len)
            heldLen[slot] = len
            heldSeq[slot] = seq
            heldAtNs[slot] = t
            seqToSlot[seq and SEQ_INDEX_MASK] = slot
            if (heldCount == 0 || ((seq - lastSeq) and 0xFFFF) > maxHeldDist()) highest = seq
            if (heldCount == 0) oldest = slot
            heldCount++
            if (nackedUntilSeq >= 0 && !hasNewGap) {
                val beyond = (seq - nackedUntilSeq) and 0xFFFF
                if (beyond in 1 until MAX_DISTANCE && hasMissingIn(nackedUntilSeq, seq)) {
                    hasNewGap = true
                    newGapSinceNs = t
                }
            }
            flushExpiredAt(t)
        }
    }

    private fun slotOf(seq: Int): Int {
        val s = seqToSlot[seq and SEQ_INDEX_MASK]
        return if (s >= 0 && heldSeq[s] == seq) s else -1
    }

    /** Packets are waiting for a missing one (the receive loop then wakes up within a few ms). */
    fun hasHeld(): Boolean = heldCount > 0

    /** Called by the receive loop every few ms while packets are held: retry NACKs, then give up. */
    fun flushExpired() {
        if (heldCount == 0) return
        flushExpiredAt(nanoTime())
    }

    private fun flushExpiredAt(now: Long) {
        val deadline = playoutBudgetNs?.invoke()?.coerceAtMost(recoverNs) ?: recoverNs
        while (heldCount > 0 && now - headGapSinceNs() >= deadline) {
            flushOneGap()
        }
        if (heldCount > 0) maybeNack(now, deadline)
    }

    private fun headGapSinceNs(): Long {
        if (oldest < 0) {
            for (i in heldSeq.indices) {
                if (heldSeq[i] >= 0 && (oldest < 0 || heldAtNs[i] - heldAtNs[oldest] < 0L)) oldest = i
            }
        }
        return heldAtNs[oldest]
    }

    // Removal is always in sequence order, so highest stays valid until the last release.
    private fun maxHeldDist() = if (heldCount == 0) 0 else (highest - lastSeq) and 0xFFFF
    private fun maxHeldSeq() = if (heldCount == 0) -1 else highest

    private fun hasMissingIn(startSeq: Int, endSeq: Int): Boolean {
        val count = (endSeq - startSeq) and 0xFFFF
        if (count == 0 || count > MAX_DISTANCE) return false
        for (i in 0 until count) {
            if (slotOf((startSeq + i) and 0xFFFF) < 0) return true
        }
        return false
    }

    private fun emitNacks(cb: (Int, Long) -> Unit, startSeq: Int, count: Int) {
        var chunkStart = 0
        while (chunkStart < count) {
            val chunkEnd = minOf(chunkStart + 64, count)
            var bits = 0L
            for (i in chunkStart until chunkEnd) {
                val s = (startSeq + i) and 0xFFFF
                if (slotOf(s) < 0) bits = bits or (1L shl (i - chunkStart))
            }
            if (bits != 0L) cb((startSeq + chunkStart) and 0xFFFF, bits)
            chunkStart += 64
        }
    }

    private fun maybeNack(now: Long, deadline: Long) {
        val cb = onMissing ?: return
        val maxDist = maxHeldDist()
        if (maxDist <= 1) return
        val base = (lastSeq + 1) and 0xFFFF
        val highSeq = (lastSeq + maxDist) and 0xFFFF

        val age = now - headGapSinceNs()
        if (age < waitNs) return
        // Every held sequence is distinct and inside the window. Abandon the entire
        // blackout before emitting any retries for fragments the decoder has discarded.
        if (maxDist - heldCount > maxNackMissing) {
            flushHeld(all = true)
            return
        }
        val first = nackedUntilSeq < 0
        val interval = if (adaptiveRetry) maxOf(retryNs, responseNs * 3 / 2) else retryNs
        val canRetry = !adaptiveRetry || deadline - age > responseNs
        if (first || (canRetry && now - lastNackNs >= interval)) {
            sampleSeq = if (adaptiveRetry && first) base else -1
            lastNackNs = now
            nackedUntilSeq = highSeq
            hasNewGap = false
            emitNacks(cb, base, maxDist - 1)
            return
        }

        // Between retries, NACK newly discovered gaps beyond `nackedUntilSeq` once their own
        // reorder grace (`waitNs`) has elapsed, without re-NACKing older gaps early.
        if (nackedUntilSeq >= 0 && hasNewGap && now - newGapSinceNs >= waitNs) {
            val extraCount = (highSeq - nackedUntilSeq) and 0xFFFF
            if (extraCount in 1..MAX_DISTANCE) {
                emitNacks(cb, nackedUntilSeq, extraCount)
                nackedUntilSeq = highSeq
            }
            hasNewGap = false
        }
    }

    private fun forward(buf: ByteArray, len: Int, seq: Int) {
        if (sampleSeq == seq) sampleSeq = -1
        lastSeq = seq
        deliver(buf, len)
    }

    private fun syncNackStateAfterAdvance() {
        if (heldCount == 0) {
            nackedUntilSeq = -1
            hasNewGap = false
            return
        }
        if (nackedUntilSeq >= 0) {
            val remaining = (nackedUntilSeq - lastSeq - 1) and 0xFFFF
            if (remaining == 0 || remaining >= 0x8000) {
                nackedUntilSeq = -1
                hasNewGap = false
            }
        }
    }

    /** Feed held packets that are now next in line. */
    private fun drainHeld() {
        while (heldCount > 0) {
            val slot = slotOf((lastSeq + 1) and 0xFFFF)
            if (slot < 0) break
            release(slot)
        }
        syncNackStateAfterAdvance()
    }

    /** Release the lowest-sequence held packet (giving up on the head gap) and drain contiguous. */
    private fun flushOneGap() {
        var best = -1
        var bestDist = Int.MAX_VALUE
        for (i in 0 until slots) {
            if (heldSeq[i] < 0) continue
            val d = (heldSeq[i] - lastSeq) and 0xFFFF
            if (d < bestDist) { bestDist = d; best = i }
        }
        if (best < 0) return
        release(best)
        drainHeld()
    }

    /** Deliver held packets in sequence order, exposing any remaining gaps to [deliver]. */
    private fun flushHeld(all: Boolean = false) {
        while (heldCount > 0) {
            flushOneGap()
            if (!all && heldCount < slots) return
        }
    }

    private fun release(slot: Int) {
        val seq = heldSeq[slot]
        val len = heldLen[slot]
        if (oldest == slot) oldest = -1
        heldSeq[slot] = -1
        seqToSlot[seq and SEQ_INDEX_MASK] = -1
        heldCount--
        if (heldCount == 0) {
            nackedUntilSeq = -1
            hasNewGap = false
        }
        forward(held[slot], len, seq)
        freeSlots[freeTop++] = slot
    }

    private fun clearHeld() {
        oldest = -1
        sampleSeq = -1
        responseNs = retryNs
        if (heldCount > 0) {
            heldSeq.fill(-1)
            seqToSlot.fill(-1)
            for (i in 0 until slots) freeSlots[i] = i
            freeTop = slots
            heldCount = 0
        }
        nackedUntilSeq = -1
        hasNewGap = false
    }

    companion object {
        const val MAX_PACKET = 2048
        /** Largest forward gap worth holding/NACKing instead of falling back to a keyframe. */
        const val MAX_DISTANCE = 192
        private const val SEQ_INDEX_SIZE = 256
        private const val SEQ_INDEX_MASK = SEQ_INDEX_SIZE - 1
        /** Packets this far behind are stale copies/old retransmits, never a stream restart. */
        const val LATE_DISTANCE = 4096
        /** Ignore delayed stragglers from the previous SSRC for this long after a stream restart. */
        const val OLD_SOURCE_GRACE_NS = 2_000_000_000L
        fun seqOf(buf: ByteArray): Int = ((buf[2].toInt() and 0xFF) shl 8) or (buf[3].toInt() and 0xFF)
    }
}
