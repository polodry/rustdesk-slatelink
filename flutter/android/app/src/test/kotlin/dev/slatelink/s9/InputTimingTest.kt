package dev.slatelink.s9

fun main() {
    with(InputTiming) {
        check(firstRetryMs(true) in 1 until secondRetryMs(true))
        check(secondRetryMs(true) < KEY_STEP_MS)
        check(KEY_STEP_MS == 6L)
        check(firstRetryMs(false) == 4L && secondRetryMs(false) == 8L)
    }
}
