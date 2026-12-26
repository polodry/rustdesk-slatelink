package dev.slatelink.s9

private fun rtpPacket(seq: Int, ssrc: Int = 0x11223344, size: Int = 16): ByteArray {
    val buf = ByteArray(size)
    buf[0] = 0x80.toByte() // RTP v2
    buf[1] = 96.toByte()
    buf[2] = ((seq ushr 8) and 0xFF).toByte()
    buf[3] = (seq and 0xFF).toByte()
    if (size >= 12) {
        buf[8] = ((ssrc ushr 24) and 0xFF).toByte()
        buf[9] = ((ssrc ushr 16) and 0xFF).toByte()
        buf[10] = ((ssrc ushr 8) and 0xFF).toByte()
        buf[11] = (ssrc and 0xFF).toByte()
    }
    return buf
}

private fun nackSeqs(nacks: List<Pair<Int, Long>>): List<Int> {
    val out = ArrayList<Int>()
    for ((base, bits) in nacks) {
        for (i in 0 until 64) {
            if ((bits and (1L shl i)) != 0L) out.add((base + i) and 0xFFFF)
        }
    }
    return out
}

private fun ms(v: Long): Long = v * 1_000_000L

private fun testConsecutiveGapGetsFullRecoveryWindow() {
    var nowNs = 0L
    val delivered = ArrayList<Int>()
    val nacks = ArrayList<Pair<Int, Long>>()
    val reorder = RtpReorder(
        waitNs = ms(3),
        recoverNs = ms(100),
        retryNs = ms(20),
        nanoTime = { nowNs },
        deliver = { buf, _ -> delivered.add(RtpReorder.seqOf(buf)) },
        onMissing = { base, bits -> nacks.add(base to bits) },
    )

    reorder.push(rtpPacket(100), 16)
    // Gap 1: 101 missing at t=0 ms.
    reorder.push(rtpPacket(102), 16)
    nowNs = ms(3)
    reorder.flushExpired()
    check(nackSeqs(nacks) == listOf(101)) { "expected initial NACK for 101, got ${nackSeqs(nacks)}" }

    // Gap 2: 103 missing at t=95 ms.
    nowNs = ms(95)
    reorder.push(rtpPacket(104), 16)

    // Gap 1 recovers at t=98 ms; 104 remains held waiting for 103.
    nowNs = ms(98)
    reorder.push(rtpPacket(101), 16)
    check(delivered == listOf(100, 101, 102)) { "unexpected delivered: $delivered" }
    check(reorder.hasHeld()) { "104 should still be held waiting for 103" }

    // At t=100 ms (only 5 ms since gap 2 appeared), 104 must NOT be flushed yet.
    nowNs = ms(100)
    reorder.flushExpired()
    check(delivered == listOf(100, 101, 102)) {
        "gap 2 expired early using gap 1's timer! delivered=$delivered"
    }
    check(reorder.hasHeld()) { "104 should still be held at t=100 ms" }

    // 103 should have been NACKed after its waitNs (at t=98..100 ms) and recover at t=110 ms.
    check(103 in nackSeqs(nacks)) { "expected NACK for 103, got ${nackSeqs(nacks)}" }
    nowNs = ms(110)
    reorder.push(rtpPacket(103), 16)
    check(delivered == listOf(100, 101, 102, 103, 104)) { "expected full recovery: $delivered" }
    check(!reorder.hasHeld())
}

private fun testExpiredHeadGapPreservesNewerGap() {
    var nowNs = 0L
    val delivered = ArrayList<Int>()
    val nacks = ArrayList<Pair<Int, Long>>()
    val reorder = RtpReorder(
        waitNs = ms(3),
        recoverNs = ms(100),
        retryNs = ms(20),
        nanoTime = { nowNs },
        deliver = { buf, _ -> delivered.add(RtpReorder.seqOf(buf)) },
        onMissing = { base, bits -> nacks.add(base to bits) },
    )

    reorder.push(rtpPacket(100), 16)
    reorder.push(rtpPacket(102), 16) // 101 missing at t=0 ms
    nowNs = ms(95)
    reorder.push(rtpPacket(104), 16) // 103 missing at t=95 ms

    // At t=100 ms, 101 expires, so 102 is flushed, but 104 (only 5 ms old) stays held for 103.
    nowNs = ms(100)
    reorder.flushExpired()
    check(delivered == listOf(100, 102)) {
        "expected only expired gap (102) flushed, got $delivered"
    }
    check(reorder.hasHeld()) { "104 should remain held for 103" }

    nowNs = ms(110)
    reorder.push(rtpPacket(103), 16)
    check(delivered == listOf(100, 102, 103, 104)) { "expected 103+104 recovery, got $delivered" }
    check(!reorder.hasHeld())
}

