package dev.slatelink.s9

fun main() {
    for (start in listOf(Int.MAX_VALUE - 749, -1501, -1, Int.MIN_VALUE)) {
        val clock = FrameClock()
        check(clock.nextFramePtsUs(start) == 0L)
        check(clock.nextFramePtsUs(start + 750) == 8333L)
        check(clock.nextFramePtsUs(start + 2250) == 25000L)
        check(clock.nextFramePtsUs(start + 2250) > 25000L)
    }
}
