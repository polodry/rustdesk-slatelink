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
        while (heldCount > 0 && now - headGapSinceNs() >= recoverNs) {
            flushOneGap()
        }
        if (heldCount > 0) maybeNack(now)
    }

    private fun headGapSinceNs(): Long {
        var found = false
        var earliest = 0L
        for (i in 0 until slots) {
            if (heldSeq[i] >= 0 && (!found || heldAtNs[i] - earliest < 0L)) {
                earliest = heldAtNs[i]
                found = true
            }
        }
        return earliest
    }

    private fun maxHeldDist(): Int {
        var maxDist = 0
        for (i in 0 until slots) {
            val s = heldSeq[i]
            if (s >= 0) {
                val d = (s - lastSeq) and 0xFFFF
                if (d > maxDist && d <= MAX_DISTANCE) maxDist = d
            }
        }
        return maxDist
    }

    private fun maxHeldSeq(): Int {
        val d = maxHeldDist()
        return if (d > 0) (lastSeq + d) and 0xFFFF else -1
    }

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

    private fun missingCount(startSeq: Int, count: Int): Int {
        var missing = 0
        for (i in 0 until count) {
            if (slotOf((startSeq + i) and 0xFFFF) < 0) missing++
        }
        return missing
    }

    private fun maybeNack(now: Long) {
        val cb = onMissing ?: return
        val maxDist = maxHeldDist()
        if (maxDist <= 1) return
        val base = (lastSeq + 1) and 0xFFFF
        val highSeq = (lastSeq + maxDist) and 0xFFFF

        // Full NACK / retry pass for all missing sequences below the highest held packet.
        val dueFull = if (nackedUntilSeq < 0) {
            now - headGapSinceNs() >= waitNs
        } else {
            now - lastNackNs >= retryNs
        }
        if (dueFull) {
            if (missingCount(base, maxDist - 1) > maxNackMissing) {
                // Catastrophic dropout: retransmitting dozens of packets floods a congested Wi-Fi
                // link worse than a single fresh keyframe (or audio concealment). Flush the
                // unrecoverable head gap(s) immediately instead of stalling for recoverNs.
                while (heldCount > 0) {
                    val md = maxHeldDist()
                    if (md <= 1 || missingCount((lastSeq + 1) and 0xFFFF, md - 1) <= maxNackMissing) break
                    flushOneGap()
                }
                return
            }
            lastNackNs = now
            nackedUntilSeq = highSeq
            hasNewGap = false
            emitNacks(cb, base, maxDist - 1)
            return
        }

        // Between retries, NACK newly discovered gaps beyond `nackedUntilSeq` once their own
        // reorder grace (`waitNs`) has elapsed, without re-NACKing older gaps early.
        if (nackedUntilSeq >= 0 && hasNewGap && now - newGapSinceNs >= waitNs) {
            if (missingCount(base, maxDist - 1) <= maxNackMissing) {
                val extraCount = (highSeq - nackedUntilSeq) and 0xFFFF
                if (extraCount in 1..MAX_DISTANCE) {
                    emitNacks(cb, nackedUntilSeq, extraCount)
                    nackedUntilSeq = highSeq
                }
            }
            hasNewGap = false
        }
    }

    private fun forward(buf: ByteArray, len: Int, seq: Int) {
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