private fun testNewGapNackedAfterWaitWithoutWaitingForOlderRetry() {
    var nowNs = 0L
    val delivered = ArrayList<Int>()
    val nacks = ArrayList<Pair<Int, Long>>()
    // Audio-like timing: wait=2 ms, retry=8 ms, recover=22 ms
    val reorder = RtpReorder(
        slots = 128,
        waitNs = ms(2),
        recoverNs = ms(22),
        retryNs = ms(8),
        nanoTime = { nowNs },
        deliver = { buf, _ -> delivered.add(RtpReorder.seqOf(buf)) },
        onMissing = { base, bits -> nacks.add(base to bits) },
    )

    reorder.push(rtpPacket(10), 16)
    reorder.push(rtpPacket(12), 16) // 11 missing at t=0 ms
    nowNs = ms(2)
    reorder.flushExpired()
    check(nackSeqs(nacks) == listOf(11)) { "expected NACK for 11 at t=2 ms, got ${nackSeqs(nacks)}" }
    nacks.clear()

    // New gap (13 missing) appears at t=3 ms; at t=5 ms (waitNs=2 ms later), 13 should be NACKed
    // without waiting until t=10 ms (retryNs for 11) and without re-NACKing 11 early.
    nowNs = ms(3)
    reorder.push(rtpPacket(14), 16)
    nowNs = ms(5)
    reorder.flushExpired()
    check(nackSeqs(nacks) == listOf(13)) {
        "expected NACK for only new gap 13 at t=5 ms, got ${nackSeqs(nacks)}"
    }
    nacks.clear()

    // At t=10 ms (2 + retryNs=8 ms), both still-missing 11 and 13 are retried.
    nowNs = ms(10)
    reorder.flushExpired()
    check(nackSeqs(nacks) == listOf(11, 13)) {
        "expected retry NACK for 11 and 13 at t=10 ms, got ${nackSeqs(nacks)}"
    }
}

private fun testSsrcRestartAndOldSsrcStragglerIgnored() {
    var nowNs = ms(1000)
    val delivered = ArrayList<Pair<Int, Int>>() // (ssrc, seq)
    val reorder = RtpReorder(
        waitNs = ms(3),
        recoverNs = ms(100),
        retryNs = ms(20),
        nanoTime = { nowNs },
        deliver = { buf, _ ->
            var ssrc = 0
            for (i in 8..11) ssrc = (ssrc shl 8) or (buf[i].toInt() and 0xFF)
            delivered.add(ssrc to RtpReorder.seqOf(buf))
        },
    )

    val oldSsrc = 0x10000001
    val newSsrc = 0x20000002

    reorder.push(rtpPacket(500, oldSsrc), 16)
    reorder.push(rtpPacket(501, oldSsrc), 16)

    // Stream restarts with a new SSRC whose sequence happens to be inside LATE_DISTANCE behind 501.
    nowNs = ms(1020)
    reorder.push(rtpPacket(400, newSsrc), 16)
    reorder.push(rtpPacket(402, newSsrc), 16) // 401 missing, 402 held
    check(reorder.hasHeld())

    // A delayed packet from oldSsrc arrives 5 ms later: must NOT wipe held 402 or switch back.
    nowNs = ms(1025)
    reorder.push(rtpPacket(502, oldSsrc), 16)
    check(reorder.hasHeld()) { "old SSRC straggler wiped held packets!" }
    check(reorder.duplicates == 1) { "expected old SSRC straggler counted as duplicate, got ${reorder.duplicates}" }

    // 401 arrives and completes 401, 402 cleanly without any oldSsrc packet delivered in between.
    nowNs = ms(1030)
    reorder.push(rtpPacket(401, newSsrc), 16)
    check(delivered == listOf(oldSsrc to 500, oldSsrc to 501, newSsrc to 400, newSsrc to 401, newSsrc to 402)) {
        "unexpected delivered after SSRC restart + straggler: $delivered"
    }
    check(!reorder.hasHeld())
}

