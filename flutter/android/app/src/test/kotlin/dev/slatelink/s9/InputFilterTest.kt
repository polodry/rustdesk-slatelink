package dev.slatelink.s9

fun main() {
    val filter = InputFilter()
    fun touch(slot: Int, flags: Int, stale: Boolean = true) =
        filter.keepFrame(ByteArray(24).apply {
            this[1] = 'T'.code.toByte()
            this[3] = flags.toByte()
            this[12] = slot.toByte()
        }, stale)
    check(touch(1, 3))
    check(touch(0, 1))
    check(touch(1, 3)) // unchanged final contact commits slot 0
    check(!touch(0, 1))
    check(!touch(1, 3))
    check(touch(0, 0, false))
    check(touch(1, 3))
    check(touch(0, 1))
    check(touch(0, 6)) // cancel clears pending frame and contacts
    check(!touch(1, 2))
}
