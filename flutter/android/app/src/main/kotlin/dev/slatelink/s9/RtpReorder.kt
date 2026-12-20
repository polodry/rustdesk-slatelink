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
    private val waitNs: Long = 3_000_000L, // reorder grace before asking for a retransmit
    private val recoverNs: Long = 100_000_000L, // how long a gap may wait for retransmitted packets
    private val retryNs: Long = 20_000_000L, // repeat NACK if the request or reply was lost
    private val nanoTime: () -> Long = System::nanoTime,
    private val deliver: (buf: ByteArray, len: Int) -> Unit,
    private val onMissing: ((baseSeq: Int, bits: Long) -> Unit)? = null,
) {
    private val held = Array(slots) { ByteArray(MAX_PACKET) }
    private val heldLen = IntArray(slots)
    private val heldSeq = IntArray(slots) { -1 }
    private var heldCount = 0
    private var heldSinceNs = 0L
    private var lastNackNs = 0L
    private var lastSeq = -1
    private var source: Int? = null

    /** Duplicate / too-late packets dropped since the last read (the caller resets it). */
    var duplicates = 0

    fun push(buf: ByteArray, len: Int) {
        if (len < 4) return
        // A restarted sender may reuse a sequence in the late-packet window.
        if (len >= 12) {
            var id = 0
            for (i in 8..11) id = (id shl 8) or (buf[i].toInt() and 255)
            if (source != id) {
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
        val diff = (seq - lastSeq - 1) and 0xFFFF
        when {
            diff == 0 -> {
                forward(buf, len, seq)
                drainHeld()
            }
            diff >= 0x10000 - LATE_DISTANCE -> duplicates++ // late copy / duplicate: drop
            diff < MAX_DISTANCE && len <= MAX_PACKET -> {
                if (heldCount >= slots) flushHeld(all = true)
                val nowDiff = (seq - lastSeq - 1) and 0xFFFF
                when {
                    nowDiff == 0 -> {
                        forward(buf, len, seq)
                        drainHeld()
                    }
                    nowDiff >= 0x10000 - LATE_DISTANCE -> duplicates++
                    nowDiff < MAX_DISTANCE -> {
                        if (heldSeq.indexOf(seq) < 0) {
                            val slot = heldSeq.indexOf(-1)
                            if (slot >= 0) {
                                val now = nanoTime()
                                if (heldCount == 0) {
                                    heldSinceNs = now
                                    lastNackNs = 0L
                                }
                                System.arraycopy(buf, 0, held[slot], 0, len)
                                heldLen[slot] = len
                                heldSeq[slot] = seq
                                heldCount++
                                val t = nanoTime()
                                if (t - heldSinceNs >= recoverNs) flushHeld(all = true)
                                else maybeNack(t)
                            }
                        }
                    }
                    else -> { // huge jump right after a flush: treat as a fresh stream
                        clearHeld()
                        forward(buf, len, seq)
                    }
                }
            }
            diff < MAX_DISTANCE -> { // early but too big to hold: give up on the gap
                flushHeld(all = true)
                forward(buf, len, seq)
            }
            else -> { // huge jump: the PC restarted the stream
                clearHeld()
                forward(buf, len, seq)
            }
        }
    }

    /** Packets are waiting for a missing one (the receive loop then wakes up within a few ms). */
    fun hasHeld(): Boolean = heldCount > 0

    /** Called by the receive loop every few ms while packets are held: retry NACKs, then give up. */
    fun flushExpired() {
        if (heldCount == 0) return
        val now = nanoTime()
        if (now - heldSinceNs >= recoverNs) flushHeld(all = true) else maybeNack(now)
    }

    private fun maybeNack(now: Long) {
        val cb = onMissing ?: return
        if (now - heldSinceNs < waitNs) return
        if (lastNackNs != 0L && now - lastNackNs < retryNs) return
        lastNackNs = now
        // The earliest held packet bounds the gap we know about. Missing sequences below it are
        // checked against the held slots: everything in between that isn't held was lost.
        var maxDist = 0
        for (i in 0 until slots) {
            val s = heldSeq[i]
            if (s >= 0) {
                val d = (s - lastSeq) and 0xFFFF
                if (d > maxDist && d < MAX_DISTANCE) maxDist = d
            }
        }
        if (maxDist <= 1) return
        val base = (lastSeq + 1) and 0xFFFF
        // One NACK frame carries 64 bits; larger gaps are sent as consecutive chunks.
        var chunkStart = 0
        val count = maxDist - 1
        while (chunkStart < count) {
            val chunkEnd = minOf(chunkStart + 64, count)
            var bits = 0L
            for (i in chunkStart until chunkEnd) {
                val s = (base + i) and 0xFFFF
                if (heldSeq.indexOf(s) < 0) bits = bits or (1L shl (i - chunkStart))
            }
            if (bits != 0L) cb((base + chunkStart) and 0xFFFF, bits)
            chunkStart += 64
        }
    }

    private fun forward(buf: ByteArray, len: Int, seq: Int) {
        lastSeq = seq
        deliver(buf, len)
    }

    /** Feed held packets that are now next in line. */
    private fun drainHeld() {
        while (heldCount > 0) {
            val slot = heldSeq.indexOf((lastSeq + 1) and 0xFFFF)
            if (slot < 0) return
            release(slot)
        }
    }

    /** Deliver held packets in sequence order, exposing any remaining gaps to [deliver]. */
    private fun flushHeld(all: Boolean = false) {
        while (heldCount > 0) {
            var best = -1
            var bestDist = Int.MAX_VALUE
            for (i in 0 until slots) {
                if (heldSeq[i] < 0) continue
                val d = (heldSeq[i] - lastSeq) and 0xFFFF
                if (d < bestDist) { bestDist = d; best = i }
            }
            if (best < 0) break
            release(best)
            drainHeld()
            if (!all && heldCount < slots) return
        }
    }

    private fun release(slot: Int) {
        val seq = heldSeq[slot]
        heldSeq[slot] = -1
        heldCount--
        if (heldCount == 0) {
            heldSinceNs = 0L
            lastNackNs = 0L
        }
        forward(held[slot], heldLen[slot], seq)
    }

    private fun clearHeld() {
        heldSeq.fill(-1)
        heldCount = 0
        heldSinceNs = 0L
        lastNackNs = 0L
    }

    companion object {
        const val MAX_PACKET = 2048
        /** Largest forward gap worth holding/NACKing instead of falling back to a keyframe. */
        const val MAX_DISTANCE = 192
        /** Packets this far behind are stale copies/old retransmits, never a stream restart. */
        const val LATE_DISTANCE = 4096
        fun seqOf(buf: ByteArray): Int = ((buf[2].toInt() and 0xFF) shl 8) or (buf[3].toInt() and 0xFF)
    }
}