private fun testBurstBeyondMaxDistanceFlushesInsteadOfClearing() {
    var nowNs = 0L
    val delivered = ArrayList<Int>()
    val reorder = RtpReorder(
        slots = 256,
        waitNs = ms(3),
        recoverNs = ms(100),
        retryNs = ms(20),
        nanoTime = { nowNs },
        deliver = { buf, _ -> delivered.add(RtpReorder.seqOf(buf)) },
    )

    reorder.push(rtpPacket(100), 16)
    // Lose 101, then receive 102..295 (exceeds MAX_DISTANCE=192 while 101 is still missing).
    for (seq in 102..295) {
        reorder.push(rtpPacket(seq), 16)
    }
    // Must flush 102..295 in order rather than calling clearHeld() and losing 190+ packets.
    val expected = listOf(100) + (102..295).toList()
    check(delivered == expected) {
        "burst beyond MAX_DISTANCE dropped packets! delivered.size=${delivered.size}, first5=${delivered.take(5)}, last5=${delivered.takeLast(5)}"
    }
}

private fun testDuplicateWhileFullDoesNotFlushBuffer() {
    var nowNs = 0L
    val delivered = ArrayList<Int>()
    val reorder = RtpReorder(
        slots = 4,
        waitNs = ms(3),
        recoverNs = ms(100),
        retryNs = ms(20),
        nanoTime = { nowNs },
        deliver = { buf, _ -> delivered.add(RtpReorder.seqOf(buf)) },
    )

    reorder.push(rtpPacket(1), 16)
    // Fill all 4 slots: 3, 4, 5, 6 (2 is missing).
    for (s in 3..6) reorder.push(rtpPacket(s), 16)
    check(delivered == listOf(1))

    // Duplicate of already-held packet 4 must NOT flush the full buffer.
    reorder.push(rtpPacket(4), 16)
    check(delivered == listOf(1)) { "duplicate flushed full buffer: $delivered" }
    check(reorder.duplicates == 1) { "expected duplicate count 1, got ${reorder.duplicates}" }

    // Now 2 arrives and recovers everything cleanly.
    reorder.push(rtpPacket(2), 16)
    check(delivered == listOf(1, 2, 3, 4, 5, 6)) { "unexpected recovery: $delivered" }
}

private fun testMaxDistanceBoundaryNackAndWraparound() {
    var nowNs = 0L
    val delivered = ArrayList<Int>()
    val nacks = ArrayList<Pair<Int, Long>>()
    val reorder = RtpReorder(
        slots = 256,
        waitNs = ms(3),
        recoverNs = ms(100),
        retryNs = ms(20),
        nanoTime = { nowNs },
        deliver = { buf, _ -> delivered.add(RtpReorder.seqOf(buf)) },
        onMissing = { base, bits -> nacks.add(base to bits) },
    )

    // Sequence wraparound across 65535 -> 0.
    reorder.push(rtpPacket(65534), 16)
    reorder.push(rtpPacket(1), 16) // 65535 and 0 missing
    nowNs = ms(3)
    reorder.flushExpired()
    check(nackSeqs(nacks) == listOf(65535, 0)) { "wraparound NACK failed: ${nackSeqs(nacks)}" }
    reorder.push(rtpPacket(65535), 16)
    reorder.push(rtpPacket(0), 16)
    check(delivered == listOf(65534, 65535, 0, 1)) { "wraparound delivery failed: $delivered" }

    // MAX_DISTANCE boundary: diff = MAX_DISTANCE - 1 (191), d = MAX_DISTANCE (192).
    nacks.clear()
    nowNs = ms(10)
    reorder.push(rtpPacket(1 + RtpReorder.MAX_DISTANCE), 16)
    nowNs = ms(13)
    reorder.flushExpired()
    val missing = nackSeqs(nacks)
    check(missing.size == RtpReorder.MAX_DISTANCE - 1 && missing.first() == 2 && missing.last() == RtpReorder.MAX_DISTANCE) {
        "MAX_DISTANCE boundary NACK missed packets: size=${missing.size}"
    }
}

