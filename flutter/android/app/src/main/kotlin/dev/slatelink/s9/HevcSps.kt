package dev.slatelink.s9

/**
 * Reads the picture size from an HEVC sequence parameter set (H.265 spec 7.3.2.2), so the
 * decoder is configured for the stream's real size (e.g. 1600x2560 portrait) instead of a guess.
 */
object HevcSps {
    /** [sps]: SPS NAL unit without start code (2-byte NAL header first). Display size or null. */
    fun size(sps: ByteArray): Pair<Int, Int>? = runCatching {
        val r = BitReader(unescape(sps))
        r.skip(16)                         // NAL unit header
        r.skip(4)                          // sps_video_parameter_set_id
        val maxSubLayersMinus1 = r.bits(3)
        r.skip(1)                          // sps_temporal_id_nesting_flag
        // profile_tier_level(1, maxSubLayersMinus1)
        r.skip(88)                         // general profile space/tier/idc, compat & constraint flags
        r.skip(8)                          // general_level_idc
        val profilePresent = BooleanArray(maxSubLayersMinus1)
        val levelPresent = BooleanArray(maxSubLayersMinus1)
        for (i in 0 until maxSubLayersMinus1) {
            profilePresent[i] = r.bits(1) == 1
            levelPresent[i] = r.bits(1) == 1
        }
        if (maxSubLayersMinus1 > 0) for (i in maxSubLayersMinus1 until 8) r.skip(2)
        for (i in 0 until maxSubLayersMinus1) {
            if (profilePresent[i]) r.skip(88)
            if (levelPresent[i]) r.skip(8)
        }
        r.ue()                             // sps_seq_parameter_set_id
        val chroma = r.ue()
        if (chroma == 3) r.skip(1)         // separate_colour_plane_flag
        var width = r.ue()
        var height = r.ue()
        if (r.bits(1) == 1) {              // conformance_window_flag: visible area is smaller
            val subW = if (chroma == 1 || chroma == 2) 2 else 1
            val subH = if (chroma == 1) 2 else 1
            val left = r.ue(); val right = r.ue(); val top = r.ue(); val bottom = r.ue()
            width -= subW * (left + right)
            height -= subH * (top + bottom)
        }
        if (width in 16..8192 && height in 16..8192) width to height else null
    }.getOrNull()

    /** Drop emulation-prevention bytes (00 00 03 -> 00 00). */
    private fun unescape(src: ByteArray): ByteArray {
        val out = java.io.ByteArrayOutputStream(src.size)
        var zeros = 0
        for (b in src) {
            val v = b.toInt() and 0xFF
            if (zeros >= 2 && v == 3) {
                zeros = 0
                continue
            }
            zeros = if (v == 0) zeros + 1 else 0
            out.write(v)
        }
        return out.toByteArray()
    }

    private class BitReader(private val data: ByteArray) {
        private var pos = 0 // bit position
        fun bits(n: Int): Int {
            var v = 0
            repeat(n) {
                val byte = data[pos ushr 3].toInt()
                v = (v shl 1) or ((byte ushr (7 - (pos and 7))) and 1)
                pos++
            }
            return v
        }
        fun skip(n: Int) {
            pos += n
            require(pos <= data.size * 8)
        }
        fun ue(): Int {
            var zeros = 0
            while (bits(1) == 0) {
                zeros++
                require(zeros < 32)
            }
            return ((1 shl zeros) - 1) + if (zeros > 0) bits(zeros) else 0
        }
    }
}