private fun testReorderWithinWaitProducesNoNack() {
    var nowNs = -ms(500) // negative nanoTime() is valid on JVM
    val delivered = ArrayList<Int>()
    val nacks = ArrayList<Pair<Int, Long>>()
    val reorder = RtpReorder(
        waitNs = ms(3),
        recoverNs = ms(100),
        retryNs = ms(20),
        nanoTime = { nowNs },
        deliver = { buf, _ -> delivered.add(RtpReorder.seqOf(buf)) },
        onMissing = { base, bits -> nacks.add(base to bits) },
    )

    reorder.push(rtpPacket(10), 16)
    reorder.push(rtpPacket(12), 16)
    nowNs += ms(1)
    reorder.flushExpired()
    reorder.push(rtpPacket(11), 16)
    check(delivered == listOf(10, 11, 12)) { "unexpected reorder delivery: $delivered" }
    check(nacks.isEmpty()) { "expected no NACK within waitNs, got $nacks" }
}

private fun testNegativeNanoTimeAndOldSsrcReturnAfterGrace() {
    var nowNs = -ms(10_000)
    val delivered = ArrayList<Int>()
    val nacks = ArrayList<Pair<Int, Long>>()
    val reorder = RtpReorder(
        waitNs = ms(3),
        recoverNs = ms(50),
        retryNs = ms(15),
        nanoTime = { nowNs },
        deliver = { buf, _ -> delivered.add(RtpReorder.seqOf(buf)) },
        onMissing = { base, bits -> nacks.add(base to bits) },
    )

    val ssrcA = 0x0A0A0A0A
    val ssrcB = 0x0B0B0B0B
    reorder.push(rtpPacket(1, ssrcA), 16)
    reorder.push(rtpPacket(3, ssrcA), 16)
    nowNs += ms(3)
    reorder.flushExpired()
    check(nackSeqs(nacks) == listOf(2)) { "negative nanoTime NACK failed: ${nackSeqs(nacks)}" }

    // Switch to ssrcB, then after OLD_SOURCE_GRACE_NS switch back to ssrcA.
    nowNs += ms(10)
    reorder.push(rtpPacket(100, ssrcB), 16)
    nowNs += RtpReorder.OLD_SOURCE_GRACE_NS + ms(1)
    reorder.push(rtpPacket(50, ssrcA), 16)
    check(delivered == listOf(1, 100, 50)) { "expected return to ssrcA after grace, got $delivered" }
}

private fun testBufferFullFlushesOnlyOldestGap() {
    var nowNs = 0L
    val delivered = ArrayList<Int>()
    val reorder = RtpReorder(
        slots = 4,
        waitNs = ms(3),
        recoverNs = ms(100),
        retryNs = ms(20),
        nanoTime = { nowNs },
        deliver = { buf, _ -> delivered.add(RtpReorder.seqOf(buf)) },
    )

    reorder.push(rtpPacket(1), 16)
    // Gap 1: 2 missing; hold 3, 4. Gap 2: 5 missing; hold 6, 7. Buffer is now full (4 slots).
    reorder.push(rtpPacket(3), 16)
    reorder.push(rtpPacket(4), 16)
    nowNs = ms(10)
    reorder.push(rtpPacket(6), 16)
    reorder.push(rtpPacket(7), 16)
    check(delivered == listOf(1))

    // Packet 8 arrives while full: should flush only oldest gap (3, 4) and keep 6, 7, 8 held for 5!
    nowNs = ms(11)
    reorder.push(rtpPacket(8), 16)
    check(delivered == listOf(1, 3, 4)) { "expected partial flush of oldest gap only, got $delivered" }
    check(reorder.hasHeld())

    // 5 arrives and recovers 5, 6, 7, 8 cleanly.
    nowNs = ms(15)
    reorder.push(rtpPacket(5), 16)
    check(delivered == listOf(1, 3, 4, 5, 6, 7, 8)) { "expected 5..8 recovery, got $delivered" }
}

private fun testMultiChunkNackOver64Packets() {
    var nowNs = 0L
    val nacks = ArrayList<Pair<Int, Long>>()
    val reorder = RtpReorder(
        slots = 256,
        waitNs = ms(3),
        recoverNs = ms(100),
        retryNs = ms(20),
        nanoTime = { nowNs },
        deliver = { _, _ -> },
        onMissing = { base, bits -> nacks.add(base to bits) },
    )

    reorder.push(rtpPacket(1000), 16)
    reorder.push(rtpPacket(1071), 16) // 70 missing packets: 1001..1070
    nowNs = ms(3)
    reorder.flushExpired()
    check(nacks.size == 2) { "expected 2 NACK chunks for 70 missing packets, got ${nacks.size}" }
    check(nackSeqs(nacks) == (1001..1070).toList()) { "multi-chunk NACK mismatch" }
}

private fun testStress10kPacketsAndMalformedLengths() {
    var nowNs = 0L
    var deliveredCount = 0
    var lastDelivered = -1
    val pendingRetransmit = ArrayDeque<Pair<Long, Int>>() // (deliverAtNs, seq)
    var ssrc = 0x33445566
    val reorder = RtpReorder(
        slots = 256,
        waitNs = ms(3),
        recoverNs = ms(100),
        retryNs = ms(20),
        nanoTime = { nowNs },
        deliver = { buf, _ ->
            val seq = RtpReorder.seqOf(buf)
            if (lastDelivered >= 0) {
                val step = (seq - lastDelivered) and 0xFFFF
                check(step in 1..RtpReorder.MAX_DISTANCE) {
                    "out-of-order or backward delivery in stress test: prev=$lastDelivered seq=$seq"
                }
            }
            lastDelivered = seq
            deliveredCount++
        },
        onMissing = { base, bits ->
            for (i in 0 until 64) {
                if ((bits and (1L shl i)) != 0L) {
                    val s = (base + i) and 0xFFFF
                    pendingRetransmit.addLast((nowNs + ms(4)) to s)
                }
            }
        },
    )

    // Malformed lengths must be ignored safely.
    reorder.push(ByteArray(2), 2)
    reorder.push(ByteArray(16), 32) // len > buf.size
    check(deliveredCount == 0)

    var seq = 65500
    for (i in 0 until 10_000) {
        nowNs += ms(1)
        // Deliver any scheduled retransmissions.
        while (pendingRetransmit.isNotEmpty() && pendingRetransmit.first().first <= nowNs) {
            val (_, rseq) = pendingRetransmit.removeFirst()
            reorder.push(rtpPacket(rseq, ssrc), 16)
        }
        // Every 2000 packets, simulate a stream restart with new SSRC + old straggler.
        if (i > 0 && i % 2000 == 0) {
            val oldSsrc = ssrc
            ssrc++
            pendingRetransmit.clear()
            lastDelivered = -1
            seq = (seq - 50) and 0xFFFF // inside LATE_DISTANCE of old stream
            reorder.push(rtpPacket(seq, ssrc), 16)
            reorder.push(rtpPacket((seq + 10) and 0xFFFF, oldSsrc), 16) // straggler ignored
            seq = (seq + 1) and 0xFFFF
            continue
        }
        val cur = seq
        seq = (seq + 1) and 0xFFFF
        // Drop ~4% of packets (recovered by NACK), duplicate ~2%.
        if (i % 25 == 7) {
            reorder.flushExpired()
            continue
        }
        reorder.push(rtpPacket(cur, ssrc), 16)
        if (i % 50 == 13) reorder.push(rtpPacket(cur, ssrc), 16) // duplicate
        if (reorder.hasHeld()) reorder.flushExpired()
    }
    nowNs += ms(10)
    while (pendingRetransmit.isNotEmpty()) {
        val (_, rseq) = pendingRetransmit.removeFirst()
        reorder.push(rtpPacket(rseq, ssrc), 16)
    }
    nowNs += ms(150)
    reorder.flushExpired()
    check(!reorder.hasHeld()) { "held packets leaked after stress drain" }
    check(deliveredCount >= 9_900) { "too few packets delivered in stress test: $deliveredCount" }
}

private fun testExcessiveMissingSkipsNackStormAndFlushesEarly() {
    var nowNs = 0L
    val delivered = ArrayList<Int>()
    val nacks = ArrayList<Pair<Int, Long>>()
    val reorder = RtpReorder(
        slots = 256,
        waitNs = ms(5),
        recoverNs = ms(150),
        retryNs = ms(45),
        maxNackMissing = 48,
        nanoTime = { nowNs },
        deliver = { buf, _ -> delivered.add(RtpReorder.seqOf(buf)) },
        onMissing = { base, bits -> nacks.add(base to bits) },
    )

    // Case 1: 60 missing packets (> 48) should NOT emit a NACK storm; flush immediately at waitNs.
    reorder.push(rtpPacket(100), 16)
    reorder.push(rtpPacket(161), 16) // 101..160 missing (60 packets)
    nowNs = ms(5)
    reorder.flushExpired()
    check(nacks.isEmpty()) { "expected 0 NACKs for 60-packet blackout, got $nacks" }
    check(delivered == listOf(100, 161)) { "expected immediate flush on blackout, got $delivered" }
    check(!reorder.hasHeld())

    // Case 2: Only 5 packets missing (162..166), even with 70 subsequent packets held (167..236),
    // has missingCount = 5 <= 48, so it MUST NACK 162..166 and recover cleanly.
    nowNs = ms(10)
    for (s in 167..236) reorder.push(rtpPacket(s), 16)
    nowNs = ms(15)
    reorder.flushExpired()
    check(nackSeqs(nacks) == (162..166).toList()) { "expected NACK for 162..166, got ${nackSeqs(nacks)}" }
    for (s in 162..166) reorder.push(rtpPacket(s), 16)
    check(delivered.size == 2 + 75 && delivered.last() == 236) { "expected full recovery: size=${delivered.size}" }
    check(!reorder.hasHeld())
}

fun main() {
    var now = 0L
    var requests = 0
    val burst = RtpReorder(maxNackMissing = 48, nanoTime = { now },
        deliver = { _, _ -> }, onMissing = { _, _ -> requests++ })
    for (seq in listOf(100, 102, 151)) burst.push(rtpPacket(seq), 16)
    for (ms in listOf(6, 7, 52, 97, 142)) { now = ms * 1_000_000L; burst.flushExpired() }
    check(!burst.hasHeld() && requests == 0) { "replayed abandoned gaps" }
    now = 0L
    val adaptive = RtpReorder(adaptiveRetry = true, nanoTime = { now },
        deliver = { _, _ -> }, onMissing = { _, _ -> requests++ })
    for (seq in listOf(100, 102)) adaptive.push(rtpPacket(seq), 16)
    for (ms in listOf(5, 51)) { now = ms * 1_000_000L; adaptive.flushExpired() }
    check(requests == 1) { "premature adaptive retry" }
    for (ms in listOf(73, 141)) { now = ms * 1_000_000L; adaptive.flushExpired() }
    check(requests == 2) { "retry outside recovery budget" }
    now = 151_000_000L
    adaptive.flushExpired()
    check(!adaptive.hasHeld())
    testConsecutiveGapGetsFullRecoveryWindow()
    testExpiredHeadGapPreservesNewerGap()
    testNewGapNackedAfterWaitWithoutWaitingForOlderRetry()
    testSsrcRestartAndOldSsrcStragglerIgnored()
    testBurstBeyondMaxDistanceFlushesInsteadOfClearing()
    testDuplicateWhileFullDoesNotFlushBuffer()
    testMaxDistanceBoundaryNackAndWraparound()
    testReorderWithinWaitProducesNoNack()
    testNegativeNanoTimeAndOldSsrcReturnAfterGrace()
    testBufferFullFlushesOnlyOldestGap()
    testMultiChunkNackOver64Packets()
    testStress10kPacketsAndMalformedLengths()
    testExcessiveMissingSkipsNackStormAndFlushesEarly()
    println("RtpReorderTest: all 15 tests passed")
}
